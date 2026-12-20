//! CLI/IPC bridge (`chrome-controller call`) invoked by the thin TypeScript Pi extension.
//!
//! Uses the exact Pi transport & relay-fallback policy:
//! - Tries Native Messaging IPC (`send_ipc_request`) first unless `CHROME_CONTROLLER_URL` is set
//!   for non-native-only actions.
//! - Sensitive / guarded / `hostPing` / `hostStatus` requests NEVER leave local IPC for the relay.
//! - Only `IpcFailureKind::Unavailable` triggers relay fallback when explicitly enabled via
//!   `CHROME_CONTROLLER_ALLOW_RELAY=1`, `HTTP_PORT`, or `CHROME_CONTROLLER_URL`.

use crate::chrome_wait::{
    chrome_wait_ms, chrome_work_ms, ipc_client_timeout_ms, with_chrome_wait,
    DEFAULT_CHROME_WAIT_MS, FRAME_CAPTURE_ALLOWANCE_MS, HEALTH_CHROME_WAIT_MS, HOST_LOCAL_WAIT_MS,
    KEYSTROKE_ALLOWANCE_MS, MAX_CHROME_WAIT_MS,
};
use crate::constants::{ALLOWED_BATCH_ACTIONS, BATCH_CDP_METHODS, MAX_MCP_STDIN_BUFFER_BYTES};
use crate::error::{ControllerError, IpcError, IpcFailureKind};
use crate::guarded::{build_guarded_extraction_expression, build_guarded_injection_expression};
use crate::ipc_client::{describe_ipc_failure, send_ipc_request};
use crate::paths::get_socket_path;
use crate::relay_client::{get_relay_health, resolve_pi_relay_config, send_relay_http_request};
use crate::tool_helpers::{
    build_extract_content_expression, build_extract_regions_expression, build_mouse_batch,
    build_type_text_batch, is_native_only_request,
};
use crate::watchdog::{probe_host, HostState};
use serde_json::{json, Map, Value};
use std::path::Path;
use tokio::io::AsyncReadExt;

const PI_RELAY_HINT: &str = "set CHROME_CONTROLLER_ALLOW_RELAY=1 or CHROME_CONTROLLER_URL";
const MAX_IPC_TIMEOUT_OVERRIDE_MS: u64 = i32::MAX as u64;

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn pi_relay_allowed() -> bool {
    non_empty_env("CHROME_CONTROLLER_ALLOW_RELAY").as_deref() == Some("1")
        || non_empty_env("HTTP_PORT").is_some()
}

fn describe_pi_ipc_failure(error: &IpcError, socket_path: &Path, native_only: bool) -> IpcError {
    if error.kind == IpcFailureKind::Unavailable && native_only {
        return IpcError::unavailable(format!(
            "NATIVE_IPC_UNAVAILABLE: Native Messaging IPC at {} is unavailable ({}). \
This action carries sensitive data and is never sent over the relay.",
            socket_path.display(),
            error.message
        ));
    }
    describe_ipc_failure(error, socket_path, PI_RELAY_HINT)
}

