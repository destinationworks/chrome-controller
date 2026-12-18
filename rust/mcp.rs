//! MCP (Model Context Protocol) stdio JSON-RPC 2.0 server and shared command router.
//!
//! Designed for instant startup (<15ms cold `initialize` / `tools/list`): no PQC key
//! loading or IPC probing runs until a `tools/call` executes.

use crate::chrome_wait::{
    ipc_client_timeout_ms, with_chrome_wait, HEALTH_CHROME_WAIT_MS, HOST_LOCAL_WAIT_MS,
};
use crate::constants::{
    ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS, MAX_MCP_STDIN_BUFFER_BYTES, SERVER_NAME,
    SERVER_VERSION, SUPPORTED_MCP_PROTOCOL_VERSIONS,
};
use crate::error::{ControllerError, HostRejectedError, IpcError, IpcFailureKind};
use crate::ipc_client::{describe_ipc_failure, send_ipc_request};
use crate::paths::get_socket_path;
use crate::relay_client::{resolve_mcp_relay_config, send_relay_http_request};
use crate::tool_helpers::{
    build_extract_content_expression, build_extract_regions_expression, build_mouse_batch,
    build_type_text_batch, is_native_only_request,
};
use crate::watchdog::{probe_host, HostState, ProbeResult};
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

pub const HEALTH_PROBE_TIMEOUT_MS: u64 = HOST_LOCAL_WAIT_MS;
const RELAY_HINT: &str = "set CHROME_CONTROLLER_ALLOW_RELAY=1 or HTTP_PORT";

pub fn host_state_remediation(key: &str) -> &'static str {
    match key {
        "wedged" => {
            "The native host process is alive but its event loop is stuck, so it accepts connections and answers nothing. \
Run `npm run watchdog -- --recover` to clear it (SIGTERM is swallowed in this state and SIGKILL is required), \
then re-enable the extension at chrome://extensions to make Chrome spawn a fresh host."
        }
        "stale-socket" => {
            "A dead host left its socket file behind. The next host start removes it automatically; \
re-enable the extension at chrome://extensions to spawn one."
        }
        "down" => {
            "No native host is running. Re-enable the extension at chrome://extensions so Chrome spawns it, \
and confirm the host manifest is registered with `npm run install-host <EXTENSION_ID>`."
        }
        "extensionSilent" => {
            "The extension service worker is not responding. Toggle the extension off and on at chrome://extensions \
(Web Store installs have no Reload button, but the enable toggle restarts the service worker)."
        }
        _ => "",
    }
}

fn describe_mcp_ipc_failure(error: &IpcError, socket_path: &Path, native_only: bool) -> IpcError {
    if error.kind == IpcFailureKind::Unavailable && native_only {
        return IpcError::unavailable(format!(
            "NATIVE_IPC_UNAVAILABLE: Native Messaging IPC at {} is unavailable ({}). \
This action carries sensitive data and is never sent over the relay.",
            socket_path.display(),
            error.message
        ));
    }
    describe_ipc_failure(error, socket_path, RELAY_HINT)
}

