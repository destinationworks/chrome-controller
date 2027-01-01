//! Integration tests for MCP stdio server: Gemini OpenAPI schema validator,
//! split-UTF-8 framing, 64MB oversize recovery, EOF-in-flight completion,
//! `build_health_report`, and fail-closed `send_command` relay routing rules.

use chrome_controller::constants::{MAX_MCP_STDIN_BUFFER_BYTES, SUPPORTED_MCP_PROTOCOL_VERSIONS};
use chrome_controller::discovery::{current_iso8601_utc, write_discovery, DiscoveryInfo};
use chrome_controller::error::{ControllerError, IpcFailureKind};
use chrome_controller::mcp::*;
use chrome_controller::watchdog::{HostState, ProbeResult};
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvReset(Vec<(&'static str, Option<String>)>);

impl EnvReset {
    fn clear_and_set(pairs: &[(&'static str, &str)]) -> Self {
        const SCRUB: &[&str] = &[
            "CHROME_CONTROLLER_ALLOW_RELAY",
            "CHROME_CONTROLLER_URL",
            "CHROME_CONTROLLER_API_KEY",
            "CHROME_CONTROLLER_INSTANCE",
            "CHROME_CONTROLLER_SOCKET",
            "CHROME_CONTROLLER_IPC_POLICY",
            "CHROME_CONTROLLER_PQC_DIR",
            "CHROME_CONTROLLER_ROOT_VK",
            "CHROME_CONTROLLER_PEER_AUTH_VK",
            "CHROME_CONTROLLER_MIN_POLICY_SEQ",
            "CHROME_CONTROLLER_POLICY_FLOOR_FILE",
            "CHROME_CONTROLLER_POLICY_MANIFEST",
            "CHROME_CONTROLLER_CLIENT_KEY_FILE",
            "CHROME_CONTROLLER_SERVER_KEY_FILE",
            "CHROME_CONTROLLER_PINNED_CLIENT_VKS",
            "HTTP_PORT",
            "API_KEY",
            "XDG_RUNTIME_DIR",
            "HOME",
        ];
        let mut prev = Vec::new();
        for &k in SCRUB {
            prev.push((k, std::env::var(k).ok()));
            std::env::remove_var(k);
        }
        for &(k, v) in pairs {
            prev.push((k, std::env::var(k).ok()));
            std::env::set_var(k, v);
        }
        Self(prev)
    }
}

impl Drop for EnvReset {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..).rev() {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn validate_gemini_schema(node: &Value, path: &str) {
    let forbidden = [
        "$schema",
        "$ref",
        "$defs",
        "definitions",
        "anyOf",
        "oneOf",
        "allOf",
        "not",
        "additionalProperties",
        "patternProperties",
        "minLength",
        "maxLength",
        "pattern",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "default",
        "const",
        "examples",
    ];
    let obj = node
        .as_object()
        .unwrap_or_else(|| panic!("Schema node at {path} must be an object"));
    for kw in forbidden {
        assert!(
            !obj.contains_key(kw),
            "Unsupported Gemini OpenAPI keyword '{kw}' found at {path}"
        );
    }

    let typ = obj.get("type");
    assert!(
        typ.is_none_or(Value::is_string),
        "Type at {path} must be a single string (no nullable/union array), got {typ:?}"
    );
    if let Some(t) = typ.and_then(Value::as_str) {
        if t == "array" {
            let items = obj
                .get("items")
                .unwrap_or_else(|| panic!("Array schema at {path} must declare 'items'"));
            validate_gemini_schema(items, &format!("{path}.items"));
        }
        if t == "object" {
            let props = obj
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("Object schema at {path} must declare 'properties'"));
            // Top-level inputSchema may be empty only for zero-arg tools like chrome_controller_health;
            // nested object schemas must have non-empty properties.
            if path.contains('.') {
                assert!(
                    !props.is_empty(),
                    "Nested object schema at {path} must declare non-empty properties"
                );
            }
            if let Some(req) = obj.get("required") {
                let req_arr = req
                    .as_array()
                    .unwrap_or_else(|| panic!("required at {path} must be an array"));
                for r in req_arr {
                    let key = r
                        .as_str()
                        .unwrap_or_else(|| panic!("required entry at {path} must be string"));
                    assert!(
                        props.contains_key(key),
                        "required field '{key}' at {path} missing from properties"
                    );
                }
            }
            for (k, v) in props {
                validate_gemini_schema(v, &format!("{path}.properties.{k}"));
            }
        }
    }
}

#[test]
fn validate_gemini_schema_rejects_invalid_schemas() {
    let invalid_cases = [
        json!({ "type": "array" }),
        json!({ "type": "object", "properties": { "nested": { "type": "object", "properties": {} } } }),
        json!({ "type": "object", "properties": { "x": { "type": "string", "default": "a" } } }),
        json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["missing"] }),
    ];
    for case in invalid_cases {
        let res = std::panic::catch_unwind(|| validate_gemini_schema(&case, "root"));
        assert!(res.is_err(), "validator must reject invalid schema: {case}");
    }
}

#[test]
fn all_20_mcp_tool_schemas_satisfy_gemini_openapi_subset() {
    let tools = mcp_tools_list();
    assert_eq!(tools.len(), 20);
    let expected = [
        "chrome_controller_health",
        "chrome_query_tabs",
        "chrome_create_tab",
        "chrome_select_tab",
        "chrome_release_tab",
        "chrome_click",
        "chrome_fill",
        "chrome_select_option",
        "chrome_snapshot_elements",
        "chrome_get_page_errors",
        "chrome_screenshot",
        "chrome_capture_video",
        "chrome_evaluate",
        "chrome_batch",
        "chrome_type_text",
        "chrome_mouse",
        "chrome_extract_content",
        "chrome_extract_regions",
        "chrome_console_logs",
        "chrome_cleanup_ai_tabs",
    ];
    let names: HashSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for exp in expected {
        assert!(names.contains(exp), "Missing MCP tool {exp}");
    }
    for tool in &tools {
        let name = tool["name"].as_str().unwrap();
        validate_gemini_schema(&tool["inputSchema"], name);
    }
}

#[tokio::test]
async fn mcp_stdio_handles_init_notifications_split_utf8_oversize_and_eof_in_flight() {
    let (server_in, mut client_in_tx) = tokio::io::duplex(256 * 1024);
    let (client_out_rx, server_out) = tokio::io::duplex(256 * 1024);

    let recorded = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let rec_clone = Arc::clone(&recorded);
    let runner: CommandRunner = Arc::new(move |action, params| {
        let rec = Arc::clone(&rec_clone);
        let action_s = action.to_string();
        Box::pin(async move {
            rec.lock()
                .unwrap()
                .push((action_s.clone(), Value::Object(params.clone())));
            if action_s == "evaluateOnPage" {
                tokio::time::sleep(Duration::from_millis(80)).await;
                return Ok(
                    json!({ "ok": true, "exprLen": params["expression"].as_str().unwrap_or("").len() }),
                );
            }
            Ok(json!([]))
        })
    });

    let srv_task = tokio::spawn(async move {
        run_mcp_server_with_stdio(server_in, server_out, runner, None).await
    });

    let mut lines = BufReader::new(client_out_rx).lines();

    // 1. initialize (unknown version falls back cleanly; supported version echoes)
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":100,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"1999-01-01\"}}\n")
        .await
        .unwrap();
    let fallback_init: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(
        fallback_init["result"]["protocolVersion"],
        json!(SUPPORTED_MCP_PROTOCOL_VERSIONS[0])
    );

    client_in_tx
        .write_all(
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"{}\"}}}}\n",
                SUPPORTED_MCP_PROTOCOL_VERSIONS[1]
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let init_resp: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(
        init_resp["result"]["protocolVersion"],
        json!(SUPPORTED_MCP_PROTOCOL_VERSIONS[1])
    );

    // 2. Notification produces zero output; ping & tools/list respond; error codes -32700/-32601/-32602 work
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    let ping_resp: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ping_resp["id"], json!(2));
    assert_eq!(ping_resp["result"], json!({}));

    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"tools/list\",\"params\":{}}\n")
        .await
        .unwrap();
    let list_resp: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 20);

    client_in_tx.write_all(b"{bad-json\n").await.unwrap();
    let parse_err: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(parse_err["error"]["code"], json!(-32700));

    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":22,\"method\":\"no/suchMethod\"}\n")
        .await
        .unwrap();
    let meth_err: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(meth_err["error"]["code"], json!(-32601));

    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":23,\"method\":\"tools/call\",\"params\":{}}\n")
        .await
        .unwrap();
    let params_err: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(params_err["error"]["code"], json!(-32602));

    for (req_id, bad_args) in [(24, json!([])), (25, json!("not-an-object"))] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": { "name": "chrome_query_tabs", "arguments": bad_args }
        });
        client_in_tx
            .write_all(format!("{req}\n").as_bytes())
            .await
            .unwrap();
        let bad_resp: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(bad_resp["id"], json!(req_id));
        assert_eq!(bad_resp["error"]["code"], json!(-32602));
    }

    // 3. Split multi-byte UTF-8 message across writes + forwarded argument verification
    let split_msg = "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"chrome_release_tab\",\"arguments\":{\"tabId\":5,\"reason\":\"check 🚀 ok\"}}}\n".as_bytes();
    let split_idx = split_msg.iter().position(|&b| b >= 0xF0).unwrap() + 2;
    client_in_tx
        .write_all(&split_msg[..split_idx])
        .await
        .unwrap();
    client_in_tx.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    client_in_tx
        .write_all(&split_msg[split_idx..])
        .await
        .unwrap();
    let sel_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(sel_resp["id"], json!(3));
    assert!(!sel_resp["result"]["isError"].as_bool().unwrap_or(false));

    // 4. Oversized >64MB single line emits -32600 without crashing subsequent calls
    let pad = vec![b'a'; 1024 * 1024];
    for _ in 0..(MAX_MCP_STDIN_BUFFER_BYTES / (1024 * 1024) + 1) {
        client_in_tx.write_all(&pad).await.unwrap();
    }
    client_in_tx.write_all(b"\n").await.unwrap();
    let ov_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ov_resp["id"], Value::Null);
    assert_eq!(ov_resp["error"]["code"], json!(-32600));

    // 5. Unknown tool returns JSON-RPC -32602 Invalid Params, and slow call in-flight WITHOUT trailing '\n' before EOF completes before exit!
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"unknown_tool\",\"arguments\":{}}}\n")
        .await
        .unwrap();
    let unk_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(unk_resp["id"], json!(4));
    assert_eq!(unk_resp["error"]["code"], json!(-32602));

    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"chrome_evaluate\",\"arguments\":{\"tabId\":9,\"expression\":\"1+1\"}}}")
        .await
        .unwrap();
    client_in_tx.flush().await.unwrap();
    // Immediately close stdin WITHOUT trailing '\n' while id=5 sleeps 80ms!
    drop(client_in_tx);

    let eof_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(eof_resp["id"], json!(5));
    assert!(!eof_resp["result"]["isError"].as_bool().unwrap_or(false));
    let eval_text = eof_resp["result"]["content"][0]["text"].as_str().unwrap();
    let eval_val: Value = serde_json::from_str(eval_text).unwrap();
    assert_eq!(eval_val["exprLen"], json!(3));

    assert_eq!(srv_task.await.unwrap(), 0);
    let rec = recorded.lock().unwrap();
    assert_eq!(rec.len(), 2);
    assert_eq!(rec[0].0, "releaseTab");
    assert_eq!(rec[0].1["tabId"], json!(5));
    assert_eq!(rec[0].1["reason"], json!("check 🚀 ok"));
    assert_eq!(rec[1].0, "evaluateOnPage");
    assert_eq!(rec[1].1["expression"], json!("1+1"));
}