async fn try_pi_ipc(
    payload: &Map<String, Value>,
    ipc_timeout_override_ms: Option<u64>,
) -> Result<Option<Map<String, Value>>, ControllerError> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let native_only = is_native_only_request(action, payload);
    if non_empty_env("CHROME_CONTROLLER_URL").is_some() && !native_only {
        return Ok(None);
    }

    let socket_path = get_socket_path();
    let timeout_ms =
        ipc_timeout_override_ms.unwrap_or_else(|| ipc_client_timeout_ms(action, payload));
    match send_ipc_request(
        &socket_path,
        &Value::Object(payload.clone()),
        timeout_ms,
        None,
    )
    .await
    {
        Ok(resp) => Ok(Some(resp)),
        Err(ControllerError::Ipc(err)) => {
            if err.kind == IpcFailureKind::Unavailable && native_only {
                return Err(describe_pi_ipc_failure(&err, &socket_path, true).into());
            }
            if err.kind != IpcFailureKind::Unavailable || !pi_relay_allowed() {
                return Err(describe_pi_ipc_failure(&err, &socket_path, native_only).into());
            }
            eprintln!(
                "[chrome-controller-pi] Native Messaging IPC unavailable ({}), falling back to HTTP relay...",
                err.message
            );
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

/// Executes one Pi request (IPC primary, optional loopback relay fallback) and returns the raw response object.
pub async fn pi_chrome_request(
    mut request: Map<String, Value>,
    ipc_timeout_override_ms: Option<u64>,
) -> Result<Value, ControllerError> {
    request.remove("op");
    request.remove("ipcTimeoutMs");
    let action = request
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut payload = with_chrome_wait(&action, &request).map_err(ControllerError::InvalidInput)?;
    if !action.is_empty() {
        payload.insert("action".to_string(), Value::String(action.clone()));
    }

    if let Some(ipc_resp) = try_pi_ipc(&payload, ipc_timeout_override_ms).await? {
        return Ok(Value::Object(ipc_resp));
    }

    let relay_cfg = resolve_pi_relay_config()?;
    let http_wait = ipc_client_timeout_ms(&action, &payload);
    let (status, body) =
        send_relay_http_request(&relay_cfg, &Value::Object(payload), http_wait).await?;
    let is_success = body.get("success").and_then(Value::as_bool) == Some(true);
    if !status.is_success() && !is_success {
        let msg = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Chrome Controller returned HTTP {}", status.as_u16()));
        return Err(ControllerError::Relay(msg));
    }
    Ok(Value::Object(body))
}

fn liveness_to_health_fields(res: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "extensionConnected".to_string(),
        Value::Bool(res.get("chromeConnected").and_then(Value::as_bool) == Some(true)),
    );
    out.insert(
        "sensitiveExtractionInProgress".to_string(),
        Value::Bool(
            res.get("sensitiveExtractionInProgress")
                .and_then(Value::as_bool)
                == Some(true),
        ),
    );
    out.insert(
        "browserOutputQuarantined".to_string(),
        Value::Bool(res.get("browserOutputQuarantined").and_then(Value::as_bool) == Some(true)),
    );
    out
}

async fn pi_host_state(ipc_timeout_override_ms: Option<u64>) -> Map<String, Value> {
    let ping = json!({ "action": "hostPing" });
    let ping_map = ping.as_object().expect("object");
    let timeout_ms =
        ipc_timeout_override_ms.unwrap_or_else(|| ipc_client_timeout_ms("hostPing", ping_map));
    let Ok(pong) = send_ipc_request(&get_socket_path(), &ping, timeout_ms, None).await else {
        return Map::new();
    };
    if pong.get("success").and_then(Value::as_bool) != Some(true) {
        return Map::new();
    }
    let Some(res) = pong.get("result").and_then(Value::as_object) else {
        return Map::new();
    };
    liveness_to_health_fields(res)
}

async fn fetch_pi_relay_health() -> Result<Value, ControllerError> {
    let relay_cfg = resolve_pi_relay_config()?;
    let (status, body) = get_relay_health(&relay_cfg, HEALTH_CHROME_WAIT_MS).await?;
    if !status.is_success() {
        let msg = body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!("Chrome Controller health returned HTTP {}", status.as_u16())
            });
        return Err(ControllerError::Relay(msg));
    }
    Ok(Value::Object(body))
}

/// Executes the Pi extension's `chrome_controller_health` probe (probe_host first, relay `/health` fallback).
pub async fn pi_chrome_health(
    ipc_timeout_override_ms: Option<u64>,
) -> Result<Value, ControllerError> {
    if non_empty_env("CHROME_CONTROLLER_URL").is_some() {
        return fetch_pi_relay_health().await;
    }

    let socket_path = get_socket_path();
    let probe_timeout = ipc_timeout_override_ms.unwrap_or(HOST_LOCAL_WAIT_MS);
    let probe = probe_host(&socket_path, probe_timeout).await;

    match probe.state {
        HostState::Down | HostState::StaleSocket => {
            if !pi_relay_allowed() {
                return Err(describe_pi_ipc_failure(
                    &IpcError::unavailable(probe.detail),
                    &socket_path,
                    false,
                )
                .into());
            }
            return fetch_pi_relay_health().await;
        }
        HostState::Wedged => {
            let ipc_err = if probe.detail.contains("did not answer") {
                IpcError::timeout(format!(
                    "hostPing did not answer within {probe_timeout}ms ({})",
                    probe.detail
                ))
            } else {
                IpcError::protocol(probe.detail)
            };
            return Err(describe_pi_ipc_failure(&ipc_err, &socket_path, false).into());
        }
        HostState::Error => {
            return Ok(json!({
                "success": false,
                "hostState": "error",
                "extensionConnected": false,
                "mode": "NativeMessagingIPC",
                "error": probe.detail,
            }));
        }
        HostState::Alive => {}
    }

    if let Some(liveness) = probe.liveness.as_ref() {
        let locked = liveness
            .get("sensitiveExtractionInProgress")
            .and_then(Value::as_bool)
            == Some(true);
        let quarantined = liveness
            .get("browserOutputQuarantined")
            .and_then(Value::as_bool)
            == Some(true);
        if locked || quarantined {
            let mut out = Map::new();
            out.insert("success".to_string(), Value::Bool(false));
            out.insert(
                "mode".to_string(),
                Value::String("NativeMessagingIPC".to_string()),
            );
            out.insert(
                "error".to_string(),
                Value::String(
                    if quarantined {
                        "Browser output is quarantined following a guarded extraction failure."
                    } else {
                        "Browser output is locked during guarded extraction"
                    }
                    .to_string(),
                ),
            );
            for (k, v) in liveness_to_health_fields(liveness) {
                out.insert(k, v);
            }
            return Ok(Value::Object(out));
        }
    }

    let mut q = Map::new();
    q.insert("action".to_string(), Value::String("queryTabs".to_string()));
    q.insert("timeoutMs".to_string(), Value::from(HEALTH_CHROME_WAIT_MS));
    if let Some(ipc_resp) = try_pi_ipc(&q, ipc_timeout_override_ms).await? {
        if ipc_resp.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(json!({
                "success": true,
                "extensionConnected": true,
                "mode": "NativeMessagingIPC",
            }));
        }
        let mut out = Map::new();
        out.insert("success".to_string(), Value::Bool(false));
        out.insert(
            "mode".to_string(),
            Value::String("NativeMessagingIPC".to_string()),
        );
        let err = ipc_resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Native host answered queryTabs with success:false");
        out.insert("error".to_string(), Value::String(err.to_string()));
        let state_fields = match probe.liveness.as_ref() {
            Some(liveness) => liveness_to_health_fields(liveness),
            None => pi_host_state(ipc_timeout_override_ms).await,
        };
        for (k, v) in state_fields {
            out.insert(k, v);
        }
        return Ok(Value::Object(out));
    }

    fetch_pi_relay_health().await
}