fn unwrap_host_answer(
    mut answer: Map<String, Value>,
    socket_path: &Path,
) -> Result<Value, ControllerError> {
    let Some(success) = answer.get("success").and_then(Value::as_bool) else {
        return Err(describe_mcp_ipc_failure(
            &IpcError::protocol("returned a malformed response without a boolean success"),
            socket_path,
            false,
        )
        .into());
    };
    if !success {
        let msg = answer
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("IPC command failed");
        return Err(HostRejectedError::new(msg).into());
    }
    Ok(answer.remove("result").unwrap_or(Value::Null))
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Sends a single command to Chrome over Native Messaging IPC or the explicit relay fallback.
pub async fn send_command(
    action: &str,
    request_params: Map<String, Value>,
    ipc_timeout_override_ms: Option<u64>,
) -> Result<Value, ControllerError> {
    let params =
        with_chrome_wait(action, &request_params).map_err(ControllerError::InvalidInput)?;
    let http_port_set = non_empty_env("HTTP_PORT").is_some();
    let allow_relay =
        non_empty_env("CHROME_CONTROLLER_ALLOW_RELAY").as_deref() == Some("1") || http_port_set;
    let native_only = is_native_only_request(action, &params);
    let socket_path = get_socket_path();

    if !http_port_set || native_only {
        let mut payload = params.clone();
        payload.insert("action".to_string(), Value::String(action.to_string()));
        let ipc_timeout =
            ipc_timeout_override_ms.unwrap_or_else(|| ipc_client_timeout_ms(action, &params));
        match send_ipc_request(&socket_path, &Value::Object(payload), ipc_timeout, None).await {
            Ok(answer) => return unwrap_host_answer(answer, &socket_path),
            Err(ControllerError::Ipc(ipc_err)) => {
                let may_relay = allow_relay && !native_only;
                if ipc_err.kind != IpcFailureKind::Unavailable || !may_relay {
                    return Err(
                        describe_mcp_ipc_failure(&ipc_err, &socket_path, native_only).into(),
                    );
                }
                eprintln!(
                    "[chrome-controller-mcp] Native Messaging IPC unavailable ({}), falling back to HTTP relay...",
                    ipc_err.message
                );
            }
            Err(other) => return Err(other),
        }
    }

    let relay_cfg = resolve_mcp_relay_config()?;
    let mut payload = params.clone();
    payload.insert("action".to_string(), Value::String(action.to_string()));
    let http_wait = ipc_client_timeout_ms(action, &params);
    let (status, mut body) =
        send_relay_http_request(&relay_cfg, &Value::Object(payload), http_wait).await?;

    if action == "batch"
        && (status == hyper::StatusCode::OK || status == hyper::StatusCode::MULTI_STATUS)
        && body.get("results").is_some_and(Value::is_array)
    {
        return Ok(Value::Object(body));
    }
    if status == hyper::StatusCode::OK && body.get("success").and_then(Value::as_bool) == Some(true)
    {
        return Ok(body.remove("result").unwrap_or(Value::Null));
    }
    let err_msg = body
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    Err(ControllerError::Relay(err_msg))
}

fn extract_profiles_from_host_info(info: &Value) -> Option<Vec<Value>> {
    info.as_object()
        .and_then(|o| o.get("profiles"))
        .and_then(Value::as_array)
        .cloned()
}

/// Builds the health report: probes local host liveness before querying Chrome.
pub async fn build_health_report<P, PF, Q, QF, S, SF>(
    probe: P,
    query_tabs: Q,
    fetch_host_status: Option<S>,
) -> Value
where
    P: FnOnce() -> PF,
    PF: Future<Output = Result<ProbeResult, String>>,
    Q: FnOnce() -> QF,
    QF: Future<Output = Result<Value, String>>,
    S: FnOnce() -> SF,
    SF: Future<Output = Result<Value, String>>,
{
    let host = match probe().await {
        Ok(h) => h,
        Err(err) => {
            return json!({
                "success": false,
                "hostState": "unknown",
                "extensionConnected": false,
                "detail": format!("Could not probe the native host: {err}"),
                "remediation": host_state_remediation("down"),
            });
        }
    };

    if host.state != HostState::Alive {
        return json!({
            "success": false,
            "hostState": host.state.as_str(),
            "extensionConnected": false,
            "detail": host.detail,
            "remediation": host_state_remediation(host.state.as_str()),
        });
    }

    let mut profiles = host
        .liveness
        .as_ref()
        .and_then(|l| l.get("profiles"))
        .and_then(Value::as_array)
        .cloned();

    match query_tabs().await {
        Ok(result) => {
            if profiles.is_none() {
                if let Some(fetcher) = fetch_host_status {
                    if let Ok(info) = fetcher().await {
                        profiles = extract_profiles_from_host_info(&info);
                    }
                }
            }
            let mut out = json!({
                "success": true,
                "hostState": "alive",
                "extensionConnected": true,
                "result": result,
            });
            if let Some(p) = profiles {
                out.as_object_mut()
                    .unwrap()
                    .insert("profiles".to_string(), Value::Array(p));
            }
            out
        }
        Err(err) => {
            if profiles.is_none() {
                if let Some(fetcher) = fetch_host_status {
                    if let Ok(info) = fetcher().await {
                        profiles = extract_profiles_from_host_info(&info);
                    }
                }
            }
            let mut out = json!({
                "success": false,
                "hostState": "alive",
                "extensionConnected": false,
                "detail": format!("Native host is healthy but Chrome did not answer: {err}"),
                "remediation": host_state_remediation("extensionSilent"),
            });
            if let Some(p) = profiles {
                out.as_object_mut()
                    .unwrap()
                    .insert("profiles".to_string(), Value::Array(p));
            }
            out
        }
    }
}

pub type CommandRunner = Arc<
    dyn for<'a> Fn(&'a str, Map<String, Value>) -> BoxFuture<'a, Result<Value, String>>
        + Send
        + Sync,
>;

pub fn default_command_runner() -> CommandRunner {
    Arc::new(|action, params| {
        Box::pin(async move {
            send_command(action, params, None)
                .await
                .map_err(|e| e.to_string())
        })
    })
}

fn with_profile(args: &Map<String, Value>, mut params: Map<String, Value>) -> Map<String, Value> {
    if let Some(pid) = args.get("profileId").filter(|v| !v.is_null()) {
        params.insert("profileId".to_string(), pid.clone());
    }
    params
}