#[tokio::test]
async fn build_health_report_covers_all_host_states_and_errors() {
    let probe_err = build_health_report(
        || async { Err("socket stat failed".to_string()) },
        || async { Ok(json!([])) },
        None::<fn() -> BoxFuture<'static, Result<Value, String>>>,
    )
    .await;
    assert_eq!(probe_err["success"], json!(false));
    assert_eq!(probe_err["hostState"], json!("unknown"));
    assert_eq!(probe_err["extensionConnected"], json!(false));
    assert!(probe_err["detail"]
        .as_str()
        .unwrap()
        .contains("socket stat failed"));
    assert!(!probe_err["remediation"].as_str().unwrap().is_empty());

    for (state, expected_str, detail) in [
        (HostState::Down, "down", "No IPC socket"),
        (
            HostState::Wedged,
            "wedged",
            "Host is alive but did not answer hostPing",
        ),
        (
            HostState::StaleSocket,
            "stale-socket",
            "Socket exists but no process is listening",
        ),
    ] {
        let rep = build_health_report(
            || async {
                Ok(ProbeResult {
                    state,
                    socket_path: "/tmp/m.sock".into(),
                    pid: Some(777),
                    detail: detail.into(),
                    liveness: None,
                    profiles: None,
                })
            },
            || async { panic!("query_tabs must not run when host state is {expected_str}") },
            None::<fn() -> BoxFuture<'static, Result<Value, String>>>,
        )
        .await;
        assert_eq!(rep["success"], json!(false));
        assert_eq!(rep["hostState"], json!(expected_str));
        assert_eq!(rep["extensionConnected"], json!(false));
        assert_eq!(rep["detail"], json!(detail));
        assert!(!rep["remediation"].as_str().unwrap().is_empty());
    }

    let silent = build_health_report(
        || async {
            Ok(ProbeResult {
                state: HostState::Alive,
                socket_path: "/tmp/a.sock".into(),
                pid: Some(123),
                detail: "ok".into(),
                liveness: None,
                profiles: None,
            })
        },
        || async { Err("Extension did not respond".to_string()) },
        Some(|| async { Ok(json!({ "profiles": [{ "profileId": "p1", "role": "leader" }] })) }),
    )
    .await;
    assert_eq!(silent["success"], json!(false));
    assert_eq!(silent["extensionConnected"], json!(false));
    assert_eq!(silent["profiles"][0]["profileId"], json!("p1"));

    let ok = build_health_report(
        || async {
            Ok(ProbeResult {
                state: HostState::Alive,
                socket_path: "/tmp/a.sock".into(),
                pid: Some(123),
                detail: "ok".into(),
                liveness: None,
                profiles: None,
            })
        },
        || async { Ok(json!([{ "id": 1 }])) },
        Some(|| async { Ok(json!({ "profiles": [{ "profileId": "p1", "role": "leader" }] })) }),
    )
    .await;
    assert_eq!(ok["success"], json!(true));
    assert_eq!(ok["extensionConnected"], json!(true));
}