fn print_call_usage() {
    eprintln!(
        "Usage:\n  \
chrome-controller call --stdin\n  \
chrome-controller call '<json-payload>'\n  \
chrome-controller call --op <request|health|extract-content|extract-regions> [--ipc-timeout-ms <ms>]"
    );
}

/// CLI entrypoint for `chrome-controller call` invoked by `src/index.ts`.
pub async fn run_pi_call_cli(argv: &[String]) -> i32 {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        print_call_usage();
        return 0;
    }

    let mut use_stdin = false;
    let mut op_override: Option<String> = None;
    let mut ipc_timeout_override: Option<u64> = None;
    let mut inline_json: Option<String> = None;

    let mut i = 0usize;
    while i < argv.len() {
        match argv[i].as_str() {
            "--stdin" => {
                use_stdin = true;
                i += 1;
            }
            "--op" => {
                let Some(v) = argv.get(i + 1) else {
                    eprintln!("--op requires a value");
                    return 2;
                };
                op_override = Some(v.clone());
                i += 2;
            }
            "--ipc-timeout-ms" => {
                let Some(v) = argv
                    .get(i + 1)
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|&n| (1..=MAX_IPC_TIMEOUT_OVERRIDE_MS).contains(&n))
                else {
                    eprintln!(
                        "--ipc-timeout-ms requires an integer from 1 to {MAX_IPC_TIMEOUT_OVERRIDE_MS}"
                    );
                    return 2;
                };
                ipc_timeout_override = Some(v);
                i += 2;
            }
            other if inline_json.is_none() && !other.starts_with("--") => {
                inline_json = Some(other.to_string());
                i += 1;
            }
            unknown => {
                eprintln!("Unknown option: {unknown}");
                print_call_usage();
                return 2;
            }
        }
    }

    let raw_input = if use_stdin || inline_json.is_none() {
        let mut raw_bytes = Vec::new();
        if let Err(err) = tokio::io::stdin()
            .take((MAX_MCP_STDIN_BUFFER_BYTES + 1) as u64)
            .read_to_end(&mut raw_bytes)
            .await
        {
            eprintln!("Failed reading stdin JSON: {err}");
            return 1;
        }
        if raw_bytes.len() > MAX_MCP_STDIN_BUFFER_BYTES {
            eprintln!("Stdin JSON exceeds maximum size ({MAX_MCP_STDIN_BUFFER_BYTES} bytes)");
            return 2;
        }
        match String::from_utf8(raw_bytes) {
            Ok(s) => s,
            Err(_) => {
                eprintln!("Stdin JSON must be valid UTF-8");
                return 2;
            }
        }
    } else {
        inline_json.unwrap_or_default()
    };

    let parsed: Map<String, Value> = if raw_input.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(&raw_input) {
            Ok(Value::Object(m)) => m,
            Ok(_) => {
                eprintln!("Payload must be a JSON object");
                return 2;
            }
            Err(err) => {
                eprintln!("Invalid JSON input: {err}");
                return 2;
            }
        }
    };

    let json_timeout_override = match parsed.get("ipcTimeoutMs") {
        None | Some(Value::Null) => None,
        Some(v) => match crate::chrome_wait::json_safe_u64(v)
            .filter(|&n| (1..=MAX_IPC_TIMEOUT_OVERRIDE_MS).contains(&n))
        {
            Some(n) => Some(n),
            None => {
                eprintln!(
                    "ipcTimeoutMs requires an integer from 1 to {MAX_IPC_TIMEOUT_OVERRIDE_MS}"
                );
                return 2;
            }
        },
    };
    let timeout_override = ipc_timeout_override.or(json_timeout_override);
    let op = op_override
        .as_deref()
        .or_else(|| parsed.get("op").and_then(Value::as_str))
        .unwrap_or("request");

    let res = match op {
        "health" => pi_chrome_health(timeout_override).await,
        "extract-content" => {
            let args = parsed
                .get("args")
                .and_then(Value::as_object)
                .unwrap_or(&parsed);
            let expr = build_extract_content_expression(args);
            let mut req = Map::new();
            req.insert(
                "action".to_string(),
                Value::String("evaluateOnPage".to_string()),
            );
            if let Some(tid) = args.get("tabId").filter(|v| !v.is_null()) {
                req.insert("tabId".to_string(), tid.clone());
            }
            if let Some(pid) = args.get("profileId").filter(|v| !v.is_null()) {
                req.insert("profileId".to_string(), pid.clone());
            }
            req.insert("expression".to_string(), Value::String(expr));
            req.insert("returnByValue".to_string(), Value::Bool(true));
            req.insert("awaitPromise".to_string(), Value::Bool(true));
            pi_chrome_request(req, timeout_override).await
        }
        "extract-regions" => {
            let args = parsed
                .get("args")
                .and_then(Value::as_object)
                .unwrap_or(&parsed);
            let expr = build_extract_regions_expression(args);
            let mut req = Map::new();
            req.insert(
                "action".to_string(),
                Value::String("evaluateOnPage".to_string()),
            );
            if let Some(tid) = args.get("tabId").filter(|v| !v.is_null()) {
                req.insert("tabId".to_string(), tid.clone());
            }
            if let Some(pid) = args.get("profileId").filter(|v| !v.is_null()) {
                req.insert("profileId".to_string(), pid.clone());
            }
            req.insert("expression".to_string(), Value::String(expr));
            req.insert("returnByValue".to_string(), Value::Bool(true));
            req.insert("awaitPromise".to_string(), Value::Bool(true));
            pi_chrome_request(req, timeout_override).await
        }
        "chrome-wait" => {
            let action = parsed.get("action").and_then(Value::as_str).unwrap_or("");
            let params = parsed
                .get("params")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let work_ms = chrome_work_ms(action, &params);
            Ok(chrome_wait_ms(action, &params).map(|ms| {
                json!({
                    "chromeWaitMs": ms,
                    "chromeWorkMs": work_ms,
                    "defaultChromeWaitMs": DEFAULT_CHROME_WAIT_MS,
                    "maxChromeWaitMs": MAX_CHROME_WAIT_MS,
                    "healthChromeWaitMs": HEALTH_CHROME_WAIT_MS,
                    "frameCaptureAllowanceMs": FRAME_CAPTURE_ALLOWANCE_MS,
                    "keystrokeAllowanceMs": KEYSTROKE_ALLOWANCE_MS,
                    "allowedBatchActions": ALLOWED_BATCH_ACTIONS,
                    "batchCdpMethods": BATCH_CDP_METHODS,
                })
            }))
            .and_then(|inner| inner.map_err(ControllerError::InvalidInput))
        }
        "batch-helper" => {
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
            let args = parsed
                .get("args")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match kind {
                "typeText" => Ok(Value::Object(build_type_text_batch(&args))),
                "mouse" => build_mouse_batch(&args)
                    .map(Value::Object)
                    .map_err(ControllerError::InvalidInput),
                other => Err(ControllerError::InvalidInput(format!(
                    "Unknown batch-helper kind: {other}"
                ))),
            }
        }
        "guarded-expr" => {
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
            let params = parsed
                .get("params")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let expr_res = match kind {
                "extract" => build_guarded_extraction_expression(&params),
                "inject" => {
                    let selector = params.get("selector").and_then(Value::as_str).unwrap_or("");
                    let value = params.get("value").and_then(Value::as_str).unwrap_or("");
                    build_guarded_injection_expression(selector, value)
                }
                other => Err(format!("Unknown guarded-expr kind: {other}")),
            };
            expr_res
                .map(|expression| json!({ "expression": expression }))
                .map_err(ControllerError::InvalidInput)
        }
        "request" => {
            let mut req = parsed
                .get("request")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or(parsed);
            req.remove("op");
            req.remove("ipcTimeoutMs");
            pi_chrome_request(req, timeout_override).await
        }
        other => {
            eprintln!("Unknown call operation: {other}");
            return 2;
        }
    };

    match res {
        Ok(val) => {
            println!(
                "{}",
                serde_json::to_string(&val).unwrap_or_else(|_| "{}".into())
            );
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}