fn mcp_text_response(val: &Value) -> Value {
    let text = serde_json::to_string_pretty(val).unwrap_or_else(|_| "null".to_string());
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

fn insert_if_present(dst: &mut Map<String, Value>, src: &Map<String, Value>, key: &str) {
    if let Some(v) = src.get(key) {
        dst.insert(key.to_string(), v.clone());
    }
}

/// Executes a single MCP tool invocation against the supplied command runner.
pub async fn handle_mcp_tool_call(
    tool_name: &str,
    args: &Map<String, Value>,
    run_command: &CommandRunner,
    socket_path_override: Option<PathBuf>,
) -> Result<Value, String> {
    match tool_name {
        "chrome_controller_health" => {
            let sock = socket_path_override.unwrap_or_else(get_socket_path);
            let runner_q = Arc::clone(run_command);
            let runner_s = Arc::clone(run_command);
            let report = build_health_report(
                || async move { Ok(probe_host(&sock, HEALTH_PROBE_TIMEOUT_MS).await) },
                || async move {
                    let mut p = Map::new();
                    p.insert("timeoutMs".to_string(), Value::from(HEALTH_CHROME_WAIT_MS));
                    runner_q("queryTabs", p).await
                },
                Some(|| async move { runner_s("hostStatus", Map::new()).await }),
            )
            .await;
            Ok(mcp_text_response(&report))
        }
        "chrome_query_tabs" => {
            let mut p = Map::new();
            p.insert(
                "queryInfo".to_string(),
                args.get("queryInfo").cloned().unwrap_or_else(|| json!({})),
            );
            let res = run_command("queryTabs", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_create_tab" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "url");
            insert_if_present(&mut p, args, "active");
            if let Some(wid) = args.get("windowId").filter(|v| !v.is_null()) {
                p.insert("windowId".to_string(), wid.clone());
            }
            let res = run_command("createTab", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_select_tab" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "activate");
            let res = run_command("selectTab", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_release_tab" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "reason");
            let res = run_command("releaseTab", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_click" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "selector");
            insert_if_present(&mut p, args, "elementId");
            let res = run_command("clickSelector", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_fill" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "selector");
            insert_if_present(&mut p, args, "elementId");
            insert_if_present(&mut p, args, "text");
            let res = run_command("fillSelector", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_select_option" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "selector");
            insert_if_present(&mut p, args, "elementId");
            insert_if_present(&mut p, args, "value");
            let res = run_command("selectOption", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_snapshot_elements" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "showOverlay");
            let res = run_command("snapshotElements", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_get_page_errors" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            let res = run_command("getPageErrors", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_screenshot" => {
            let mut opts = Map::new();
            opts.insert(
                "format".to_string(),
                args.get("format").cloned().unwrap_or_else(|| json!("png")),
            );
            if let Some(q) = args.get("quality") {
                opts.insert("quality".to_string(), q.clone());
            }
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            p.insert("screenshotOptions".to_string(), Value::Object(opts));
            let res = run_command("captureScreenshot", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_capture_video" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "fps");
            insert_if_present(&mut p, args, "duration");
            insert_if_present(&mut p, args, "format");
            insert_if_present(&mut p, args, "quality");
            let res = run_command("captureVideo", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_evaluate" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            insert_if_present(&mut p, args, "expression");
            p.insert(
                "returnByValue".to_string(),
                Value::Bool(args.get("returnByValue").and_then(Value::as_bool) != Some(false)),
            );
            p.insert(
                "awaitPromise".to_string(),
                Value::Bool(args.get("awaitPromise").and_then(Value::as_bool) != Some(false)),
            );
            let res = run_command("evaluateOnPage", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_batch" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "mode");
            insert_if_present(&mut p, args, "stopOnError");
            insert_if_present(&mut p, args, "actions");
            let res = run_command("batch", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_type_text" => {
            let batch = build_type_text_batch(args);
            let res = run_command("batch", batch).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_mouse" => {
            let batch = build_mouse_batch(args);
            let res = run_command("batch", batch).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_extract_content" => {
            let expr = build_extract_content_expression(args);
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            p.insert("expression".to_string(), Value::String(expr));
            p.insert("returnByValue".to_string(), Value::Bool(true));
            p.insert("awaitPromise".to_string(), Value::Bool(true));
            let res = run_command("evaluateOnPage", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_extract_regions" => {
            let expr = build_extract_regions_expression(args);
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            p.insert("expression".to_string(), Value::String(expr));
            p.insert("returnByValue".to_string(), Value::Bool(true));
            p.insert("awaitPromise".to_string(), Value::Bool(true));
            let res = run_command("evaluateOnPage", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_console_logs" => {
            let mut p = Map::new();
            insert_if_present(&mut p, args, "tabId");
            p.insert(
                "timeoutMs".to_string(),
                args.get("timeoutMs")
                    .cloned()
                    .unwrap_or_else(|| json!(2000)),
            );
            let res = run_command("getConsoleLogs", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        "chrome_cleanup_ai_tabs" => {
            let mut p = Map::new();
            p.insert(
                "closeTabs".to_string(),
                Value::Bool(args.get("closeTabs").and_then(Value::as_bool) == Some(true)),
            );
            insert_if_present(&mut p, args, "windowId");
            let res = run_command("cleanupManagedTabs", with_profile(args, p)).await?;
            Ok(mcp_text_response(&res))
        }
        _ => Err(format!("Unknown MCP tool: {tool_name}")),
    }
}

fn batch_screenshot_options_schema() -> Value {
    json!({
        "type": "object",
        "description": "Options for captureScreenshot.",
        "properties": {
            "format": { "type": "string", "enum": ["png", "jpeg", "webp"], "description": "Image format." },
            "quality": { "type": "number", "description": "Compression quality 0-100." },
            "fromSurface": { "type": "boolean", "description": "Capture from surface rather than view." },
            "captureBeyondViewport": { "type": "boolean", "description": "Capture beyond the viewport." }
        }
    })
}

fn batch_command_params_schema() -> Value {
    json!({
        "type": "object",
        "description": "Parameters for allowed sendCommand CDP methods (Input.insertText or Input.dispatchMouseEvent).",
        "properties": {
            "text": { "type": "string", "description": "Text to insert (Input.insertText)." },
            "animateTyping": { "type": "boolean", "description": "Animate typing character-by-character (Input.insertText)." },
            "typingDelayMs": { "type": "number", "description": "Delay per character in ms (Input.insertText)." },
            "typingJitterMs": { "type": "number", "description": "Per-character delay jitter in ms (Input.insertText)." },
            "sound": { "type": "boolean", "description": "Play typing sound (Input.insertText)." },
            "type": { "type": "string", "enum": ["mouseMoved", "mousePressed", "mouseReleased", "mouseWheel"], "description": "Mouse event type (Input.dispatchMouseEvent)." },
            "x": { "type": "number", "description": "X coordinate in pixels (Input.dispatchMouseEvent)." },
            "y": { "type": "number", "description": "Y coordinate in pixels (Input.dispatchMouseEvent)." },
            "button": { "type": "string", "enum": ["none", "left", "middle", "right"], "description": "Mouse button (Input.dispatchMouseEvent)." },
            "clickCount": { "type": "number", "description": "Click count (Input.dispatchMouseEvent)." },
            "modifiers": { "type": "number", "description": "Bit field of pressed modifier keys (Input.dispatchMouseEvent)." },
            "buttons": { "type": "number", "description": "Bit field of pressed mouse buttons (Input.dispatchMouseEvent)." },
            "deltaX": { "type": "number", "description": "Horizontal wheel delta in CSS pixels (Input.dispatchMouseEvent)." },
            "deltaY": { "type": "number", "description": "Vertical wheel delta in CSS pixels (Input.dispatchMouseEvent)." }
        }
    })
}

fn batch_action_item_schema(profile_id_schema: &Value, query_info_schema: &Value) -> Value {
    let mut props = Map::new();
    props.insert(
        "action".into(),
        json!({
            "type": "string",
            "enum": ALLOWED_BATCH_ACTIONS,
            "description": "Allowed Chrome Controller batch action name."
        }),
    );
    props.insert("profileId".into(), profile_id_schema.clone());
    props.insert(
        "tabId".into(),
        json!({ "type": "number", "description": "Target Chrome tab id." }),
    );
    props.insert(
        "url".into(),
        json!({ "type": "string", "description": "URL for createTab or updateTab." }),
    );
    props.insert("active".into(), json!({ "type": "boolean", "description": "Whether the tab or visual highlight is active (createTab, updateTab, visualizeAction)." }));
    props.insert("queryInfo".into(), query_info_schema.clone());
    props.insert(
        "activate".into(),
        json!({ "type": "boolean", "description": "Whether to activate the tab (selectTab)." }),
    );
    props.insert("funcBody".into(), json!({ "type": "string", "description": "JavaScript function body to execute (executeScript)." }));
    props.insert("requiredVersion".into(), json!({ "type": "string", "description": "Chrome DevTools Protocol version, default 1.3." }));
    props.insert("selector".into(), json!({ "type": "string", "description": "CSS selector for clickSelector, fillSelector, or selectOption." }));
    props.insert("elementId".into(), json!({ "type": "number", "description": "Numerical element id tag from snapshotElements." }));
    props.insert(
        "text".into(),
        json!({ "type": "string", "description": "Text to fill into an input (fillSelector)." }),
    );
    props.insert(
        "value".into(),
        json!({ "type": "string", "description": "Option value to select (selectOption)." }),
    );
    props.insert("showOverlay".into(), json!({ "type": "boolean", "description": "Whether to show visual element badges (snapshotElements)." }));
    props.insert(
        "screenshotOptions".into(),
        batch_screenshot_options_schema(),
    );
    props.insert(
        "fps".into(),
        json!({ "type": "number", "description": "Frames per second (captureVideo)." }),
    );
    props.insert(
        "duration".into(),
        json!({ "type": "number", "description": "Recording duration in seconds (captureVideo)." }),
    );
    props.insert("format".into(), json!({ "type": "string", "enum": ["jpeg", "png"], "description": "Frame image format (captureVideo)." }));
    props.insert("quality".into(), json!({ "type": "number", "description": "Frame compression quality 0-100 (captureVideo)." }));
    props.insert("reason".into(), json!({ "type": "string", "description": "Reason shown when releasing a tab (releaseTab)." }));
    props.insert(
        "type".into(),
        json!({ "type": "string", "description": "Visual action type (visualizeAction)." }),
    );
    props.insert(
        "x".into(),
        json!({ "type": "number", "description": "X coordinate in pixels (visualizeAction)." }),
    );
    props.insert(
        "y".into(),
        json!({ "type": "number", "description": "Y coordinate in pixels (visualizeAction)." }),
    );
    props.insert("detail".into(), json!({ "type": "string", "description": "Detail text shown in the overlay feed (visualizeAction)." }));
    props.insert("button".into(), json!({ "type": "string", "enum": ["none", "left", "middle", "right"], "description": "Mouse button (visualizeAction)." }));
    props.insert("expression".into(), json!({ "type": "string", "description": "JavaScript expression to evaluate (evaluateOnPage)." }));
    props.insert("returnByValue".into(), json!({ "type": "boolean", "description": "Return evaluation result by value (evaluateOnPage)." }));
    props.insert(
        "awaitPromise".into(),
        json!({ "type": "boolean", "description": "Await returned promises (evaluateOnPage)." }),
    );
    props.insert("timeoutMs".into(), json!({ "type": "number", "description": "Collection window in ms for getConsoleLogs, or explicit per-item wait in ms." }));
    props.insert("requestTimeoutMs".into(), json!({ "type": "number", "description": "Explicit per-item request timeout in ms (1-120000)." }));
    props.insert("closeTabs".into(), json!({ "type": "boolean", "description": "Close AI Tool tabs instead of releasing them (cleanupManagedTabs)." }));
    props.insert(
        "windowId".into(),
        json!({ "type": "number", "description": "Target window id (cleanupManagedTabs)." }),
    );
    props.insert("hidden".into(), json!({ "type": "boolean", "description": "Hide or show the page overlay (setOverlayHidden)." }));
    props.insert("method".into(), json!({ "type": "string", "enum": BATCH_CDP_METHODS, "description": "Allowed CDP input method for sendCommand." }));
    props.insert("commandParams".into(), batch_command_params_schema());
    json!({
        "type": "object",
        "description": "One Chrome Controller action payload to execute in the batch.",
        "required": ["action"],
        "properties": Value::Object(props)
    })
}

/// Returns the 20 MCP tool descriptors with Gemini-compatible OpenAPI 3.0 schemas.
pub fn mcp_tools_list() -> Vec<Value> {
    let profile_id_schema = json!({
        "type": "string",
        "description": "Optional Chrome profile id (from chrome_query_tabs or chrome_controller_health) when targeting a specific Chrome account/profile.",
    });

    let query_info_schema = json!({
        "type": "object",
        "description": "Chrome tabs.query filter object.",
        "properties": {
            "active": { "type": "boolean", "description": "Whether the tabs are active in their windows." },
            "pinned": { "type": "boolean", "description": "Whether the tabs are pinned." },
            "audible": { "type": "boolean", "description": "Whether the tabs are audible." },
            "muted": { "type": "boolean", "description": "Whether the tabs are muted." },
            "highlighted": { "type": "boolean", "description": "Whether the tabs are highlighted." },
            "discarded": { "type": "boolean", "description": "Whether the tabs are discarded." },
            "autoDiscardable": { "type": "boolean", "description": "Whether the tabs can be discarded automatically by the browser." },
            "currentWindow": { "type": "boolean", "description": "Whether the tabs are in the current window." },
            "lastFocusedWindow": { "type": "boolean", "description": "Whether the tabs are in the last focused window." },
            "status": { "type": "string", "enum": ["unloaded", "loading", "complete"], "description": "Tab loading status." },
            "title": { "type": "string", "description": "Match page titles against a pattern." },
            "url": { "type": "string", "description": "Match tabs against a URL pattern." },
            "groupId": { "type": "number", "description": "ID of the group that the tabs are in." },
            "windowId": { "type": "number", "description": "ID of the parent window." },
            "windowType": { "type": "string", "enum": ["normal", "popup", "panel", "app", "devtools"], "description": "Type of window the tabs are in." },
            "index": { "type": "number", "description": "Position of the tabs within their windows." }
        }
    });

    let batch_action_item_schema = batch_action_item_schema(&profile_id_schema, &query_info_schema);

    vec![
        json!({
            "name": "chrome_controller_health",
            "description": "Check if the Chrome extension is connected and healthy.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "chrome_query_tabs",
            "description": "List visible Chrome tabs across connected profiles.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queryInfo": query_info_schema,
                    "profileId": profile_id_schema
                }
            }
        }),
        json!({
            "name": "chrome_create_tab",
            "description": "Open a URL in Chrome.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "URL to open." },
                    "active": { "type": "boolean", "description": "Make active." },
                    "windowId": { "type": "number", "description": "Target Chrome window id." },
                    "profileId": profile_id_schema
                },
                "required": ["url"]
            }
        }),
        json!({
            "name": "chrome_select_tab",
            "description": "Select controlled tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "activate": { "type": "boolean" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_release_tab",
            "description": "Release controlled tab marker.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "reason": { "type": "string" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_click",
            "description": "Click element by CSS selector or elementId tag.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "selector": { "type": "string" },
                    "elementId": { "type": "number" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_fill",
            "description": "Fill text into input/textarea by selector or elementId tag.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "selector": { "type": "string" },
                    "elementId": { "type": "number" },
                    "text": { "type": "string" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId", "text"]
            }
        }),
        json!({
            "name": "chrome_select_option",
            "description": "Choose option in dropdown select by selector or elementId tag.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "selector": { "type": "string" },
                    "elementId": { "type": "number" },
                    "value": { "type": "string" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId", "value"]
            }
        }),
        json!({
            "name": "chrome_snapshot_elements",
            "description": "Scan interactive page elements with numerical visual tags.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "showOverlay": { "type": "boolean" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_get_page_errors",
            "description": "Retrieve trapped window, console.error, and network errors.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_screenshot",
            "description": "Capture screenshot of Chrome tab via CDP.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "format": { "type": "string", "enum": ["png", "jpeg", "webp"] },
                    "quality": { "type": "number" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_capture_video",
            "description": "Capture video stream from Chrome tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "fps": { "type": "number" },
                    "duration": { "type": "number" },
                    "format": { "type": "string", "enum": ["jpeg", "png"] },
                    "quality": { "type": "number" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_evaluate",
            "description": "Evaluate JS in Chrome tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number" },
                    "expression": { "type": "string" },
                    "returnByValue": { "type": "boolean" },
                    "awaitPromise": { "type": "boolean" },
                    "profileId": profile_id_schema
                },
                "required": ["tabId", "expression"]
            }
        }),
        json!({
            "name": "chrome_batch",
            "description": "Send batch of Chrome actions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["parallel", "sequential"] },
                    "stopOnError": { "type": "boolean" },
                    "actions": {
                        "type": "array",
                        "description": "Ordered list of Chrome Controller action payloads to execute.",
                        "minItems": 1,
                        "items": batch_action_item_schema
                    },
                    "profileId": profile_id_schema
                },
                "required": ["actions"]
            }
        }),
        json!({
            "name": "chrome_type_text",
            "description": "Type text into focused Chrome field with realistic typing delay or instant mode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number", "description": "Chrome tab id." },
                    "text": { "type": "string", "description": "Text to insert." },
                    "typingDelayMs": { "type": "number", "description": "Delay per character in ms. Default 50." },
                    "sound": { "type": "boolean", "description": "Enable typing sounds. Default true." },
                    "instant": { "type": "boolean", "description": "Insert instantly without delay. Default false." },
                    "profileId": profile_id_schema
                },
                "required": ["tabId", "text"]
            }
        }),
        json!({
            "name": "chrome_mouse",
            "description": "Simulate mouse movement or click in Chrome tab via CDP.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number", "description": "Chrome tab id." },
                    "action": { "type": "string", "enum": ["move", "press", "release", "click"], "description": "Mouse action." },
                    "x": { "type": "number", "description": "X coordinate in pixels." },
                    "y": { "type": "number", "description": "Y coordinate in pixels." },
                    "button": { "type": "string", "enum": ["none", "left", "middle", "right"], "description": "Mouse button." },
                    "clickCount": { "type": "number", "description": "Click count. Default 1." },
                    "profileId": profile_id_schema
                },
                "required": ["tabId", "action", "x", "y"]
            }
        }),
        json!({
            "name": "chrome_extract_content",
            "description": "Extract structured text content (headings, sections, links, tables) from a Chrome tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number", "description": "Chrome tab id." },
                    "maxDepth": { "type": "number", "description": "Max heading depth 1-6. Default 3." },
                    "maxLength": { "type": "number", "description": "Max total length. Default 15000." },
                    "includeLinks": { "type": "boolean", "description": "Include extracted links. Default true." },
                    "includeTables": { "type": "boolean", "description": "Include table data. Default true." },
                    "untruncated": { "type": "boolean", "description": "Bypass truncation. Default false." },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_extract_regions",
            "description": "Extract visible text regions/cards from a Chrome tab page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number", "description": "Chrome tab id." },
                    "minTextLength": { "type": "number", "description": "Min text length. Default 30." },
                    "maxResults": { "type": "number", "description": "Max results. Default 50." },
                    "untruncated": { "type": "boolean", "description": "Return full text without truncation." },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_console_logs",
            "description": "Capture console log entries from a Chrome tab page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": { "type": "number", "description": "Chrome tab id." },
                    "timeoutMs": { "type": "number", "description": "Collection window in ms. Default 2000." },
                    "profileId": profile_id_schema
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "chrome_cleanup_ai_tabs",
            "description": "Clean up or release tabs managed by AI tools.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "closeTabs": { "type": "boolean", "description": "Close tabs instead of releasing. Default false." },
                    "windowId": { "type": "number", "description": "Target window id." },
                    "profileId": profile_id_schema
                }
            }
        }),
    ]
}

fn jsonrpc_result(id: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

fn negotiate_protocol_version(params: Option<&Map<String, Value>>) -> &'static str {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    if let Some(req) = requested {
        if let Some(&matched) = SUPPORTED_MCP_PROTOCOL_VERSIONS.iter().find(|&&v| v == req) {
            return matched;
        }
    }
    SUPPORTED_MCP_PROTOCOL_VERSIONS[0]
}

/// Runs the MCP stdio server over OS `stdin`/`stdout`.
pub async fn run_mcp_stdio_server() -> i32 {
    let runner = default_command_runner();
    run_mcp_server_with_stdio(tokio::io::stdin(), tokio::io::stdout(), runner, None).await
}

/// Runs the MCP JSON-RPC 2.0 stdio transport over arbitrary async streams.
pub async fn run_mcp_server_with_stdio<R, W>(
    mut input: R,
    mut output: W,
    run_command: CommandRunner,
    socket_path_override: Option<PathBuf>,
) -> i32
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_handle = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(mut bytes) = serde_json::to_vec(&msg) else {
                continue;
            };
            bytes.push(b'\n');
            if output.write_all(&bytes).await.is_err() {
                break;
            }
            if output.flush().await.is_err() {
                break;
            }
        }
    });

    let mut pending: Vec<u8> = Vec::new();
    let mut discarding_oversized = false;
    let mut in_flight: JoinSet<()> = JoinSet::new();
    let mut buf = [0u8; 32 * 1024];

    let process_line = |raw_line: &[u8],
                        out_tx: &mpsc::UnboundedSender<Value>,
                        in_flight: &mut JoinSet<()>| {
        if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
            return;
        }
        let Ok(text) = std::str::from_utf8(raw_line) else {
            let _ = out_tx.send(jsonrpc_error(&Value::Null, -32700, "Parse error"));
            return;
        };
        let parsed: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => {
                let _ = out_tx.send(jsonrpc_error(&Value::Null, -32700, "Parse error"));
                return;
            }
        };
        let Some(req) = parsed.as_object() else {
            let _ = out_tx.send(jsonrpc_error(&Value::Null, -32600, "Invalid Request"));
            return;
        };
        if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let _ = out_tx.send(jsonrpc_error(&id, -32600, "Invalid Request"));
            return;
        }
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let _ = out_tx.send(jsonrpc_error(&id, -32600, "Invalid Request"));
            return;
        };

        let Some(id_val) = req.get("id").filter(|v| !v.is_null()).cloned() else {
            // JSON-RPC notifications (e.g. `notifications/initialized`) have no id and expect no reply.
            return;
        };
        let params = req.get("params").and_then(Value::as_object);

        match method {
            "initialize" => {
                let version = negotiate_protocol_version(params);
                let _ = out_tx.send(jsonrpc_result(
                    &id_val,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION,
                        }
                    }),
                ));
            }
            "ping" => {
                let _ = out_tx.send(jsonrpc_result(&id_val, json!({})));
            }
            "tools/list" => {
                let _ = out_tx.send(jsonrpc_result(
                    &id_val,
                    json!({ "tools": mcp_tools_list() }),
                ));
            }
            "tools/call" => {
                let Some(p) = params else {
                    let _ = out_tx.send(jsonrpc_error(&id_val, -32602, "Invalid params"));
                    return;
                };
                let Some(tool_name) = p.get("name").and_then(Value::as_str).map(str::to_string)
                else {
                    let _ = out_tx.send(jsonrpc_error(
                        &id_val,
                        -32602,
                        "Invalid params: missing tool name",
                    ));
                    return;
                };
                let tool_args = match p.get("arguments") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(m)) => m.clone(),
                    Some(_) => {
                        let _ = out_tx.send(jsonrpc_error(
                            &id_val,
                            -32602,
                            "Invalid params: arguments must be an object",
                        ));
                        return;
                    }
                };
                let tx = out_tx.clone();
                let runner = Arc::clone(&run_command);
                let sock = socket_path_override.clone();
                in_flight.spawn(async move {
                    let resp =
                        match handle_mcp_tool_call(&tool_name, &tool_args, &runner, sock).await {
                            Ok(res) => jsonrpc_result(&id_val, res),
                            Err(msg) => jsonrpc_result(
                                &id_val,
                                json!({
                                    "isError": true,
                                    "content": [{ "type": "text", "text": format!("Error: {msg}") }]
                                }),
                            ),
                        };
                    let _ = tx.send(resp);
                });
            }
            _ => {
                let _ = out_tx.send(jsonrpc_error(
                    &id_val,
                    -32601,
                    format!("Method not found: {method}"),
                ));
            }
        }
    };

    loop {
        tokio::select! {
            Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
            read_res = input.read(&mut buf) => {
                match read_res {
                    Ok(0) => {
                        if discarding_oversized {
                            let _ = out_tx.send(jsonrpc_error(
                                &Value::Null,
                                -32600,
                                "Invalid Request: message exceeds 64MB buffer limit",
                            ));
                        } else if !pending.is_empty() {
                            let line = std::mem::take(&mut pending);
                            let line = line.strip_suffix(b"\r").unwrap_or(&line);
                            process_line(line, &out_tx, &mut in_flight);
                        }
                        break;
                    }
                    Ok(n) => {
                        let mut offset = 0usize;
                        let chunk = &buf[..n];
                        while offset < chunk.len() {
                            if let Some(rel_nl) = chunk[offset..].iter().position(|&b| b == b'\n') {
                                let nl = offset + rel_nl;
                                let seg = &chunk[offset..nl];
                                if discarding_oversized {
                                    discarding_oversized = false;
                                    pending.clear();
                                    pending.shrink_to(0);
                                    let _ = out_tx.send(jsonrpc_error(
                                        &Value::Null,
                                        -32600,
                                        "Invalid Request: message exceeds 64MB buffer limit",
                                    ));
                                } else if pending.len() + seg.len() > MAX_MCP_STDIN_BUFFER_BYTES {
                                    pending.clear();
                                    pending.shrink_to(0);
                                    let _ = out_tx.send(jsonrpc_error(
                                        &Value::Null,
                                        -32600,
                                        "Invalid Request: message exceeds 64MB buffer limit",
                                    ));
                                } else if pending.is_empty() {
                                    let line = seg.strip_suffix(b"\r").unwrap_or(seg);
                                    process_line(line, &out_tx, &mut in_flight);
                                } else {
                                    pending.extend_from_slice(seg);
                                    let line = std::mem::take(&mut pending);
                                    let line = line.strip_suffix(b"\r").unwrap_or(&line);
                                    process_line(line, &out_tx, &mut in_flight);
                                }
                                if out_tx.is_closed() {
                                    break;
                                }
                                offset = nl + 1;
                            } else {
                                let tail = &chunk[offset..];
                                if !discarding_oversized {
                                    if pending.len() + tail.len() > MAX_MCP_STDIN_BUFFER_BYTES {
                                        discarding_oversized = true;
                                        pending.clear();
                                        pending.shrink_to(0);
                                    } else {
                                        pending.extend_from_slice(tail);
                                    }
                                }
                                break;
                            }
                        }
                        if out_tx.is_closed() {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!("MCP stdin read error: {err}");
                        break;
                    }
                }
            }
        }
    }

    while in_flight.join_next().await.is_some() {}
    drop(out_tx);
    let _ = writer_handle.await;
    0
}