#[tokio::test]
async fn handle_mcp_tool_call_dispatches_all_remaining_tools_and_parameters() {
    let recorded = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let rec_clone = Arc::clone(&recorded);
    let runner: CommandRunner = Arc::new(move |action, params| {
        let rec = Arc::clone(&rec_clone);
        let action_s = action.to_string();
        Box::pin(async move {
            rec.lock()
                .unwrap()
                .push((action_s.clone(), Value::Object(params)));
            Ok(json!({ "ok": action_s }))
        })
    });

    let cases = vec![
        (
            "chrome_query_tabs",
            json!({ "queryInfo": { "active": true }, "profileId": "prof_a" }),
            "queryTabs",
        ),
        (
            "chrome_create_tab",
            json!({ "url": "https://example.com", "active": false, "windowId": 11, "profileId": "prof_a" }),
            "createTab",
        ),
        (
            "chrome_select_tab",
            json!({ "tabId": 7, "activate": true, "profileId": "prof_a" }),
            "selectTab",
        ),
        (
            "chrome_click",
            json!({ "tabId": 7, "selector": "#btn", "elementId": 4 }),
            "clickSelector",
        ),
        (
            "chrome_fill",
            json!({ "tabId": 7, "selector": "#in", "text": "hello" }),
            "fillSelector",
        ),
        (
            "chrome_select_option",
            json!({ "tabId": 7, "selector": "#sel", "value": "v1" }),
            "selectOption",
        ),
        (
            "chrome_snapshot_elements",
            json!({ "tabId": 7, "showOverlay": false }),
            "snapshotElements",
        ),
        (
            "chrome_get_page_errors",
            json!({ "tabId": 7 }),
            "getPageErrors",
        ),
        (
            "chrome_screenshot",
            json!({ "tabId": 7, "format": "jpeg", "quality": 85 }),
            "captureScreenshot",
        ),
        (
            "chrome_capture_video",
            json!({ "tabId": 7, "fps": 5, "duration": 2, "format": "jpeg", "quality": 70 }),
            "captureVideo",
        ),
        (
            "chrome_evaluate",
            json!({ "tabId": 7, "expression": "1+2", "returnByValue": false, "awaitPromise": false }),
            "evaluateOnPage",
        ),
        (
            "chrome_batch",
            json!({ "mode": "sequential", "stopOnError": true, "actions": [{ "action": "queryTabs" }] }),
            "batch",
        ),
        (
            "chrome_type_text",
            json!({ "tabId": 7, "text": "abc", "animateTyping": true }),
            "batch",
        ),
        (
            "chrome_mouse",
            json!({ "tabId": 7, "action": "press", "x": 10, "y": 20, "button": "left" }),
            "batch",
        ),
        (
            "chrome_extract_content",
            json!({ "tabId": 7, "mode": "links", "profileId": "prof_a" }),
            "evaluateOnPage",
        ),
        (
            "chrome_extract_regions",
            json!({ "tabId": 7, "includeHidden": true, "profileId": "prof_a" }),
            "evaluateOnPage",
        ),
        (
            "chrome_console_logs",
            json!({ "tabId": 7, "timeoutMs": 500 }),
            "getConsoleLogs",
        ),
        (
            "chrome_cleanup_ai_tabs",
            json!({ "closeTabs": true, "windowId": 11 }),
            "cleanupManagedTabs",
        ),
    ];

    for (tool, arg_val, expected_action) in &cases {
        let args = arg_val.as_object().unwrap();
        let res = handle_mcp_tool_call(tool, args, &runner, None)
            .await
            .unwrap_or_else(|e| panic!("{tool} failed: {e}"));
        let text = res["content"][0]["text"].as_str().unwrap();
        let decoded: Value = serde_json::from_str(text).unwrap();
        assert_eq!(decoded["ok"], json!(expected_action));
    }

    let rec = recorded.lock().unwrap();
    assert_eq!(rec.len(), cases.len());
    // Spot-check key transformed shapes.
    assert_eq!(rec[0].1["profileId"], json!("prof_a"));
    assert_eq!(rec[1].1["windowId"], json!(11));
    assert_eq!(rec[8].1["screenshotOptions"]["format"], json!("jpeg"));
    assert_eq!(rec[8].1["screenshotOptions"]["quality"], json!(85));
    assert_eq!(rec[10].1["returnByValue"], json!(false));
    assert_eq!(rec[10].1["awaitPromise"], json!(false));
    assert_eq!(rec[14].1["profileId"], json!("prof_a"));
    assert_eq!(rec[15].1["profileId"], json!("prof_a"));
    assert_eq!(rec[16].1["timeoutMs"], json!(500));
    assert_eq!(rec[17].1["closeTabs"], json!(true));
    assert_eq!(rec[17].1["windowId"], json!(11));
}

#[tokio::test]
#[cfg(unix)]
async fn send_command_never_replays_protocol_or_timeout_but_allows_unavailable_relay_unless_native_only(
) {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let missing_sock = tmp.path().join("absent.sock");

    // Request-counting local HTTP server simulating a reachable relay via discovery file (no HTTP_PORT env!).
    let relay_hits = Arc::new(AtomicUsize::new(0));
    let relay_hits_srv = Arc::clone(&relay_hits);
    let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_port = relay_listener.local_addr().unwrap().port();
    let relay_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = relay_listener.accept().await {
            let hits = Arc::clone(&relay_hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"success":false,"error":"No Chrome extension connected"}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::clear_and_set(&[
        ("HOME", tmp.path().to_str().unwrap()),
        ("CHROME_CONTROLLER_SOCKET", missing_sock.to_str().unwrap()),
        ("CHROME_CONTROLLER_ALLOW_RELAY", "1"),
        ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
        ("CHROME_CONTROLLER_PQC_DIR", empty_pqc.to_str().unwrap()),
        ("CHROME_CONTROLLER_INSTANCE", "mcp-test-isolated"),
    ]);

    write_discovery(
        "mcp-test-isolated",
        DiscoveryInfo {
            http_port: relay_port,
            ws_port: 1,
            api_key: "a".repeat(64),
            pid: std::process::id(),
            started_at: current_iso8601_utc(),
        },
    )
    .unwrap();

    // 1. Native-only actions (`extractSecretGuarded`, `injectSecretGuarded`, `hostPing`) fail closed on missing socket with ALLOW_RELAY=1 active: 0 relay hits!
    for (act, payload) in [
        (
            "extractSecretGuarded",
            json!({ "tabId": 1, "selector": "#pw" }),
        ),
        (
            "injectSecretGuarded",
            json!({ "tabId": 1, "selector": "#pw", "value": "sec" }),
        ),
        ("hostPing", json!({})),
    ] {
        let err = send_command(act, payload.as_object().unwrap().clone(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Unavailable),
            "unexpected error for {act}: {err:?}"
        );
        assert!(
            err.to_string().contains("never sent over the relay"),
            "missing native-only message for {act}: {err}"
        );
    }
    assert_eq!(relay_hits.load(Ordering::SeqCst), 0);

    // 2. Timeout error on a hung socket must NOT replay over relay (even with ALLOW_RELAY=1 and valid discovery!) -> 0 relay hits!
    let hang_sock = tmp.path().join("hang.sock");
    let hang_listener = tokio::net::UnixListener::bind(&hang_sock).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hang_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _hang_task = tokio::spawn(async move {
        if let Ok((s, _)) = hang_listener.accept().await {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(s);
        }
    });
    std::env::set_var("CHROME_CONTROLLER_SOCKET", hang_sock.to_str().unwrap());
    let timeout_err = send_command("queryTabs", Map::new(), Some(80))
        .await
        .unwrap_err();
    assert!(
        matches!(timeout_err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Timeout),
        "expected timeout error, got {timeout_err:?}"
    );
    assert_eq!(relay_hits.load(Ordering::SeqCst), 0);

    // 3. Protocol error (garbage JSON from socket) must NOT replay over relay (even with ALLOW_RELAY=1!) -> 0 relay hits!
    let proto_sock = tmp.path().join("proto.sock");
    let proto_listener = tokio::net::UnixListener::bind(&proto_sock).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&proto_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _proto_task = tokio::spawn(async move {
        if let Ok((mut s, _)) = proto_listener.accept().await {
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"not-valid-json\n").await;
        }
    });
    std::env::set_var("CHROME_CONTROLLER_SOCKET", proto_sock.to_str().unwrap());
    let proto_err = send_command("queryTabs", Map::new(), Some(1000))
        .await
        .unwrap_err();
    assert!(
        matches!(proto_err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol),
        "expected protocol error, got {proto_err:?}"
    );
    assert_eq!(relay_hits.load(Ordering::SeqCst), 0);

    // 4. Ordinary action on missing socket with CHROME_CONTROLLER_ALLOW_RELAY unset must fail closed -> 0 relay hits!
    std::env::set_var("CHROME_CONTROLLER_SOCKET", missing_sock.to_str().unwrap());
    std::env::remove_var("CHROME_CONTROLLER_ALLOW_RELAY");
    let no_relay_err = send_command("queryTabs", Map::new(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(no_relay_err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Unavailable),
        "expected unavailable error without ALLOW_RELAY, got {no_relay_err:?}"
    );
    assert_eq!(relay_hits.load(Ordering::SeqCst), 0);

    // 5. Ordinary action on missing socket WITH CHROME_CONTROLLER_ALLOW_RELAY=1 DOES reach relay via discovery!
    std::env::set_var("CHROME_CONTROLLER_ALLOW_RELAY", "1");
    let relay_err = send_command("queryTabs", Map::new(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(relay_err, ControllerError::Relay(ref m) if m.contains("No Chrome extension")),
        "expected relay 503 response, got {relay_err:?}"
    );
    assert_eq!(relay_hits.load(Ordering::SeqCst), 1);

    relay_task.abort();
}

#[tokio::test]
async fn mcp_tool_call_distinguishes_invalid_params_from_execution_errors() {
    use chrome_controller::constants::MAX_BATCH_ACTIONS;

    let fail_runner: CommandRunner =
        Arc::new(|_action, _params| Box::pin(async move { Err("Chrome crashed".to_string()) }));

    let invalid_cases = vec![
        ("no_such_tool", json!({})),
        ("chrome_fill", json!({ "tabId": 1 })),
        ("chrome_fill", json!({ "tabId": 1, "text": 123 })),
        ("chrome_create_tab", json!({})),
        ("chrome_create_tab", json!({ "url": 42 })),
        ("chrome_select_option", json!({ "tabId": 1 })),
        ("chrome_select_option", json!({ "tabId": 1, "value": true })),
        (
            "chrome_mouse",
            json!({ "tabId": 1, "action": "mousePressed", "x": 1, "y": 2 }),
        ),
        (
            "chrome_mouse",
            json!({ "tabId": 1, "action": "click", "x": "10", "y": 2 }),
        ),
        ("chrome_mouse", json!({ "tabId": 1, "action": "click" })),
        ("chrome_evaluate", json!({ "tabId": 1 })),
        ("chrome_evaluate", json!({ "tabId": 1, "expression": 9 })),
        ("chrome_batch", json!({ "actions": [] })),
        (
            "chrome_batch",
            json!({
                "actions": (0..=MAX_BATCH_ACTIONS)
                    .map(|_| json!({ "action": "queryTabs" }))
                    .collect::<Vec<_>>()
            }),
        ),
    ];

    for (tool, args_val) in invalid_cases {
        let err = handle_mcp_tool_call(tool, args_val.as_object().unwrap(), &fail_runner, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, McpToolError::InvalidParams(_)),
            "expected InvalidParams for {tool}({args_val}), got {err:?}"
        );
    }

    let exec_err = handle_mcp_tool_call(
        "chrome_query_tabs",
        json!({}).as_object().unwrap(),
        &fail_runner,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(exec_err, McpToolError::Execution(ref m) if m.contains("Chrome crashed")),
        "expected Execution error, got {exec_err:?}"
    );
}

#[tokio::test]
async fn mcp_stdio_rejects_bad_ids_and_params_supports_cancel_and_aborts_on_broken_stdout() {
    let (server_in, mut client_in_tx) = tokio::io::duplex(64 * 1024);
    let (client_out_rx, server_out) = tokio::io::duplex(64 * 1024);

    let aborted = Arc::new(AtomicUsize::new(0));
    let aborted_clone = Arc::clone(&aborted);
    let runner: CommandRunner = Arc::new(move |action, _params| {
        let act = action.to_string();
        let ab = Arc::clone(&aborted_clone);
        Box::pin(async move {
            if act == "captureVideo" {
                struct DropGuard(Arc<AtomicUsize>);
                impl Drop for DropGuard {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _guard = DropGuard(ab);
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Ok(json!({ "ok": true }))
        })
    });

    let srv_task = tokio::spawn(async move {
        run_mcp_server_with_stdio(server_in, server_out, runner, None).await
    });
    let mut lines = BufReader::new(client_out_rx).lines();

    // Invalid IDs (null, bool, float, array, object) -> -32600 Invalid Request
    for bad_id in ["null", "true", "1.5", "[]", "{}"] {
        let msg = format!("{{\"jsonrpc\":\"2.0\",\"id\":{bad_id},\"method\":\"ping\"}}\n");
        client_in_tx.write_all(msg.as_bytes()).await.unwrap();
        let resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["id"], Value::Null, "bad id {bad_id}: {resp}");
        assert_eq!(
            resp["error"]["code"],
            json!(-32600),
            "bad id {bad_id}: {resp}"
        );
    }

    // Non-object/non-null params -> -32602 Invalid params
    for (id, bad_params) in [(301, "[]"), (302, "\"str\""), (303, "42")] {
        let msg = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/list\",\"params\":{bad_params}}}\n"
        );
        client_in_tx.write_all(msg.as_bytes()).await.unwrap();
        let resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["id"], json!(id));
        assert_eq!(resp["error"]["code"], json!(-32602));
    }

    // Execution error returns result.isError == true (not JSON-RPC error)
    // Start a slow request (id=401), cancel it, and verify ping (id=402) arrives with NO response for 401.
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":401,\"method\":\"tools/call\",\"params\":{\"name\":\"chrome_capture_video\",\"arguments\":{\"tabId\":1}}}\n")
        .await
        .unwrap();
    client_in_tx.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":401,\"reason\":\"user\"}}\n")
        .await
        .unwrap();
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":402,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    client_in_tx.flush().await.unwrap();
    let ping: Value = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .parse::<Value>()
        .unwrap();
    assert_eq!(
        ping["id"],
        json!(402),
        "cancelled request 401 must not emit a response"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        aborted.load(Ordering::SeqCst),
        1,
        "cancelled task must be aborted"
    );

    // Broken stdout aborts in-flight 30s request immediately instead of hanging.
    client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":501,\"method\":\"tools/call\",\"params\":{\"name\":\"chrome_capture_video\",\"arguments\":{\"tabId\":2}}}\n")
        .await
        .unwrap();
    client_in_tx.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    let drop_start = std::time::Instant::now();
    drop(lines);
    // Write a ping so the writer tries to flush into the closed stdout pipe and terminates.
    let _ = client_in_tx
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":502,\"method\":\"ping\"}\n")
        .await;
    let _ = client_in_tx.flush().await;
    let code = tokio::time::timeout(Duration::from_secs(2), srv_task)
        .await
        .expect("MCP server must abort in-flight tasks promptly on broken stdout")
        .unwrap();
    assert_eq!(code, 0);
    assert!(drop_start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn build_health_report_handles_error_lock_quarantine_and_skips_redundant_host_status() {
    let err_rep = build_health_report(
        || async {
            Ok(ProbeResult {
                state: HostState::Error,
                socket_path: "/tmp/e.sock".into(),
                pid: None,
                detail: "bad PQC permissions".into(),
                liveness: None,
                profiles: None,
            })
        },
        || async { panic!("query_tabs must not run when host state is error") },
        None::<fn() -> BoxFuture<'static, Result<Value, String>>>,
    )
    .await;
    assert_eq!(err_rep["hostState"], json!("error"));
    assert_eq!(err_rep["success"], json!(false));
    let err_rem = err_rep["remediation"].as_str().unwrap();
    assert!(!err_rem.is_empty());
    assert!(!err_rem.contains("watchdog --recover"));
    assert!(!err_rem.contains("SIGKILL"));

    for (locked, quarantined, chrome_conn) in [(true, false, true), (false, true, false)] {
        let mut liveness = Map::new();
        liveness.insert("chromeConnected".into(), Value::Bool(chrome_conn));
        liveness.insert("sensitiveExtractionInProgress".into(), Value::Bool(locked));
        liveness.insert("browserOutputQuarantined".into(), Value::Bool(quarantined));
        liveness.insert(
            "profiles".into(),
            json!([{ "profileId": "p_live", "role": "leader" }]),
        );

        let rep = build_health_report(
            || async move {
                Ok(ProbeResult {
                    state: HostState::Alive,
                    socket_path: "/tmp/a.sock".into(),
                    pid: Some(10),
                    detail: "ok".into(),
                    liveness: Some(liveness),
                    profiles: None,
                })
            },
            || async { panic!("query_tabs must not run while locked or quarantined") },
            Some(|| async { panic!("fetch_host_status must not run when liveness has profiles") }),
        )
        .await;
        assert_eq!(rep["success"], json!(false));
        assert_eq!(rep["hostState"], json!("alive"));
        assert_eq!(rep["chromeConnected"], json!(chrome_conn));
        assert_eq!(rep["extensionConnected"], json!(chrome_conn));
        assert_eq!(rep["sensitiveExtractionInProgress"], json!(locked));
        assert_eq!(rep["browserOutputQuarantined"], json!(quarantined));
        assert_eq!(rep["profiles"][0]["profileId"], json!("p_live"));
        assert!(!rep["remediation"]
            .as_str()
            .unwrap()
            .contains("service worker is not responding"));
    }

    // Normal alive path also skips fetch_host_status when liveness already carries profiles.
    let mut live_with_profiles = Map::new();
    live_with_profiles.insert("profiles".into(), json!([{ "profileId": "p2" }]));
    let ok_rep = build_health_report(
        || async move {
            Ok(ProbeResult {
                state: HostState::Alive,
                socket_path: "/tmp/a.sock".into(),
                pid: Some(10),
                detail: "ok".into(),
                liveness: Some(live_with_profiles),
                profiles: None,
            })
        },
        || async { Ok(json!([{ "id": 1 }])) },
        Some(|| async { panic!("redundant hostStatus IPC call must be skipped") }),
    )
    .await;
    assert_eq!(ok_rep["success"], json!(true));
    assert_eq!(ok_rep["profiles"][0]["profileId"], json!("p2"));

    // Peer-only lock or quarantine (leader local flags false, any* flags true) must also fail closed without query_tabs.
    for (any_locked, any_quarantined) in [(true, false), (false, true)] {
        let mut liveness = Map::new();
        liveness.insert("chromeConnected".into(), Value::Bool(true));
        liveness.insert("sensitiveExtractionInProgress".into(), Value::Bool(false));
        liveness.insert("browserOutputQuarantined".into(), Value::Bool(false));
        liveness.insert(
            "anySensitiveExtractionInProgress".into(),
            Value::Bool(any_locked),
        );
        liveness.insert(
            "anyBrowserOutputQuarantined".into(),
            Value::Bool(any_quarantined),
        );
        liveness.insert(
            "profiles".into(),
            json!([
                { "profileId": "leader", "role": "leader" },
                { "profileId": "peer", "role": "peer", "sensitiveExtractionInProgress": any_locked, "browserOutputQuarantined": any_quarantined }
            ]),
        );

        let rep = build_health_report(
            || async move {
                Ok(ProbeResult {
                    state: HostState::Alive,
                    socket_path: "/tmp/a.sock".into(),
                    pid: Some(10),
                    detail: "ok".into(),
                    liveness: Some(liveness),
                    profiles: None,
                })
            },
            || async { panic!("query_tabs must not run when a peer is locked or quarantined") },
            None::<fn() -> BoxFuture<'static, Result<Value, String>>>,
        )
        .await;
        assert_eq!(rep["success"], json!(false));
        assert_eq!(rep["sensitiveExtractionInProgress"], json!(any_locked));
        assert_eq!(rep["browserOutputQuarantined"], json!(any_quarantined));
    }
}

#[tokio::test]
#[cfg(unix)]
async fn chrome_controller_health_supports_relay_mode_when_explicit_or_down_only() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let missing_sock = tmp.path().join("missing.sock");
    let empty_pqc = tmp.path().join("no-pqc");

    let relay_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&relay_hits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let h = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                h.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"success":true,"extensionConnected":true,"pendingRequests":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let runner: CommandRunner = Arc::new(|_a, _p| {
        Box::pin(async move { panic!("runner must not be used in relay health") })
    });
    let api_key = "k".repeat(48);

    // 1. CHROME_CONTROLLER_URL bypasses native IPC and queries relay /health
    {
        let url = format!("http://127.0.0.1:{relay_port}");
        let _env = EnvReset::clear_and_set(&[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CHROME_CONTROLLER_SOCKET", missing_sock.to_str().unwrap()),
            ("CHROME_CONTROLLER_URL", &url),
            ("CHROME_CONTROLLER_API_KEY", &api_key),
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
            ("CHROME_CONTROLLER_PQC_DIR", empty_pqc.to_str().unwrap()),
        ]);
        let res = handle_mcp_tool_call(
            "chrome_controller_health",
            &Map::new(),
            &runner,
            Some(missing_sock.clone()),
        )
        .await
        .unwrap();
        let val: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(val["extensionConnected"], json!(true));
        assert_eq!(relay_hits.load(Ordering::SeqCst), 1);
    }

    // 2. HTTP_PORT also hits relay /health
    {
        let port_str = relay_port.to_string();
        let _env = EnvReset::clear_and_set(&[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CHROME_CONTROLLER_SOCKET", missing_sock.to_str().unwrap()),
            ("HTTP_PORT", &port_str),
            ("API_KEY", &api_key),
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
            ("CHROME_CONTROLLER_PQC_DIR", empty_pqc.to_str().unwrap()),
        ]);
        let res = handle_mcp_tool_call(
            "chrome_controller_health",
            &Map::new(),
            &runner,
            Some(missing_sock.clone()),
        )
        .await
        .unwrap();
        let val: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(val["extensionConnected"], json!(true));
        assert_eq!(relay_hits.load(Ordering::SeqCst), 2);
    }

    // 3. ALLOW_RELAY=1 falls back to relay /health when socket is down
    {
        let _env = EnvReset::clear_and_set(&[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CHROME_CONTROLLER_SOCKET", missing_sock.to_str().unwrap()),
            ("CHROME_CONTROLLER_ALLOW_RELAY", "1"),
            ("CHROME_CONTROLLER_INSTANCE", "mcp-health-test"),
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
            ("CHROME_CONTROLLER_PQC_DIR", empty_pqc.to_str().unwrap()),
        ]);
        write_discovery(
            "mcp-health-test",
            DiscoveryInfo {
                http_port: relay_port,
                ws_port: 1,
                api_key: api_key.clone(),
                pid: std::process::id(),
                started_at: current_iso8601_utc(),
            },
        )
        .unwrap();
        let res = handle_mcp_tool_call(
            "chrome_controller_health",
            &Map::new(),
            &runner,
            Some(missing_sock.clone()),
        )
        .await
        .unwrap();
        let val: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(val["extensionConnected"], json!(true));
        assert_eq!(relay_hits.load(Ordering::SeqCst), 3);
    }

    srv.abort();
}

#[test]
fn tool_helpers_fix_loops_mouse_validation_and_native_only_recursion() {
    use chrome_controller::tool_helpers::{
        build_extract_content_expression, build_extract_regions_expression, build_mouse_batch,
        is_native_only_request,
    };

    let content_js = build_extract_content_expression(&Map::new());
    assert!(content_js.contains("if (rows.length >= 20) break;"));
    assert!(!content_js.contains("if (rows.length >= 20) return;"));

    let regions_js =
        build_extract_regions_expression(json!({ "maxResults": 0 }).as_object().unwrap());
    assert!(regions_js.contains("<= 0) return regions;"));
    assert!(regions_js.contains("if (regions.length >= 0) break;"));

    assert!(build_mouse_batch(
        json!({ "tabId": 1, "action": "bogus", "x": 1, "y": 2 })
            .as_object()
            .unwrap()
    )
    .is_err());
    assert!(build_mouse_batch(
        json!({ "tabId": 1, "type": "mousePressed", "x": 1, "y": 2 })
            .as_object()
            .unwrap()
    )
    .is_err());
    assert!(build_mouse_batch(
        json!({ "tabId": 1, "action": "click", "x": 1, "y": 2, "clickCount": 0 })
            .as_object()
            .unwrap()
    )
    .is_err());
    assert!(build_mouse_batch(
        json!({ "tabId": 1, "action": "click", "x": 1, "y": 2, "button": "back" })
            .as_object()
            .unwrap()
    )
    .is_err());
    let ok_mouse = build_mouse_batch(
        json!({ "tabId": 1, "action": "press", "x": 10, "y": 20, "clickCount": 2 })
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ok_mouse["actions"][1]["commandParams"]["clickCount"],
        json!(2)
    );

    // is_native_only_request: params.action, guardValue, both actions & commands, depth cap
    assert!(is_native_only_request(
        "",
        json!({ "action": "extractSecretGuarded" })
            .as_object()
            .unwrap()
    ));
    assert!(is_native_only_request(
        "queryTabs",
        json!({ "guardValue": "secret" }).as_object().unwrap()
    ));
    assert!(is_native_only_request(
        "batch",
        json!({
            "actions": [{ "action": "queryTabs" }],
            "commands": [{ "action": "injectSecretGuarded" }]
        })
        .as_object()
        .unwrap()
    ));
    assert!(is_native_only_request(
        "batch",
        json!({
            "commands": [{ "commands": [{ "guardValue": "deep" }] }]
        })
        .as_object()
        .unwrap()
    ));
    // Exceeding recursion depth cap fails closed.
    let mut nested = json!({ "action": "queryTabs" });
    for _ in 0..20 {
        nested = json!({ "actions": [nested] });
    }
    assert!(is_native_only_request("batch", nested.as_object().unwrap()));
}

#[tokio::test]
async fn mcp_server_exits_promptly_on_shutdown_when_stdout_pipe_is_stalled() {
    let (mut client_in_tx, server_in_rx) = tokio::io::duplex(64 * 1024);
    // Tiny stdout buffer with no reader: quickly stalls `output.write_all` and fills `out_tx`.
    let (server_out_tx, _never_read_stdout) = tokio::io::duplex(64);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let runner: CommandRunner = Arc::new(|_, _| Box::pin(async { Ok(json!({})) }));
    let srv_task = tokio::spawn(async move {
        run_mcp_server_with_stdio_and_shutdown(
            server_in_rx,
            server_out_tx,
            runner,
            None,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    // Send more than MCP_STDOUT_CHANNEL_CAPACITY + pipe capacity pings so writer & send_out block.
    let mut batch = Vec::new();
    for i in 1..=96 {
        batch.extend_from_slice(
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{i},\"method\":\"ping\"}}\n").as_bytes(),
        );
    }
    client_in_tx.write_all(&batch).await.unwrap();
    client_in_tx.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = std::time::Instant::now();
    let _ = shutdown_tx.send(());
    let code = tokio::time::timeout(Duration::from_secs(2), srv_task)
        .await
        .expect("MCP server must exit promptly on shutdown even when stdout is stalled")
        .unwrap();
    assert_eq!(code, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
}

/// The advice agents pass on to the user. Opening a web page wakes a sleeping extension, a live
/// extension replaces a killed host within about a minute, and a slow Chrome answers again by
/// itself, so no state may send the user to the extension toggle first.
/// See docs/leanings/2027-01-02-extension-stays-asleep-after-chrome-restart.md.
#[test]
fn health_advice_offers_the_cheap_remedy_before_the_extension_toggle() {
    let open_page = ["open any web page", "open a web page"];
    let wait = ["wait a minute", "wait up to 90 seconds"];
    for (key, remedies) in [
        ("wedged", &wait[..]),
        ("down", &open_page[..]),
        ("down", &wait[..]),
        ("stale-socket", &open_page[..]),
        ("stale-socket", &wait[..]),
        ("extensionSilent", &wait[..]),
    ] {
        let advice = host_state_remediation(key).to_lowercase();
        let remedy = remedies.iter().filter_map(|r| advice.find(r)).min();
        assert!(remedy.is_some(), "{key}: none of {remedies:?} in: {advice}");
        let toggle = ["toggle", "re-enable", "chrome://extensions"]
            .iter()
            .filter_map(|t| advice.find(t))
            .min();
        assert!(
            toggle.is_none_or(|t| remedy.unwrap() < t),
            "{key}: the extensions page comes before the cheap remedy: {advice}"
        );
    }
}
