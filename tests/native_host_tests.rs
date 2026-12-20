//! Integration tests for `NativeMessagingHost`: Chrome stdio framing, CNSA 2.0 IPC,
//! guarded secret extraction/injection & quarantine, multi-profile routing, and failover.

use chrome_controller::constants::{
    MAX_BATCH_ACTIONS, MAX_HOST_TO_EXTENSION_BYTES, MAX_IPC_LINE_BYTES,
};
use chrome_controller::guarded::MAX_SENSITIVE_VALUE_BYTES;
use chrome_controller::ipc_client::send_ipc_request_with_config;
use chrome_controller::native_host::{start_native_host_with_stdio, NativeHostHandle};
use chrome_controller::paths::pid_file_path_for_socket;
use chrome_controller::pqc::{
    cnsa2_strict_floor, ensure_provisioned_pqc_store, load_pqc_client_config,
    reset_accepted_manifest_seq_cache_for_tests, HybridSigningKeypair, PqcIpcClientSession,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvReset(Vec<(&'static str, Option<String>)>);

impl EnvReset {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        const PQC_SCRUB: &[&str] = &[
            "CHROME_CONTROLLER_ROOT_VK",
            "CHROME_CONTROLLER_PEER_AUTH_VK",
            "CHROME_CONTROLLER_MIN_POLICY_SEQ",
            "CHROME_CONTROLLER_POLICY_FLOOR_FILE",
            "CHROME_CONTROLLER_POLICY_MANIFEST",
            "CHROME_CONTROLLER_CLIENT_KEY_FILE",
            "CHROME_CONTROLLER_SERVER_KEY_FILE",
            "CHROME_CONTROLLER_PINNED_CLIENT_VKS",
            "CHROME_CONTROLLER_PQC_DIR",
            "CHROME_CONTROLLER_IPC_POLICY",
            "CHROME_CONTROLLER_INSTANCE",
            "XDG_RUNTIME_DIR",
        ];
        let mut prev = Vec::new();
        for &k in PQC_SCRUB {
            prev.push((k, std::env::var(k).ok()));
            std::env::remove_var(k);
        }
        for (k, v) in pairs {
            prev.push((*k, std::env::var(k).ok()));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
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

async fn write_native_frame(w: &mut DuplexStream, msg: &Value) {
    let body = serde_json::to_vec(msg).unwrap();
    let len = (body.len() as u32).to_le_bytes();
    w.write_all(&len).await.unwrap();
    w.write_all(&body).await.unwrap();
    w.flush().await.unwrap();
}

async fn read_native_frame(r: &mut DuplexStream) -> Option<Value> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(_) => return None,
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.ok()?;
    serde_json::from_slice(&body).ok()
}

fn spawn_mock_chrome_responder<F>(
    mut chrome_out_rx: DuplexStream,
    mut chrome_in_tx: DuplexStream,
    handler: F,
) -> tokio::task::JoinHandle<Vec<Value>>
where
    F: Fn(&Value) -> Option<Value> + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut recorded = Vec::new();
        while let Some(msg) = read_native_frame(&mut chrome_out_rx).await {
            recorded.push(msg.clone());
            if let Some(reply) = handler(&msg) {
                write_native_frame(&mut chrome_in_tx, &reply).await;
            }
        }
        recorded
    })
}

fn spawn_delayed_mock_chrome_responder<F>(
    mut chrome_out_rx: DuplexStream,
    chrome_in_tx: DuplexStream,
    handler: F,
) -> (tokio::task::JoinHandle<Vec<Value>>, Arc<Mutex<Vec<String>>>)
where
    F: Fn(&Value) -> Option<(u64, Value)> + Send + Sync + 'static,
{
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_c = Arc::clone(&log);
    let tx = Arc::new(tokio::sync::Mutex::new(chrome_in_tx));
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        let mut recorded = Vec::new();
        while let Some(msg) = read_native_frame(&mut chrome_out_rx).await {
            if let Some(act) = msg.get("action").and_then(Value::as_str) {
                log_c.lock().unwrap().push(act.to_string());
            }
            recorded.push(msg.clone());
            if let Some((delay_ms, reply)) = handler(&msg) {
                let tx_c = Arc::clone(&tx);
                tokio::spawn(async move {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    let mut guard = tx_c.lock().await;
                    let bytes = serde_json::to_vec(&reply).unwrap();
                    let len = (bytes.len() as u32).to_le_bytes();
                    let _ = guard.write_all(&len).await;
                    let _ = guard.write_all(&bytes).await;
                    let _ = guard.flush().await;
                });
            }
        }
        recorded
    });
    (task, log)
}

async fn spawn_compat_host_locked(
    socket_path: &Path,
    argv: &[String],
) -> (NativeHostHandle, DuplexStream, DuplexStream) {
    let (host_in, chrome_in_tx) = tokio::io::duplex(256 * 1024);
    let (chrome_out_rx, host_out) = tokio::io::duplex(256 * 1024);
    let empty_pqc = socket_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let handle = start_native_host_with_stdio(
        Some(socket_path.to_path_buf()),
        Some(empty_pqc),
        argv,
        host_in,
        host_out,
    );
    handle.ready().await.unwrap();
    (handle, chrome_in_tx, chrome_out_rx)
}

async fn wait_for_peer_connected(leader: &NativeHostHandle, peer_profile: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let topo = leader.host_topology_snapshot();
        if topo["profiles"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|p| p["profileId"] == peer_profile))
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for peer {peer_profile} to join topology: {topo}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn pqc_strict_host_end_to_end_and_guarded_extraction_and_quarantine() {
    let tmp = TempDir::new().unwrap();
    let pqc_dir = tmp.path().join("pqc");
    let sock = tmp.path().join("strict.sock");
    let store = ensure_provisioned_pqc_store(Some(&pqc_dir)).unwrap();

    let (host_in, mut chrome_in_tx) = tokio::io::duplex(256 * 1024);
    let (mut chrome_out_rx, host_out) = tokio::io::duplex(256 * 1024);

    let (handle, client_cfg) = {
        let _g = ENV_LOCK.lock().await;
        reset_accepted_manifest_seq_cache_for_tests();
        let _env = EnvReset::set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", Some("cnsa2-strict")),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_dir.to_str().unwrap())),
        ]);
        let handle = start_native_host_with_stdio(
            Some(sock.clone()),
            Some(pqc_dir.clone()),
            &["chrome-extension://abcdefghijklmnopabcdefghijklmnop/".into()],
            host_in,
            host_out,
        );
        handle.ready().await.unwrap();
        let cfg = load_pqc_client_config(Some(&pqc_dir)).unwrap();
        (handle, cfg)
    };

    // Send hello with profileId and poll until host applies it
    write_native_frame(
        &mut chrome_in_tx,
        &json!({ "action": "hello", "profileId": "profile-main" }),
    )
    .await;
    let hello_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if handle.host_topology_snapshot()["profileId"].as_str() == Some("profile-main") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < hello_deadline,
            "host failed to apply hello profileId within 3s"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let topo = handle.host_topology_snapshot();
    assert_eq!(topo["profileId"].as_str(), Some("profile-main"));
    assert_eq!(
        topo["extensionId"].as_str(),
        Some("abcdefghijklmnopabcdefghijklmnop")
    );

    // Chrome responder handles:
    // tab 10: preflight OK -> evaluateOnPage returns secret + residual 0 (success, redacted in error)
    // tab 20: preflight rejects -> admitted=false (lock released, NOT quarantined)
    // tab 30: preflight OK -> evaluateOnPage residual=1 -> removeTab succeeds -> not quarantined
    // tab 40: preflight OK -> evaluateOnPage residual=1 -> removeTab FAILS -> browserOutputQuarantined!
    let chrome_log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log_clone = Arc::clone(&chrome_log);
    let responder = tokio::spawn(async move {
        while let Some(msg) = read_native_frame(&mut chrome_out_rx).await {
            log_clone.lock().unwrap().push(msg.clone());
            let id = msg["id"].clone();
            let action = msg["action"].as_str().unwrap_or("");
            let tab_id = msg
                .get("tabId")
                .or_else(|| msg.get("targetTabId"))
                .and_then(Value::as_u64);

            let reply = match (action, tab_id) {
                ("preflightSecretTarget", Some(20)) => {
                    json!({ "id": id, "error": "Wrong profile or unsupported tab" })
                }
                ("preflightSecretTarget", Some(tid)) => {
                    json!({ "id": id, "result": { "tabId": tid, "admitted": true } })
                }
                ("evaluateOnPage", Some(10)) => {
                    let nonce = msg["expression"]
                        .as_str()
                        .map(extract_guard_nonce)
                        .unwrap_or_default();
                    json!({
                        "id": id,
                        "result": {
                            "result": {
                                "value": {
                                    "secret": "UltraSecretToken#99",
                                    "guard": { "guarded": true, "masked": 1, "residual": 0, "guardNonce": nonce }
                                }
                            }
                        }
                    })
                }
                ("evaluateOnPage", Some(30)) | ("evaluateOnPage", Some(40)) => {
                    json!({
                        "id": id,
                        "result": {
                            "result": {
                                "value": {
                                    "secret": "LeakedIfNotRedacted#77",
                                    "guard": { "guarded": false, "masked": 0, "residual": 1 }
                                }
                            }
                        }
                    })
                }
                ("removeTab", Some(30)) => json!({ "id": id, "result": { "removed": true } }),
                ("removeTab", Some(40)) => json!({ "id": id, "error": "Tab locked by browser" }),
                ("queryTabs", _) => {
                    json!({ "id": id, "result": [{ "id": 10, "windowId": 1, "active": true }] })
                }
                _ => json!({ "id": id, "result": {} }),
            };
            write_native_frame(&mut chrome_in_tx, &reply).await;
        }
    });

    store
        .manifest
        .verify(&cnsa2_strict_floor(1), &store.root_vk, 1)
        .expect("provisioned manifest must verify");
    assert!(store.server_auth_vk.constant_time_eq(
        store
            .manifest
            .body
            .pinned_peer_auth_pk
            .as_ref()
            .expect("pinned peer pk")
    ));

    // 1. Happy-path PQC encrypted hostPing and >2.6 MiB PQC payload (>10 MiB wire frame)
    let ping = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "hostPing" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ping["success"], json!(true));
    assert_eq!(ping["result"]["pong"], json!(true));

    let large_payload = "B".repeat(3 * 1024 * 1024);
    let large_ok = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 100, "action": "hostPing", "blob": large_payload }),
        10_000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(large_ok["success"], json!(true));

    // >1 MiB payload destined for Chrome stdout must fail closed BEFORE writing to Chrome.
    let before_large_chrome = chrome_log.lock().unwrap().len();
    let large_chrome = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 101, "action": "echoLargeTest", "blob": large_payload }),
        10_000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(large_chrome["success"], json!(false));
    assert!(
        large_chrome["error"]
            .as_str()
            .unwrap_or("")
            .contains(&MAX_HOST_TO_EXTENSION_BYTES.to_string()),
        "expected 1 MiB host-to-extension limit error, got {large_chrome:?}"
    );
    assert_eq!(
        chrome_log.lock().unwrap().len(),
        before_large_chrome,
        "oversized host-to-extension message must never be written to Chrome stdout"
    );

    // 2. Guarded extraction happy path (single profile)
    let ok_ext = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 10, "selector": "#sec" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok_ext["success"], json!(true));
    assert_eq!(ok_ext["result"]["value"], json!("UltraSecretToken#99"));

    // Verify preflight ran before evaluateOnPage and received ONLY targetTabId + sensitive=true
    {
        let msgs = chrome_log.lock().unwrap();
        let pf = msgs
            .iter()
            .find(|m| m["action"] == "preflightSecretTarget" && m["targetTabId"] == 10)
            .expect("preflight must precede extraction");
        assert!(pf.get("expression").is_none());
        assert_eq!(pf["sensitive"], json!(true));
    }

    // 3. Admission rejection must fail closed WITHOUT closing tab or quarantine
    let deny_ext = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 3, "action": "extractSecretGuarded", "tabId": 20, "selector": "#sec" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(deny_ext["success"], json!(false));
    assert!(deny_ext["error"]
        .as_str()
        .unwrap()
        .contains("admission failed"));

    let ping_after_deny = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 4, "action": "hostPing" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        ping_after_deny["result"]["sensitiveExtractionInProgress"],
        json!(false)
    );
    assert_eq!(
        ping_after_deny["result"]["browserOutputQuarantined"],
        json!(false)
    );

    // 4. Residual > 0 triggers removeTab and recovers WITHOUT leaking secret plaintext
    let resid_fail = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 5, "action": "extractSecretGuarded", "tabId": 30, "selector": "#sec" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(resid_fail["success"], json!(false));
    assert!(resid_fail["error"]
        .as_str()
        .unwrap()
        .contains("source tab was closed"));
    assert!(
        !serde_json::to_string(&resid_fail)
            .unwrap()
            .contains("LeakedIfNotRedacted#77"),
        "secret value leaked into residual failure reply"
    );
    {
        let msgs = chrome_log.lock().unwrap();
        assert!(
            msgs.iter()
                .any(|m| m["action"] == "removeTab" && m["tabId"] == 30),
            "removeTab must have been sent for residual-secret tab 30"
        );
    }

    // 5. Residual > 0 + failed removeTab triggers permanent quarantine
    let quar = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 6, "action": "extractSecretGuarded", "tabId": 40, "selector": "#sec" }),
        5000,
        client_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(quar["success"], json!(false));
    assert!(quar["error"].as_str().unwrap().contains("quarantined"));

    // Any normal action while quarantined must fail closed, while hostPing still succeeds
    let blocked_qt = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 7, "action": "queryTabs" }),
        5000,
        client_cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(blocked_qt["success"], json!(false));
    assert!(blocked_qt["error"]
        .as_str()
        .unwrap()
        .contains("quarantined"));

    handle.close();
    responder.abort();
}

#[tokio::test]
#[cfg(unix)]
async fn multi_profile_leader_peer_routing_and_leader_failover() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("mesh.sock");

    let (leader_handle, mut l_in_tx, l_out_rx) = spawn_compat_host_locked(
        &sock,
        &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
    )
    .await;
    write_native_frame(
        &mut l_in_tx,
        &json!({ "action": "hello", "profileId": "work-profile" }),
    )
    .await;
    let _l_task = spawn_mock_chrome_responder(l_out_rx, l_in_tx, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "queryTabs" => Some(json!({
                "id": id,
                "result": [{ "id": 101, "windowId": 1, "active": true, "url": "https://work.test" }]
            })),
            "hasTab" => {
                let exists = msg["tabId"] == 101;
                Some(json!({ "id": id, "result": { "exists": exists } }))
            }
            "getProfileSummary" => Some(json!({
                "id": id,
                "result": { "windowCount": 1, "hasFocusedWindow": true, "tabCount": 1 }
            })),
            "evaluateOnPage" => Some(json!({
                "id": id,
                "result": { "result": { "value": "from-work" } }
            })),
            _ => Some(json!({ "id": id, "result": {} })),
        }
    });

    // Spawn second host joining as peer
    let (peer_handle, mut p_in_tx, p_out_rx) = spawn_compat_host_locked(
        &sock,
        &["chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/".into()],
    )
    .await;
    write_native_frame(
        &mut p_in_tx,
        &json!({ "action": "hello", "profileId": "personal-profile" }),
    )
    .await;
    let _p_task = spawn_mock_chrome_responder(p_out_rx, p_in_tx, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "queryTabs" => Some(json!({
                "id": id,
                "result": [{ "id": 202, "windowId": 2, "active": false, "url": "https://personal.test" }]
            })),
            "hasTab" => {
                let exists = msg["tabId"] == 202;
                Some(json!({ "id": id, "result": { "exists": exists } }))
            }
            "getProfileSummary" => Some(json!({
                "id": id,
                "result": { "windowCount": 1, "hasFocusedWindow": false, "tabCount": 1 }
            })),
            "evaluateOnPage" => Some(json!({
                "id": id,
                "result": { "result": { "value": "from-personal" } }
            })),
            _ => Some(json!({ "id": id, "result": {} })),
        }
    });

    wait_for_peer_connected(&leader_handle, "personal-profile").await;

    // queryTabs merges both profiles with `profileId` annotations
    let compat_cfg = chrome_controller::pqc::PqcClientConfig {
        policy: chrome_controller::pqc::IpcTransportPolicy::CompatibilityLocalUnix,
        floor: chrome_controller::pqc::cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: None,
        pinned_root_vk: None,
        client_auth_kp: None,
        floor_file_path: None,
    };
    let merged = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 10, "action": "queryTabs" }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    let tabs = merged["result"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert!(tabs
        .iter()
        .any(|t| t["id"] == 101 && t["profileId"] == "work-profile"));
    assert!(tabs
        .iter()
        .any(|t| t["id"] == 202 && t["profileId"] == "personal-profile"));

    // Evaluate routed transparently to peer tab 202 without needing profileId
    let peer_eval = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 11, "action": "evaluateOnPage", "tabId": 202, "expression": "1+1" }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        peer_eval["result"]["result"]["value"],
        json!("from-personal")
    );

    // Disallowed batch item / nested batch rejected cleanly
    let bad_batch = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 12,
            "action": "batch",
            "actions": [{ "action": "hostPing" }]
        }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(bad_batch["success"], json!(false));

    // Close leader -> peer must re-elect itself as new leader on the same socket
    leader_handle.close();
    let mut elected = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if peer_handle.host_topology_snapshot()["role"] == "leader" {
            elected = true;
            break;
        }
    }
    assert!(
        elected,
        "peer should re-elect itself as leader after leader shutdown"
    );

    let status_after = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 13, "action": "hostStatus" }),
        5000,
        compat_cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        status_after["result"]["profileId"],
        json!("personal-profile")
    );
    assert_eq!(status_after["result"]["peerCount"], json!(0));

    peer_handle.close();
}

#[tokio::test]
async fn oversize_chrome_native_frame_and_oversize_ipc_line_fail_safely() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("limits.sock");
    let (handle, mut chrome_in_tx, _chrome_out_rx) = spawn_compat_host_locked(&sock, &[]).await;

    // 1. Oversize IPC line (> 10MB) closes offending IPC socket without wedging host
    #[cfg(unix)]
    {
        let mut raw = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let big = vec![b'x'; MAX_IPC_LINE_BYTES + 128];
        let _ = raw.write_all(&big).await;
        let _ = raw.write_all(b"\n").await;
        let _ = raw.flush().await;
    }

    // Host remains responsive
    let compat_cfg = chrome_controller::pqc::PqcClientConfig {
        policy: chrome_controller::pqc::IpcTransportPolicy::CompatibilityLocalUnix,
        floor: chrome_controller::pqc::cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: None,
        pinned_root_vk: None,
        client_auth_kp: None,
        floor_file_path: None,
    };
    let ping = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "hostPing" }),
        2000,
        compat_cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(ping["success"], json!(true));

    // 2. Oversize Chrome 4-byte LE header (> 64MB) closes host without OOM
    let huge_header = ((64u32 * 1024 * 1024) + 1).to_le_bytes();
    chrome_in_tx.write_all(&huge_header).await.unwrap();
    chrome_in_tx.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), handle.wait_until_closed())
        .await
        .expect("host must close cleanly on oversized Native Messaging header");
    assert!(handle.is_closed());
}

#[tokio::test]
#[cfg(unix)]
async fn inject_secret_guarded_redaction_and_output_lock_epoch_contention() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("inject-lock.sock");
    let (handle, mut chrome_in_tx, mut chrome_out_rx) = spawn_compat_host_locked(&sock, &[]).await;

    let sent_to_chrome = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent_clone = Arc::clone(&sent_to_chrome);
    let responder = tokio::spawn(async move {
        while let Some(msg) = read_native_frame(&mut chrome_out_rx).await {
            sent_clone.lock().unwrap().push(msg.clone());
            let id = msg["id"].clone();
            let action = msg["action"].as_str().unwrap_or("");
            match (action, msg.get("tabId").and_then(Value::as_u64)) {
                ("preflightSecretTarget", _) => {
                    let tid = msg["targetTabId"].as_u64().unwrap_or(0);
                    let reply = if tid == 20 {
                        json!({ "id": id, "error": "Protected tab inaccessible" })
                    } else {
                        json!({ "id": id, "result": { "tabId": tid } })
                    };
                    write_native_frame(&mut chrome_in_tx, &reply).await;
                }
                ("evaluateOnPage", Some(10)) => {
                    let expr = msg["expression"].as_str().unwrap_or("");
                    if expr.contains("slowOrdinary") {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        write_native_frame(
                            &mut chrome_in_tx,
                            &json!({ "id": id, "result": { "echo": "InjectSecretValue#88" } }),
                        )
                        .await;
                    } else {
                        write_native_frame(
                            &mut chrome_in_tx,
                            &json!({ "id": id, "result": { "result": { "value": { "injected": true } } } }),
                        )
                        .await;
                    }
                }
                _ => {
                    write_native_frame(&mut chrome_in_tx, &json!({ "id": id, "result": {} })).await;
                }
            }
        }
    });

    let compat_cfg = chrome_controller::pqc::PqcClientConfig {
        policy: chrome_controller::pqc::IpcTransportPolicy::CompatibilityLocalUnix,
        floor: chrome_controller::pqc::cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: None,
        pinned_root_vk: None,
        client_auth_kp: None,
        floor_file_path: None,
    };

    // 1. injectSecretGuarded happy path: injects, does NOT send duplicate guardValue, and masks secret in outputs!
    let ok_inj = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 1,
            "action": "injectSecretGuarded",
            "tabId": 10,
            "selector": "#pw",
            "value": "InjectSecretValue#88"
        }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok_inj["success"], json!(true));
    assert_eq!(ok_inj["result"], json!({ "injected": true }));
    {
        let msgs = sent_to_chrome.lock().unwrap();
        let eval_msg = msgs
            .iter()
            .find(|m| m["action"] == "evaluateOnPage")
            .unwrap();
        assert!(
            eval_msg.get("guardValue").is_none(),
            "guardValue must not bloat Chrome frame"
        );
    }

    // 2. Subsequent ordinary action redacts injected secret!
    let redacted = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "evaluateOnPage", "tabId": 10, "expression": "slowOrdinary" }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(redacted["success"], json!(true));
    let dumped = serde_json::to_string(&redacted).unwrap();
    assert!(!dumped.contains("InjectSecretValue#88"));
    assert!(dumped.contains("[SECURE_CLIPBOARD_REDACTED]"));

    // 3. Batch items with spoofed internal sensitive flags are stripped before forwarding
    send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 3,
            "action": "batch",
            "mode": "sequential",
            "actions": [{ "action": "queryTabs", "sensitive": true, "guardTtlSeconds": 999 }]
        }),
        5000,
        compat_cfg.clone(),
        None,
    )
    .await
    .unwrap();
    {
        let msgs = sent_to_chrome.lock().unwrap();
        let batch_msg = msgs.iter().find(|m| m["action"] == "batch").unwrap();
        let item = batch_msg["actions"][0].as_object().unwrap();
        assert!(!item.contains_key("sensitive"));
        assert!(!item.contains_key("guardTtlSeconds"));
    }

    // 4. Preflight refusal on tab 20 fails closed
    let bad_inj = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 4,
            "action": "injectSecretGuarded",
            "tabId": 20,
            "selector": "#pw",
            "value": "OtherSecret#99"
        }),
        5000,
        compat_cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(bad_inj["success"], json!(false));

    handle.close();
    responder.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn native_host_exits_promptly_on_sigterm_while_stdin_stays_open() {
    for (sig, sig_name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGINT, "SIGINT")] {
        let dir = TempDir::new().unwrap();
        let sock = dir.path().join(format!("{sig_name}.sock"));
        let pid_path = pid_file_path_for_socket(&sock);
        let pqc_dir = dir.path().join("pqc");
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_chrome-controller"));
        cmd.args([
            "native-host",
            "chrome-extension://gocbenlgkgeaiifofilndbnaeigpplca/",
        ])
        .env("CHROME_CONTROLLER_SOCKET", &sock)
        .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
        .env("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        // Hold stdin open (as Chrome does until the OS reaps the pipe), so an
        // un-detached tokio::io::stdin() blocking read would stall Runtime::drop.
        let _kept_stdin = child.stdin.take().unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let compat_cfg = compat_client_cfg();
        loop {
            if sock.exists() && pid_path.exists() {
                if let Ok(ping) = send_ipc_request_with_config(
                    &sock,
                    &json!({ "id": 1, "action": "hostPing" }),
                    1500,
                    compat_cfg.clone(),
                    None,
                )
                .await
                {
                    if ping["success"] == json!(true) {
                        break;
                    }
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "native-host failed to become ready before {sig_name}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let pid = child.id() as libc::pid_t;
        // SAFETY: `pid` is our live child process and `sig` is SIGTERM or SIGINT.
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);

        let exit_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if std::time::Instant::now() >= exit_deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("native-host hung past 3s on {sig_name} while stdin remained open");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            status.success(),
            "expected clean exit on {sig_name}, got {status}"
        );
        assert!(
            !sock.exists(),
            "expected socket to be unlinked on clean {sig_name} shutdown"
        );
        assert!(
            !pid_path.exists(),
            "expected PID file to be unlinked on clean {sig_name} shutdown"
        );
    }
}

fn compat_client_cfg() -> chrome_controller::pqc::PqcClientConfig {
    chrome_controller::pqc::PqcClientConfig {
        policy: chrome_controller::pqc::IpcTransportPolicy::CompatibilityLocalUnix,
        floor: chrome_controller::pqc::cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: None,
        pinned_root_vk: None,
        client_auth_kp: None,
        floor_file_path: None,
    }
}

async fn start_compat_two_profile_mesh(
    sock: &Path,
    leader_profile: &str,
    peer_profile: &str,
) -> (
    NativeHostHandle,
    DuplexStream,
    DuplexStream,
    NativeHostHandle,
    DuplexStream,
    DuplexStream,
) {
    let (leader_handle, mut l_in_tx, l_out_rx) = spawn_compat_host_locked(
        sock,
        &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
    )
    .await;
    write_native_frame(
        &mut l_in_tx,
        &json!({ "action": "hello", "profileId": leader_profile }),
    )
    .await;

    let (peer_handle, mut p_in_tx, p_out_rx) = spawn_compat_host_locked(
        sock,
        &["chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/".into()],
    )
    .await;
    write_native_frame(
        &mut p_in_tx,
        &json!({ "action": "hello", "profileId": peer_profile }),
    )
    .await;

    wait_for_peer_connected(&leader_handle, peer_profile).await;
    (
        leader_handle,
        l_in_tx,
        l_out_rx,
        peer_handle,
        p_in_tx,
        p_out_rx,
    )
}

fn extract_guard_nonce(expr: &str) -> String {
    let call_idx = expr
        .rfind(")(secret,")
        .expect("guard IIFE invocation missing from extraction expression");
    let tail = &expr[call_idx..];
    let q_end = tail
        .rfind('"')
        .expect("closing quote for guardNonce missing");
    let q_start = tail[..q_end]
        .rfind('"')
        .expect("opening quote for guardNonce missing");
    tail[q_start + 1..q_end].to_string()
}

fn guarded_eval_reply_for(msg: &Value, secret: &str) -> Value {
    let id = msg["id"].clone();
    let nonce = msg["expression"]
        .as_str()
        .map(extract_guard_nonce)
        .unwrap_or_default();
    json!({
        "id": id,
        "result": {
            "result": {
                "value": {
                    "secret": secret,
                    "guard": { "guarded": true, "residual": 0, "masked": 1, "guardNonce": nonce }
                }
            }
        }
    })
}

/// Regression: `route_ipc_action` held the mesh lock while taking a separate
/// identity lock, and `host_topology_snapshot` (hostStatus, the watchdog, MCP
/// health) and the local profile summary did the reverse. Run together they
/// deadlocked the host: alive, socket bound, answering nothing. Identity now lives
/// under the mesh lock; this keeps snapshots and routed requests racing so any new
/// lock cycle or re-entrant lock on these paths stalls it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topology_snapshots_never_deadlock_with_routed_requests() {
    let _g = ENV_LOCK.lock().await;
    let cfg = compat_client_cfg();
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("lock-order.sock");
    let (handle, chrome_in_tx, chrome_out_rx) = spawn_compat_host_locked(
        &sock,
        &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
    )
    .await;
    let _chrome = spawn_mock_chrome_responder(chrome_out_rx, chrome_in_tx, |msg| {
        Some(json!({ "id": msg["id"], "result": [] }))
    });

    // A deadlock wedges the runtime's workers, so no tokio timer could report it:
    // watch progress from a plain OS thread and fail the run when it stalls.
    let progress = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    {
        let progress = Arc::clone(&progress);
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || {
            let (mut last, mut stalled_ms) = (0u64, 0u64);
            while !finished.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                let now = progress.load(Ordering::Relaxed);
                stalled_ms = if now == last { stalled_ms + 100 } else { 0 };
                last = now;
                if stalled_ms >= 10_000 {
                    // Written past the harness's output capture, which exit() would discard.
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "topology_snapshots_never_deadlock_with_routed_requests: no progress for 10 s \
                         after {now} operations; host lock cycle or re-entrant lock"
                    );
                    std::process::exit(101);
                }
            }
        });
    }

    // Topology snapshots in a tight loop on a plain OS thread.
    let stop = Arc::new(AtomicBool::new(false));
    // Stops both helper threads however this test ends, a failed assertion included.
    struct StopOnDrop(Vec<Arc<AtomicBool>>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            for flag in &self.0 {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }
    let _stop_helpers = StopOnDrop(vec![Arc::clone(&stop), Arc::clone(&finished)]);
    let snapshots = {
        let handle = handle.clone();
        let stop = Arc::clone(&stop);
        let progress = Arc::clone(&progress);
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let topo = handle.host_topology_snapshot();
                assert_eq!(topo["role"], "leader");
                progress.fetch_add(1, Ordering::Relaxed);
                n += 1;
            }
            n
        })
    };

    // Routed requests on the runtime's workers: every one passes the peer-count
    // check, and hostStatus takes the snapshot path there too.
    let mut workers = Vec::new();
    for worker in 0..4u64 {
        let sock = sock.clone();
        let cfg = cfg.clone();
        let progress = Arc::clone(&progress);
        workers.push(tokio::spawn(async move {
            for i in 0..300u64 {
                let action = if i % 3 == 0 {
                    "hostStatus"
                } else {
                    "queryTabs"
                };
                let res = send_ipc_request_with_config(
                    &sock,
                    &json!({ "id": worker * 1000 + i, "action": action }),
                    15_000,
                    cfg.clone(),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(res["success"], true, "{action}: {res:?}");
                progress.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for w in workers {
        w.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let snapshot_count = snapshots.join().unwrap();
    finished.store(true, Ordering::Relaxed);
    assert!(snapshot_count > 0);
    handle.close();
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_extraction_reaches_owning_profile_while_protecting_another_tab() {
    let _g = ENV_LOCK.lock().await;
    let cfg = compat_client_cfg();
    for owner_is_leader in [true, false] {
        let tmp = TempDir::new().unwrap();
        let empty_pqc = tmp.path().join("no-pqc");
        let _env = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            (
                "CHROME_CONTROLLER_PQC_DIR",
                Some(empty_pqc.to_str().unwrap()),
            ),
        ]);
        let sock = tmp.path().join("owner-locked.sock");
        let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
            start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

        let owner_fn = |msg: &Value| -> Option<(u64, Value)> {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((
                    0,
                    json!({
                        "id": id,
                        "error": "Browser output is locked while a protected secret tab is active"
                    }),
                )),
                "preflightSecretTarget" => {
                    assert_eq!(msg["sensitive"], json!(true));
                    Some((
                        0,
                        json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
                    ))
                }
                "evaluateOnPage" => {
                    Some((0, guarded_eval_reply_for(msg, "SyntheticOwnerLockedValue")))
                }
                other => panic!("unexpected owner action {other}"),
            }
        };
        let other_fn = |msg: &Value| -> Option<(u64, Value)> {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
                other => panic!("unexpected non-owner action {other}"),
            }
        };

        let (l_task, l_log) = if owner_is_leader {
            spawn_delayed_mock_chrome_responder(l_out, l_in, owner_fn)
        } else {
            spawn_delayed_mock_chrome_responder(l_out, l_in, other_fn)
        };
        let (p_task, p_log) = if owner_is_leader {
            spawn_delayed_mock_chrome_responder(p_out, p_in, other_fn)
        } else {
            spawn_delayed_mock_chrome_responder(p_out, p_in, owner_fn)
        };

        let res = send_ipc_request_with_config(
            &sock,
            &json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 31, "selector": "#key" }),
            5000,
            cfg.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res["success"], json!(true), "res={res:?}");
        assert_eq!(res["result"]["value"], json!("SyntheticOwnerLockedValue"));

        let other_log = if owner_is_leader { &p_log } else { &l_log };
        assert!(
            !other_log
                .lock()
                .unwrap()
                .iter()
                .any(|a| a == "preflightSecretTarget"),
            "determinate non-owner must not receive preflightSecretTarget"
        );

        peer_h.close();
        leader_h.close();
        l_task.abort();
        p_task.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_routing_stays_strict_when_locked_profile_cannot_prove_absence() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("strict-locked.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 41 } }),
            )),
            "evaluateOnPage" => panic!("page action must not run while peer is unverified"),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "error": "Browser output is locked while a protected secret tab is active" }),
            )),
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "error": "Guarded target admission failed" }),
            )),
            _ => Some((0, json!({ "id": id, "error": "unexpected" }))),
        }
    });

    let cfg = compat_client_cfg();
    let refused = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 41, "selector": "#k" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(refused["success"], json!(false));
    let err = refused["error"].as_str().unwrap();
    assert!(
        err.contains("Cannot verify unique tabId 41")
            && err.contains("prof_peer")
            && err.contains("pass profileId explicitly"),
        "unexpected error: {err}"
    );
    assert!(
        !l_log.lock().unwrap().iter().any(|a| a == "evaluateOnPage"),
        "leader evaluateOnPage must not have run"
    );

    // Missing tab on guarded action reports routing error distinct from admission failure
    let missing = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 999, "selector": "#k" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(missing["success"], json!(false));
    let merr = missing["error"].as_str().unwrap();
    assert!(
        merr.contains("Guarded target routing failed")
            && merr.contains("unverified: prof_peer")
            && merr.contains("no secret operation started"),
        "unexpected missing-tab error: {merr}"
    );

    // External IPC clients must never be able to call internal __probeGuardedTarget
    let internal_err = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 3, "action": "__probeGuardedTarget", "tabId": 41 }),
        5000,
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(internal_err["success"], json!(false));
    assert!(internal_err["error"]
        .as_str()
        .unwrap()
        .contains("Unknown action"));

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn slow_owner_past_collision_grace_succeeds_for_tab_guarded_create_and_batch_routing() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("slow-owner.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    // Leader is fast (0 ms), windowless, and owns no tabs
    let (l_task, _l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
            "getProfileSummary" => Some((
                0,
                json!({ "id": id, "result": { "windowCount": 0, "hasFocusedWindow": false, "tabCount": 0 } }),
            )),
            "createTab" => {
                panic!("fast windowless leader must not steal createTab from slow focused peer")
            }
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    // Peer is slow (1100 ms > old 800 ms probe cap), focused, and owns tab 61 + new tabs
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                1100,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 61 } }),
            )),
            "getProfileSummary" => Some((
                1100,
                json!({ "id": id, "result": { "windowCount": 1, "hasFocusedWindow": true, "tabCount": 1 } }),
            )),
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            "evaluateOnPage" => {
                if msg.get("sensitive") == Some(&json!(true)) {
                    Some((0, guarded_eval_reply_for(msg, "SyntheticSlowOwnerSecret")))
                } else {
                    Some((
                        0,
                        json!({ "id": id, "result": { "result": { "value": "slow-ok" } } }),
                    ))
                }
            }
            "createTab" => Some((
                0,
                json!({ "id": id, "result": { "id": 62, "windowId": 2 } }),
            )),
            "batch" => Some((
                0,
                json!({
                    "id": id,
                    "result": {
                        "mode": "sequential",
                        "success": true,
                        "results": [
                            { "index": 0, "action": "createTab", "success": true, "result": { "id": 63 } },
                            { "index": 1, "action": "evaluateOnPage", "success": true, "result": { "result": { "value": "slow-ok" } } }
                        ]
                    }
                }),
            )),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    let cfg = compat_client_cfg();
    let eval_res = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "evaluateOnPage", "tabId": 61, "expression": "1" }),
        10_000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(eval_res["success"], json!(true), "eval_res={eval_res:?}");

    let guarded_res = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 61, "selector": "#k" }),
        10_000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        guarded_res["success"],
        json!(true),
        "guarded_res={guarded_res:?}"
    );
    assert_eq!(
        guarded_res["result"]["value"],
        json!("SyntheticSlowOwnerSecret")
    );

    // Slow focused peer beats faster windowless leader
    let created = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 3, "action": "createTab", "url": "https://slow.test" }),
        10_000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(created["success"], json!(true), "created={created:?}");
    assert_eq!(
        created["result"],
        json!({ "id": 62, "windowId": 2, "profileId": "prof_peer" })
    );

    // Batch with both createTab and tabId routes cleanly in one phase
    let batch = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 4,
            "action": "batch",
            "mode": "sequential",
            "actions": [
                { "action": "createTab", "url": "https://slow.test/2" },
                { "action": "evaluateOnPage", "tabId": 61, "expression": "2" }
            ]
        }),
        10_000,
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(batch["success"], json!(true), "batch={batch:?}");

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn abandoned_routing_probe_never_blocks_guarded_while_page_request_does() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("orphan-probe.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((1200, json!({ "id": id, "result": { "exists": false } }))),
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            "evaluateOnPage" => Some((0, guarded_eval_reply_for(msg, "SyntheticAfterOrphanValue"))),
            "snapshotElements" => Some((600, json!({ "id": id, "result": { "elements": [] } }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 51 } }),
            )),
            "clickSelector" => Some((
                0,
                json!({ "id": id, "result": { "clicked": msg["tabId"] } }),
            )),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    let cfg = compat_client_cfg();
    // 1. Ordinary click routes via peer after 800ms grace while leader's hasTab is still pending in Chrome!
    let click = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "clickSelector", "tabId": 51, "selector": "#go" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(click["success"], json!(true), "click={click:?}");
    assert!(
        leader_h.liveness_snapshot()["pendingRequests"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "leader hasTab probe should still be in pendingRequests right after grace"
    );

    // 2. Guarded extraction with explicit profileId on leader succeeds even though metadata-only hasTab is pending!
    let guarded = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 2,
            "action": "extractSecretGuarded",
            "tabId": 7,
            "selector": "#k",
            "profileId": "prof_lead"
        }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(guarded["success"], json!(true), "guarded={guarded:?}");
    assert_eq!(
        guarded["result"]["value"],
        json!("SyntheticAfterOrphanValue")
    );

    // 3. Wait for orphan hasTab to settle, then verify a real page-data request (snapshotElements) still blocks guarded!
    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while leader_h.liveness_snapshot()["pendingRequests"]
        .as_u64()
        .unwrap_or(1)
        != 0
    {
        assert!(
            tokio::time::Instant::now() < settle_deadline,
            "orphan hasTab did not settle"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let sock_c = sock.clone();
    let cfg_c = cfg.clone();
    let snap_task = tokio::spawn(async move {
        send_ipc_request_with_config(
            &sock_c,
            &json!({ "id": 3, "action": "snapshotElements", "tabId": 8, "profileId": "prof_lead" }),
            5000,
            cfg_c,
            None,
        )
        .await
    });
    let snap_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !l_log
        .lock()
        .unwrap()
        .iter()
        .any(|a| a == "snapshotElements")
    {
        assert!(
            tokio::time::Instant::now() < snap_deadline,
            "snapshotElements never reached leader Chrome"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let refused = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 4,
            "action": "extractSecretGuarded",
            "tabId": 7,
            "selector": "#k",
            "profileId": "prof_lead"
        }),
        5000,
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(refused["success"], json!(false));
    assert!(refused["error"]
        .as_str()
        .unwrap()
        .contains("already in progress"));

    let _ = snap_task.await;
    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn quarantine_blocks_all_guarded_ops_and_invalid_inputs_do_not_abort_ordinary_ops() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("quarantine.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "evaluateOnPage" => {
                let expr = msg["expression"].as_str().unwrap_or("");
                if expr.contains("slowOrdinary") {
                    Some((
                        250,
                        json!({ "id": id, "result": { "result": { "value": "ok" } } }),
                    ))
                } else {
                    Some((
                        0,
                        json!({ "id": id, "result": { "result": { "value": { "unexpected": true } } } }),
                    ))
                }
            }
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            "removeTab" => Some((0, json!({ "id": id, "error": "cannot close locked tab" }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    let cfg = compat_client_cfg();
    // 1. Start slow ordinary request; send invalid guarded requests while in-flight -> reject input without aborting ordinary request!
    let sock_c = sock.clone();
    let cfg_c = cfg.clone();
    let ord_task = tokio::spawn(async move {
        send_ipc_request_with_config(
            &sock_c,
            &json!({
                "id": 1,
                "action": "evaluateOnPage",
                "tabId": 10,
                "profileId": "prof_lead",
                "expression": "'slowOrdinary'"
            }),
            5000,
            cfg_c,
            None,
        )
        .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !l_log.lock().unwrap().iter().any(|a| a == "evaluateOnPage") {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let bad_ext = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 0, "profileId": "prof_lead" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(bad_ext["success"], json!(false));
    assert!(bad_ext["error"].as_str().unwrap().contains("valid tabId"));

    let oversized = "x".repeat(MAX_SENSITIVE_VALUE_BYTES + 1);
    let bad_inj = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 3,
            "action": "injectSecretGuarded",
            "tabId": 10,
            "selector": "#pw",
            "value": oversized,
            "profileId": "prof_lead"
        }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(bad_inj["success"], json!(false));
    assert!(bad_inj["error"].as_str().unwrap().contains("maximum size"));

    let ord_res = ord_task.await.unwrap().unwrap();
    assert_eq!(
        ord_res["success"],
        json!(true),
        "ordinary op must not be aborted: {ord_res:?}"
    );

    // 2. Indeterminate extractSecretGuarded with failing removeTab triggers quarantine.
    let trig = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 4,
            "action": "extractSecretGuarded",
            "tabId": 10,
            "selector": "#sec",
            "profileId": "prof_lead"
        }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(trig["success"], json!(false));
    assert!(trig["error"].as_str().unwrap().contains("quarantined"));
    assert_eq!(
        leader_h.liveness_snapshot()["browserOutputQuarantined"],
        json!(true)
    );

    // 3. Quarantine blocks extractSecretGuarded, injectSecretGuarded (even invalid!), and ordinary ops before reaching Chrome.
    let log_len_before = l_log.lock().unwrap().len();
    for (req_id, payload) in [
        (
            5,
            json!({ "id": 5, "action": "extractSecretGuarded", "tabId": 10, "selector": "#sec", "profileId": "prof_lead" }),
        ),
        (
            6,
            json!({ "id": 6, "action": "injectSecretGuarded", "tabId": 10, "selector": "#pw", "value": "abc", "profileId": "prof_lead" }),
        ),
        (
            7,
            json!({ "id": 7, "action": "injectSecretGuarded", "tabId": 0, "profileId": "prof_lead" }),
        ),
        (
            8,
            json!({ "id": 8, "action": "queryTabs", "profileId": "prof_lead" }),
        ),
    ] {
        let r = send_ipc_request_with_config(&sock, &payload, 5000, cfg.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            r["success"],
            json!(false),
            "req {req_id} must fail under quarantine: {r:?}"
        );
        assert!(
            r["error"].as_str().unwrap().contains("quarantined"),
            "req {req_id} expected quarantine error, got {r:?}"
        );
    }
    assert_eq!(
        l_log.lock().unwrap().len(),
        log_len_before,
        "quarantined host must fail closed before reaching Chrome"
    );

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn preupgrade_peer_fallback_epoch_contention_and_late_guarded_second_owner_collision() {
    let _g = ENV_LOCK.lock().await;
    let cfg = compat_client_cfg();

    // Part A: an unqualified guarded extraction reaches a peer-owned tab (the peer
    // answers the ownership probe itself, from its own hasTab). A mid-flight metadata
    // hasTab loses when extractSecretGuarded bumps output_lock_epoch. The pre-upgrade
    // peer fallback needs a peer that does not know the probe:
    // preupgrade_peer_answering_unknown_action_routes_guarded_through_plain_has_tab.
    {
        let tmp = TempDir::new().unwrap();
        let empty_pqc = tmp.path().join("no-pqc");
        let _env = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            (
                "CHROME_CONTROLLER_PQC_DIR",
                Some(empty_pqc.to_str().unwrap()),
            ),
        ]);
        let sock = tmp.path().join("fallback.sock");
        let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
            start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

        let (l_task, l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((250, json!({ "id": id, "result": { "exists": false } }))),
                "preflightSecretTarget" => Some((
                    0,
                    json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
                )),
                "evaluateOnPage" => Some((0, guarded_eval_reply_for(msg, "EpochContentionSecret"))),
                _ => Some((0, json!({ "id": id, "result": {} }))),
            }
        });
        let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((
                    0,
                    json!({ "id": id, "result": { "exists": msg["tabId"] == 88 } }),
                )),
                "preflightSecretTarget" => Some((
                    0,
                    json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
                )),
                "evaluateOnPage" => Some((0, guarded_eval_reply_for(msg, "PreUpgradePeerSecret"))),
                _ => Some((0, json!({ "id": id, "result": {} }))),
            }
        });

        let ext = send_ipc_request_with_config(
            &sock,
            &json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 88, "selector": "#k" }),
            5000,
            cfg.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            ext["success"],
            json!(true),
            "peer-owned extract failed: {ext:?}"
        );
        assert_eq!(ext["result"]["value"], json!("PreUpgradePeerSecret"));

        // Verify mid-flight hasTab fails closed when extractSecretGuarded runs concurrently & bumps output_lock_epoch!
        let sock_c = sock.clone();
        let cfg_c = cfg.clone();
        let log_before = l_log.lock().unwrap().len();
        let has_tab_task = tokio::spawn(async move {
            send_ipc_request_with_config(
                &sock_c,
                &json!({ "id": 2, "action": "hasTab", "tabId": 5, "profileId": "prof_lead" }),
                5000,
                cfg_c,
                None,
            )
            .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while l_log.lock().unwrap()[log_before..]
            .iter()
            .all(|a| a != "hasTab")
        {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grd_res = send_ipc_request_with_config(
            &sock,
            &json!({ "id": 3, "action": "extractSecretGuarded", "tabId": 7, "selector": "#s", "profileId": "prof_lead" }),
            5000,
            cfg.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            grd_res["success"],
            json!(true),
            "guarded op must proceed alongside metadata hasTab: {grd_res:?}"
        );

        let has_tab_res = has_tab_task.await.unwrap().unwrap();
        assert_eq!(
            has_tab_res["success"],
            json!(false),
            "hasTab spanning guarded epoch change must fail closed: {has_tab_res:?}"
        );
        assert!(has_tab_res["error"]
            .as_str()
            .unwrap()
            .contains("guarded action ran"));

        peer_h.close();
        leader_h.close();
        l_task.abort();
        p_task.abort();
    }

    // Part B: 800ms grace divergence — late second owner (at 950ms > 800ms) is ignored for ordinary
    // clickSelector (succeeds on fast owner) but fails closed for guarded extractSecretGuarded.
    {
        let tmp = TempDir::new().unwrap();
        let empty_pqc = tmp.path().join("no-pqc");
        let _env = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            (
                "CHROME_CONTROLLER_PQC_DIR",
                Some(empty_pqc.to_str().unwrap()),
            ),
        ]);
        let sock = tmp.path().join("grace-diverge.sock");
        let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
            start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

        let (l_task, _l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((
                    0,
                    json!({ "id": id, "result": { "exists": msg["tabId"] == 77 } }),
                )),
                "clickSelector" => Some((0, json!({ "id": id, "result": { "clicked": 77 } }))),
                _ => Some((0, json!({ "id": id, "result": {} }))),
            }
        });
        let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
            let id = msg["id"].clone();
            match msg["action"].as_str().unwrap_or("") {
                "hasTab" => Some((
                    950,
                    json!({ "id": id, "result": { "exists": msg["tabId"] == 77 } }),
                )),
                _ => Some((0, json!({ "id": id, "result": {} }))),
            }
        });

        let ord = send_ipc_request_with_config(
            &sock,
            &json!({ "id": 10, "action": "clickSelector", "tabId": 77, "selector": "#go" }),
            5000,
            cfg.clone(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            ord["success"],
            json!(true),
            "ordinary op should use fast owner at 800ms: {ord:?}"
        );

        // Let slow probe finish settling before guarded collision check.
        let settle = tokio::time::Instant::now() + Duration::from_secs(3);
        while peer_h.liveness_snapshot()["pendingRequests"]
            .as_u64()
            .unwrap_or(1)
            != 0
        {
            assert!(tokio::time::Instant::now() < settle);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let grd = send_ipc_request_with_config(
            &sock,
            &json!({ "id": 11, "action": "extractSecretGuarded", "tabId": 77, "selector": "#s" }),
            5000,
            cfg,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            grd["success"],
            json!(false),
            "guarded must wait past 800ms and detect collision: {grd:?}"
        );
        assert!(grd["error"].as_str().unwrap().contains("profileId"));

        peer_h.close();
        leader_h.close();
        l_task.abort();
        p_task.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn create_tab_window_routing_fallback_and_multi_profile_batch_fanout() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("create-batch.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasWindow" => Some((0, json!({ "id": id, "error": "Unknown action: hasWindow" }))),
            "getProfileSummary" => Some((0, json!({ "id": id, "error": "summary unsupported" }))),
            "queryTabs" => {
                if msg["queryInfo"]["windowId"] == 999 {
                    Some((
                        0,
                        json!({ "id": id, "result": [{ "id": 10, "windowId": 999 }] }),
                    ))
                } else if msg["queryInfo"]["windowId"] == 555 {
                    Some((0, json!({ "id": id, "result": [] })))
                } else {
                    Some((
                        0,
                        json!({ "id": id, "result": [{ "id": 11, "windowId": 1, "active": false }] }),
                    ))
                }
            }
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 11 } }),
            )),
            "clickSelector" => Some((0, json!({ "id": id, "result": { "clicked": 11 } }))),
            "createTab" => Some((
                0,
                json!({ "id": id, "result": { "id": 12, "windowId": 1 } }),
            )),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });
    let (p_task, p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasWindow" => Some((0, json!({ "id": id, "error": "Unknown action: hasWindow" }))),
            "getProfileSummary" => Some((
                0,
                json!({ "id": id, "result": { "windowCount": 1, "hasFocusedWindow": true, "tabCount": 2 } }),
            )),
            "queryTabs" => {
                if msg["queryInfo"]["windowId"] == 555 || msg["queryInfo"]["windowId"] == 999 {
                    Some((
                        0,
                        json!({ "id": id, "result": [{ "id": 20, "windowId": msg["queryInfo"]["windowId"] }] }),
                    ))
                } else {
                    Some((
                        0,
                        json!({ "id": id, "result": [{ "id": 21, "windowId": 2, "active": true }] }),
                    ))
                }
            }
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 21 } }),
            )),
            "createTab" => Some((
                0,
                json!({ "id": id, "result": { "id": 22, "windowId": 555 } }),
            )),
            "createWindow" => Some((0, json!({ "id": id, "result": { "id": 777 } }))),
            "evaluateOnPage" => Some((
                0,
                json!({ "id": id, "result": { "result": { "value": "peer-eval" } } }),
            )),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    let cfg = compat_client_cfg();
    // 1. createTab with windowId=555 owned solely by peer routes to peer & annotates profileId.
    let ct_win = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 1, "action": "createTab", "windowId": 555, "url": "https://a.test" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ct_win["success"], json!(true), "ct_win={ct_win:?}");
    assert_eq!(ct_win["result"]["profileId"], json!("prof_peer"));

    // 2. Conflicting windowId=999 in both profiles fails closed.
    let ct_conflict = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "createTab", "windowId": 999, "url": "https://b.test" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ct_conflict["success"], json!(false));

    // 3. createWindow picks focused peer (and leader's getProfileSummary error fell back to queryTabs cleanly).
    let cw = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 3, "action": "createWindow", "url": "https://c.test" }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(cw["success"], json!(true), "cw={cw:?}");
    assert_eq!(cw["result"]["id"], json!(777));

    // 4. Multi-profile sequential batch: local clickSelector(11) + peer evaluateOnPage(21) + missing tabId(9999) error!
    let pre_probes = l_log
        .lock()
        .unwrap()
        .iter()
        .filter(|a| *a == "hasTab")
        .count()
        + p_log
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "hasTab")
            .count();
    let batch_res = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 4,
            "action": "batch",
            "mode": "sequential",
            "actions": [
                { "action": "clickSelector", "tabId": 11, "selector": "#ok" },
                { "action": "evaluateOnPage", "tabId": 21, "expression": "1" },
                { "action": "clickSelector", "tabId": 9999, "selector": "#miss" }
            ]
        }),
        5000,
        cfg,
        None,
    )
    .await
    .unwrap();
    let results = batch_res["result"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["success"], json!(true));
    assert_eq!(results[1]["success"], json!(true));
    assert_eq!(results[2]["success"], json!(false));
    let post_probes = l_log
        .lock()
        .unwrap()
        .iter()
        .filter(|a| *a == "hasTab")
        .count()
        + p_log
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "hasTab")
            .count();
    assert_eq!(post_probes - pre_probes, 6);

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn inject_secret_guarded_redaction_and_quarantine_across_profiles() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("inject-peer.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, _l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 42 } }),
            )),
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            "evaluateOnPage" => Some((
                0,
                json!({ "id": id, "error": "DOM error setting PeerInjectSecret#42" }),
            )),
            "removeTab" => Some((0, json!({ "id": id, "error": "close failed" }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    let cfg = compat_client_cfg();
    let res = send_ipc_request_with_config(
        &sock,
        &json!({
            "id": 1,
            "action": "injectSecretGuarded",
            "tabId": 42,
            "selector": "#secret-field",
            "value": "PeerInjectSecret#42"
        }),
        5000,
        cfg.clone(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["success"], json!(false));
    let err_str = res["error"].as_str().unwrap();
    assert!(
        !err_str.contains("PeerInjectSecret#42"),
        "injected secret leaked in error: {err_str}"
    );
    assert!(
        err_str.contains("quarantined"),
        "expected peer quarantine: {err_str}"
    );
    assert_eq!(
        peer_h.liveness_snapshot()["browserOutputQuarantined"],
        json!(true)
    );

    let followup = send_ipc_request_with_config(
        &sock,
        &json!({ "id": 2, "action": "queryTabs", "profileId": "prof_peer" }),
        5000,
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(followup["success"], json!(false));
    assert!(followup["error"].as_str().unwrap().contains("quarantined"));

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

// ── #30 parity: fake peers and fail-closed ownership answers ──────────────────

const PROTECTED_TAB_LOCK: &str = "Browser output is locked while a protected secret tab is active";

type PeerAnswer = Arc<dyn Fn(&str, &Value) -> (u64, Value) + Send + Sync>;

/// A peer host speaking the compat peer protocol, scripted by `answer(action, params)`
/// which returns `(delay_ms, peerResponse body)`. Records each action and its params.
async fn register_fake_peer(
    sock: &Path,
    profile_id: &str,
    answer: PeerAnswer,
) -> Arc<Mutex<Vec<(String, Value)>>> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stream = tokio::net::UnixStream::connect(sock).await.unwrap();
    let (r, w) = stream.into_split();
    let w = Arc::new(tokio::sync::Mutex::new(w));
    w.lock()
        .await
        .write_all(
            format!(
                "{}\n",
                json!({ "action": "__registerPeer", "profileId": profile_id, "pid": 4242 })
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut lines = BufReader::new(r).lines();
    let first = lines.next_line().await.unwrap().unwrap();
    assert!(first.contains("peerRegistered"), "{first}");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["type"] != "peerRequest" {
                continue;
            }
            let action = msg["action"].as_str().unwrap_or("").to_string();
            seen_c
                .lock()
                .unwrap()
                .push((action.clone(), msg["params"].clone()));
            let (delay, mut body) = answer(&action, &msg["params"]);
            body["type"] = json!("peerResponse");
            body["requestId"] = msg["requestId"].clone();
            let w = Arc::clone(&w);
            tokio::spawn(async move {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let _ = w
                    .lock()
                    .await
                    .write_all(format!("{body}\n").as_bytes())
                    .await;
            });
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    seen
}

fn peer_ok(result: Value) -> (u64, Value) {
    (0, json!({ "success": true, "result": result }))
}

fn peer_actions(seen: &Arc<Mutex<Vec<(String, Value)>>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(a, _)| a.clone())
        .collect()
}

type ChromeScript = fn(&Value) -> Option<(u64, Value)>;

/// A leader host (`prof_lead`) on compat IPC with scripted Chrome, plus the env it needs.
async fn start_compat_leader(
    tmp: &TempDir,
    name: &str,
    chrome: ChromeScript,
) -> (
    EnvReset,
    std::path::PathBuf,
    NativeHostHandle,
    tokio::task::JoinHandle<Vec<Value>>,
    Arc<Mutex<Vec<String>>>,
) {
    let empty_pqc = tmp.path().join("no-pqc");
    let env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join(name);
    let (handle, mut l_in, l_out) = spawn_compat_host_locked(
        &sock,
        &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
    )
    .await;
    write_native_frame(
        &mut l_in,
        &json!({ "action": "hello", "profileId": "prof_lead" }),
    )
    .await;
    let (task, log) = spawn_delayed_mock_chrome_responder(l_out, l_in, chrome);
    (env, sock, handle, task, log)
}

async fn compat_ipc(sock: &Path, req: Value) -> Value {
    Value::Object(
        send_ipc_request_with_config(sock, &req, 70_000, compat_client_cfg(), None)
            .await
            .unwrap(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_ownership_probes_fail_closed_on_wrong_malformed_busy_or_doubled_answers() {
    let _g = ENV_LOCK.lock().await;

    // 1. The leader's admission acknowledges a different tab: not ownership.
    {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "ack-other.sock", |m| {
            let id = m["id"].clone();
            Some((
                0,
                match m["action"].as_str().unwrap_or("") {
                    "hasTab" => json!({ "id": id, "error": PROTECTED_TAB_LOCK }),
                    "preflightSecretTarget" => json!({ "id": id, "result": { "tabId": 92 } }),
                    _ => json!({ "id": id, "error": "unexpected" }),
                },
            ))
        })
        .await;
        let seen = register_fake_peer(
            &sock,
            "prof_fake",
            Arc::new(|a: &str, _p: &Value| match a {
                "__probeGuardedTarget" => peer_ok(json!({ "exists": false })),
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;
        let r = compat_ipc(
            &sock,
            json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 91, "selector": "#k" }),
        )
        .await;
        let err = r["error"].as_str().unwrap_or("");
        assert!(
            err.contains("Guarded target routing failed: tab 91")
                && err.contains("prof_lead (locked by a protected tab; ownership unverified)"),
            "{r}"
        );
        assert!(!log.lock().unwrap().iter().any(|a| a == "evaluateOnPage"));
        assert_eq!(peer_actions(&seen), vec!["__probeGuardedTarget"]);
        h.close();
        task.abort();
    }

    // 2. A malformed and 3. a contradictory (doubled) peer answer are both invalid.
    for (label, leader_owns, answer, expect) in [
        (
            "malformed",
            true,
            json!({ "exists": "yes" }),
            "Cannot verify unique tabId 91",
        ),
        (
            "doubled",
            false,
            json!({ "exists": true, "indeterminate": true, "reason": "busy" }),
            "Guarded target routing failed: tab 91",
        ),
    ] {
        let tmp = TempDir::new().unwrap();
        let script: ChromeScript = if leader_owns {
            |m| {
                let id = m["id"].clone();
                Some((
                    0,
                    match m["action"].as_str().unwrap_or("") {
                        "hasTab" => json!({ "id": id, "result": { "exists": m["tabId"] == 91 } }),
                        _ => json!({ "id": id, "error": "unexpected" }),
                    },
                ))
            }
        } else {
            |m| {
                let id = m["id"].clone();
                Some((
                    0,
                    match m["action"].as_str().unwrap_or("") {
                        "hasTab" => json!({ "id": id, "result": { "exists": false } }),
                        _ => json!({ "id": id, "error": "unexpected" }),
                    },
                ))
            }
        };
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "bad-answer.sock", script).await;
        let answer_c = answer.clone();
        let seen = register_fake_peer(
            &sock,
            "prof_fake",
            Arc::new(move |a: &str, _p: &Value| match a {
                "__probeGuardedTarget" => peer_ok(answer_c.clone()),
                "extractSecretGuarded" => {
                    peer_ok(json!({ "value": "SyntheticWrongPeerValue", "masked": 1 }))
                }
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;
        let r = compat_ipc(
            &sock,
            json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 91, "selector": "#k" }),
        )
        .await;
        assert_eq!(r["success"], json!(false), "{label}: {r}");
        let err = r["error"].as_str().unwrap_or("");
        assert!(
            err.contains(expect) && err.contains("prof_fake (invalid ownership answer)"),
            "{label}: {err}"
        );
        assert!(
            !peer_actions(&seen)
                .iter()
                .any(|a| a == "extractSecretGuarded"),
            "{label}"
        );
        assert!(
            !log.lock().unwrap().iter().any(|a| a == "evaluateOnPage"),
            "{label}"
        );
        h.close();
        task.abort();
    }

    // 4. A host running its own guarded action answers "indeterminate" without asking Chrome.
    {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "busy.sock", |m| {
            let id = m["id"].clone();
            Some(match m["action"].as_str().unwrap_or("") {
                "preflightSecretTarget" => (
                    0,
                    json!({ "id": id, "result": { "tabId": m["targetTabId"] } }),
                ),
                "evaluateOnPage" => (1500, guarded_eval_reply_for(m, "SyntheticBusyValue")),
                "hasTab" => (0, json!({ "id": id, "result": { "exists": false } })),
                _ => (0, json!({ "id": id, "result": {} })),
            })
        })
        .await;
        let _seen = register_fake_peer(
            &sock,
            "prof_fake",
            Arc::new(|a: &str, _p: &Value| match a {
                "__probeGuardedTarget" => peer_ok(json!({ "exists": true })),
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;
        let sock_c = sock.clone();
        let busy = tokio::spawn(async move {
            compat_ipc(&sock_c, json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 5, "selector": "#k", "profileId": "prof_lead" })).await
        });
        // Wait until the first extraction is inside its guarded page action.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !log.lock().unwrap().iter().any(|a| a == "evaluateOnPage") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "guarded action never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let before = log.lock().unwrap().len();
        let r = compat_ipc(
            &sock,
            json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 91, "selector": "#k" }),
        )
        .await;
        let during: Vec<String> = log.lock().unwrap()[before..].to_vec();
        let err = r["error"].as_str().unwrap_or("");
        assert!(
            err.contains("Cannot verify unique tabId 91")
                && err.contains("prof_lead (a guarded action is in progress)"),
            "{r}"
        );
        assert!(
            !during
                .iter()
                .any(|a| a == "hasTab" || a == "preflightSecretTarget"),
            "{during:?}"
        );
        assert_eq!(busy.await.unwrap()["success"], json!(true));
        h.close();
        task.abort();
    }

    // 5. Two locked profiles that both admit the tab are a collision.
    {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "both-admit.sock", |m| {
            let id = m["id"].clone();
            Some((
                0,
                match m["action"].as_str().unwrap_or("") {
                    "hasTab" => json!({ "id": id, "error": PROTECTED_TAB_LOCK }),
                    "preflightSecretTarget" => {
                        json!({ "id": id, "result": { "tabId": m["targetTabId"] } })
                    }
                    _ => json!({ "id": id, "error": "unexpected" }),
                },
            ))
        })
        .await;
        let _seen = register_fake_peer(
            &sock,
            "prof_fake",
            Arc::new(|a: &str, _p: &Value| match a {
                "__probeGuardedTarget" => peer_ok(json!({ "exists": true })),
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;
        let r = compat_ipc(
            &sock,
            json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 91, "selector": "#k" }),
        )
        .await;
        assert!(
            r["error"]
                .as_str()
                .unwrap_or("")
                .contains("Tab 91 exists in multiple Chrome profiles"),
            "{r}"
        );
        assert!(!log.lock().unwrap().iter().any(|a| a == "evaluateOnPage"));
        h.close();
        task.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn preupgrade_peer_answering_unknown_action_routes_guarded_through_plain_has_tab() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "old-peer.sock", |m| {
        let id = m["id"].clone();
        Some((
            0,
            match m["action"].as_str().unwrap_or("") {
                "hasTab" => json!({ "id": id, "result": { "exists": false } }),
                _ => json!({ "id": id, "error": "unexpected" }),
            },
        ))
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_old",
        Arc::new(|a: &str, p: &Value| match a {
            "__probeGuardedTarget" => (
                0,
                json!({ "success": false, "error": "Unknown action: __probeGuardedTarget" }),
            ),
            "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 71 })),
            "extractSecretGuarded" => {
                peer_ok(json!({ "value": "SyntheticOldPeerValue", "masked": 1 }))
            }
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    let r = compat_ipc(
        &sock,
        json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 71, "selector": "#k" }),
    )
    .await;
    assert_eq!(r["success"], json!(true), "{r}");
    assert_eq!(r["result"]["value"], json!("SyntheticOldPeerValue"));
    assert_eq!(
        peer_actions(&seen),
        vec!["__probeGuardedTarget", "hasTab", "extractSecretGuarded"]
    );
    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_routing_waits_for_every_profile_and_gives_peers_the_forward_margin() {
    let _g = ENV_LOCK.lock().await;
    for late_claim in [false, true] {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "wait-all.sock", |m| {
            let id = m["id"].clone();
            Some((
                0,
                match m["action"].as_str().unwrap_or("") {
                    "hasTab" => json!({ "id": id, "result": { "exists": m["tabId"] == 55 } }),
                    "preflightSecretTarget" => {
                        json!({ "id": id, "result": { "tabId": m["targetTabId"] } })
                    }
                    "evaluateOnPage" => guarded_eval_reply_for(m, "SyntheticWaitAllValue"),
                    _ => json!({ "id": id, "error": "unexpected" }),
                },
            ))
        })
        .await;
        // The other profile answers well after the 800 ms collision grace.
        let seen = register_fake_peer(
            &sock,
            "prof_slow",
            Arc::new(move |a: &str, _p: &Value| match a {
                "__probeGuardedTarget" => (
                    2000,
                    json!({ "success": true, "result": { "exists": late_claim } }),
                ),
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;
        let r = compat_ipc(
            &sock,
            json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 55, "selector": "#k" }),
        )
        .await;
        if late_claim {
            assert_eq!(r["success"], json!(false), "{r}");
            assert!(
                r["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Tab 55 exists in multiple Chrome profiles"),
                "{r}"
            );
        } else {
            assert_eq!(r["success"], json!(true), "{r}");
            assert_eq!(r["result"]["value"], json!("SyntheticWaitAllValue"));
        }
        // The peer starts its own clock on arrival, so it gets the routing wait
        // minus the forward margin and its definitive answer still lands in time.
        let probe_params = seen.lock().unwrap()[0].1.clone();
        assert_eq!(
            probe_params["timeoutMs"],
            json!(
                chrome_controller::chrome_wait::ROUTING_PROBE_WAIT_MS
                    - chrome_controller::chrome_wait::PEER_FORWARD_MARGIN_MS
            )
        );
        h.close();
        task.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_clients_cannot_send_the_guarded_ownership_probe_even_with_a_profile_id() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "probe-refused.sock", |m| {
        Some((
            0,
            json!({ "id": m["id"].clone(), "error": PROTECTED_TAB_LOCK }),
        ))
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_fake",
        Arc::new(|_a: &str, _p: &Value| peer_ok(json!({ "exists": true }))),
    )
    .await;
    for payload in [
        json!({ "id": 1, "action": "__probeGuardedTarget", "tabId": 81 }),
        json!({ "id": 2, "action": "__probeGuardedTarget", "tabId": 81, "profileId": "prof_fake" }),
        json!({ "id": 3, "action": "__probeGuardedTarget", "tabId": 81, "profileId": "prof_lead" }),
    ] {
        let r = compat_ipc(&sock, payload.clone()).await;
        assert_eq!(r["success"], json!(false), "{payload}");
        assert!(
            r["error"].as_str().unwrap_or("").contains("Unknown action"),
            "{r}"
        );
    }
    assert!(
        peer_actions(&seen).is_empty(),
        "the refused probe reached the peer"
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "the refused probe reached Chrome"
    );
    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn batch_routes_tab_and_create_items_in_one_phase_and_forwards_one_batch() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "batch-one-phase.sock", |m| {
        let id = m["id"].clone();
        Some((0, match m["action"].as_str().unwrap_or("") {
            "hasTab" => json!({ "id": id, "result": { "exists": false } }),
            "getProfileSummary" => json!({ "id": id, "result": { "windowCount": 1, "hasFocusedWindow": false, "tabCount": 1 } }),
            _ => json!({ "id": id, "error": "unexpected" }),
        }))
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_focused",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 51 })),
            "getProfileSummary" => {
                peer_ok(json!({ "windowCount": 1, "hasFocusedWindow": true, "tabCount": 2 }))
            }
            "batch" => {
                let items = p["actions"].as_array().cloned().unwrap_or_default();
                let results: Vec<Value> = items
                    .iter()
                    .enumerate()
                    .map(|(i, it)| json!({ "index": i, "action": it["action"], "success": true }))
                    .collect();
                peer_ok(json!({ "mode": "parallel", "success": true, "results": results }))
            }
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    let r = compat_ipc(
        &sock,
        json!({ "id": 1, "action": "batch", "actions": [
            { "action": "clickSelector", "tabId": 51, "selector": "#go" },
            { "action": "createTab", "url": "https://batch.test" }
        ] }),
    )
    .await;
    assert_eq!(r["success"], json!(true), "{r}");
    assert_eq!(r["result"]["success"], json!(true), "{r}");
    let peer = peer_actions(&seen);
    assert_eq!(peer.iter().filter(|a| *a == "batch").count(), 1, "{peer:?}");
    assert_eq!(
        peer.iter().filter(|a| *a == "getProfileSummary").count(),
        1,
        "{peer:?}"
    );
    assert!(
        !peer
            .iter()
            .any(|a| a == "clickSelector" || a == "createTab"),
        "{peer:?}"
    );
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "getProfileSummary")
            .count(),
        1
    );
    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_routing_reports_qualified_success_and_a_clean_zero_owner_failure() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "qualified.sock", |m| {
        let id = m["id"].clone();
        Some((
            0,
            match m["action"].as_str().unwrap_or("") {
                "hasTab" => json!({ "id": id, "result": { "exists": m["tabId"] == 41 } }),
                "preflightSecretTarget" => {
                    json!({ "id": id, "result": { "tabId": m["targetTabId"] } })
                }
                "evaluateOnPage" => guarded_eval_reply_for(m, "SyntheticQualifiedValue"),
                _ => json!({ "id": id, "error": "unexpected" }),
            },
        ))
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_locked",
        Arc::new(|a: &str, p: &Value| match a {
            "__probeGuardedTarget" if p["tabId"] == 41 => peer_ok(json!({
                "exists": false, "indeterminate": true,
                "reason": "locked by a protected tab; ownership unverified"
            })),
            "__probeGuardedTarget" => peer_ok(json!({ "exists": false })),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;

    let refused = compat_ipc(
        &sock,
        json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 41, "selector": "#k" }),
    )
    .await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap_or("")
            .contains("Cannot verify unique tabId 41"),
        "{refused}"
    );
    let qualified = compat_ipc(&sock, json!({ "id": 2, "action": "extractSecretGuarded", "tabId": 41, "selector": "#k", "profileId": "prof_lead" })).await;
    assert_eq!(qualified["success"], json!(true), "{qualified}");
    assert_eq!(
        qualified["result"]["value"],
        json!("SyntheticQualifiedValue")
    );
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "evaluateOnPage")
            .count(),
        1,
        "the page action ran exactly once, for the qualified request"
    );

    let before = log.lock().unwrap().len();
    let missing = compat_ipc(&sock, json!({ "id": 3, "action": "injectSecretGuarded", "tabId": 77, "selector": "#k", "value": "SyntheticNeverSent" })).await;
    let err = missing["error"].as_str().unwrap_or("");
    assert_eq!(
        err,
        "Guarded target routing failed: tab 77 was not found in any connected Chrome profile that answered; pass profileId explicitly; no secret operation started"
    );
    assert!(!err.contains("admission") && !err.contains("SyntheticNeverSent"));
    let after: Vec<String> = log.lock().unwrap()[before..].to_vec();
    assert_eq!(
        after,
        vec!["hasTab"],
        "only the ownership probe reached Chrome"
    );
    assert!(!peer_actions(&seen)
        .iter()
        .any(|a| a == "injectSecretGuarded"));
    h.close();
    task.abort();
}

/// A sequential batch split across profiles has one time budget for all its items.
/// An item whose longest wait no longer fits is reported as not started; it is
/// never sent and then abandoned while Chrome may still be running it, and the
/// batch answers inside the client's wait.
#[cfg(unix)]
#[tokio::test]
async fn split_sequential_batch_never_starts_an_item_that_cannot_finish_in_its_budget() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "split-batch.sock", |m| {
        let id = m["id"].clone();
        match m["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": m["tabId"] == 10 } }),
            )),
            "clickSelector" => Some((10_500, json!({ "id": id, "result": { "success": true } }))),
            _ => Some((0, json!({ "id": id, "error": "unexpected" }))),
        }
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_peer",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 20 })),
            "clickSelector" => (
                10_500,
                json!({ "success": true, "result": { "success": true } }),
            ),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    let batch = json!({ "id": 1, "action": "batch", "mode": "sequential", "stopOnError": false, "actions": [
        { "action": "clickSelector", "tabId": 10, "selector": "#a" },
        { "action": "clickSelector", "tabId": 20, "selector": "#b" },
        { "action": "clickSelector", "tabId": 10, "selector": "#c" },
        { "action": "clickSelector", "tabId": 10, "selector": "#d" }
    ] });
    // Wait exactly as long as a real client would for this request.
    let client_wait =
        chrome_controller::chrome_wait::ipc_client_timeout_ms("batch", batch.as_object().unwrap());
    let r = Value::Object(
        send_ipc_request_with_config(&sock, &batch, client_wait, compat_client_cfg(), None)
            .await
            .expect("the host must answer inside the client's wait"),
    );
    assert_eq!(r["success"], json!(true), "{r}");
    assert_eq!(r["result"]["success"], json!(false), "{r}");
    let results = r["result"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(results.len(), 4, "{r}");
    assert_eq!(results[0]["success"], json!(true), "{}", results[0]);
    assert_eq!(results[1]["success"], json!(true), "{}", results[1]);
    // Over 21 s of the 35 s budget are spent: a fresh 15 s Chrome wait no longer fits.
    for late in &results[2..] {
        assert_eq!(late["success"], json!(false), "{late}");
        assert!(
            late["error"]
                .as_str()
                .unwrap_or("")
                .starts_with("Not started:"),
            "{late}"
        );
    }
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "clickSelector")
            .count(),
        1,
        "an item that did not fit was still sent to Chrome"
    );
    assert_eq!(
        peer_actions(&seen)
            .iter()
            .filter(|a| *a == "clickSelector")
            .count(),
        1
    );
    h.close();
    task.abort();
}

/// Forwarded and unresolved items are admitted against the forward wait, and a
/// cached routing error still wins over "Not started". A batch-level
/// `requestTimeoutMs` shrinks the budget so the boundary is reached in well under
/// a second: 15 s routing + 1 ms + 1 s margin = 16.001 s; after the first item
/// (its own 2 s wait, answered at once) almost 16 s are left, enough for a fresh
/// local wait (15 s) but not for a forward wait (16 s).
#[cfg(unix)]
#[tokio::test]
async fn split_batch_admits_forwarded_and_unresolved_items_against_the_forward_wait() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "tight.sock", |m| {
        let id = m["id"].clone();
        match m["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": m["tabId"] == 10 } }),
            )),
            "clickSelector" => Some((20, json!({ "id": id, "result": { "success": true } }))),
            "queryTabs" => Some((0, json!({ "id": id, "result": [] }))),
            _ => Some((0, json!({ "id": id, "error": "unexpected" }))),
        }
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_peer",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 20 })),
            "clickSelector" => peer_ok(json!({ "success": true })),
            "queryTabs" => peer_ok(json!([])),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    let batch = json!({ "id": 1, "action": "batch", "mode": "sequential", "stopOnError": false,
        "requestTimeoutMs": 1, "actions": [
        { "action": "clickSelector", "tabId": 10, "selector": "#a", "requestTimeoutMs": 2000 },
        { "action": "clickSelector", "tabId": 20, "selector": "#b" },
        { "action": "queryTabs", "queryInfo": {} },
        { "action": "clickSelector", "tabId": 99, "selector": "#gone" },
        { "action": "clickSelector", "tabId": 10, "selector": "#local" }
    ] });
    let client_wait =
        chrome_controller::chrome_wait::ipc_client_timeout_ms("batch", batch.as_object().unwrap());
    let r = Value::Object(
        send_ipc_request_with_config(&sock, &batch, client_wait, compat_client_cfg(), None)
            .await
            .expect("the host must answer inside the client's wait"),
    );
    let results = r["result"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(results.len(), 5, "{r}");
    assert_eq!(results[0]["success"], json!(true), "{}", results[0]);
    for late in &results[1..3] {
        let err = late["error"].as_str().unwrap_or("");
        assert!(
            err.starts_with("Not started: this item may need 16000 ms"),
            "{late}"
        );
    }
    assert!(
        results[3]["error"]
            .as_str()
            .unwrap_or("")
            .contains("No tab with id: 99"),
        "a cached routing error wins over Not started: {}",
        results[3]
    );
    // A local item still fits where a forwarded one does not.
    assert_eq!(results[4]["success"], json!(true), "{}", results[4]);
    let peer = peer_actions(&seen);
    assert!(
        !peer
            .iter()
            .any(|a| a == "clickSelector" || a == "queryTabs"),
        "{peer:?}"
    );
    assert!(!log.lock().unwrap().iter().any(|a| a == "queryTabs"));
    h.close();
    task.abort();
}

/// Parallel items start together once routing is done; each starts only if its
/// longest wait fits what routing left of the budget. Routing takes 3 s of a
/// 16.001 s budget, so about 13 s are left: a local item with its own 5 s wait
/// starts and succeeds, while an ordinary local item (15 s), a forwarded one and an
/// unresolved broadcast (16 s each) are not started; a cached routing error still
/// wins. The batch answers inside the client's wait.
#[cfg(unix)]
#[tokio::test]
async fn parallel_split_batch_starts_only_items_that_fit_after_routing() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "parallel-fit.sock", |m| {
        let id = m["id"].clone();
        match m["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                3_000,
                json!({ "id": id, "result": { "exists": m["tabId"] == 10 } }),
            )),
            "clickSelector" if m["selector"] == "#fast" => {
                Some((0, json!({ "id": id, "result": { "success": true } })))
            }
            "clickSelector" => Some((14_500, json!({ "id": id, "result": { "success": true } }))),
            _ => Some((0, json!({ "id": id, "error": "unexpected" }))),
        }
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_peer",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 20 })),
            "clickSelector" => (
                14_000,
                json!({ "success": true, "result": { "success": true } }),
            ),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    let batch = json!({ "id": 1, "action": "batch", "mode": "parallel", "requestTimeoutMs": 1, "actions": [
        { "action": "clickSelector", "tabId": 10, "selector": "#a" },
        { "action": "clickSelector", "tabId": 20, "selector": "#b" },
        { "action": "clickSelector", "tabId": 10, "selector": "#fast", "requestTimeoutMs": 5000 },
        { "action": "queryTabs", "queryInfo": {} },
        { "action": "clickSelector", "tabId": 99, "selector": "#gone" }
    ] });
    let client_wait =
        chrome_controller::chrome_wait::ipc_client_timeout_ms("batch", batch.as_object().unwrap());
    let r = Value::Object(
        send_ipc_request_with_config(&sock, &batch, client_wait, compat_client_cfg(), None)
            .await
            .expect("the host must answer inside the client's wait"),
    );
    let results = r["result"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(results.len(), 5, "{r}");
    for (i, need) in [(0usize, 15_000u64), (1, 16_000), (3, 16_000)] {
        let err = results[i]["error"].as_str().unwrap_or("");
        assert!(
            err.starts_with(&format!("Not started: this item may need {need} ms")),
            "item {i}: {}",
            results[i]
        );
    }
    assert_eq!(
        results[2]["success"],
        json!(true),
        "a fitting item starts: {}",
        results[2]
    );
    assert!(
        results[4]["error"]
            .as_str()
            .unwrap_or("")
            .contains("No tab with id: 99"),
        "a cached routing error wins: {}",
        results[4]
    );
    let clicks: Vec<String> = log.lock().unwrap().clone();
    assert_eq!(
        clicks.iter().filter(|a| *a == "clickSelector").count(),
        1,
        "{clicks:?}"
    );
    assert!(!clicks.iter().any(|a| a == "queryTabs"), "{clicks:?}");
    let peer = peer_actions(&seen);
    assert!(
        !peer
            .iter()
            .any(|a| a == "clickSelector" || a == "queryTabs"),
        "{peer:?}"
    );
    h.close();
    task.abort();
}

/// A raw compat peer connection: registers `profile_id` with `pid` and hands back
/// its first answer line, a reader for later lines, and its writer.
async fn raw_peer(
    sock: &Path,
    profile_id: &str,
    pid: u64,
) -> (
    String,
    tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    tokio::net::unix::OwnedWriteHalf,
) {
    use tokio::io::AsyncBufReadExt;
    let stream = tokio::net::UnixStream::connect(sock).await.unwrap();
    let (r, mut w) = stream.into_split();
    w.write_all(
        format!(
            "{}\n",
            json!({ "action": "__registerPeer", "profileId": profile_id, "pid": pid })
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut lines = tokio::io::BufReader::new(r).lines();
    let first = lines.next_line().await.unwrap().unwrap_or_default();
    (first, lines, w)
}

fn topology_peers(handle: &NativeHostHandle) -> Vec<(String, u64)> {
    handle.host_topology_snapshot()["profiles"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|p| p["role"] == "peer")
        .map(|p| {
            (
                p["profileId"].as_str().unwrap_or("").to_string(),
                p["pid"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

async fn wait_for_peers(handle: &NativeHostHandle, expected: &[(&str, u64)]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut peers = topology_peers(handle);
        peers.sort();
        let mut want: Vec<(String, u64)> =
            expected.iter().map(|(p, n)| (p.to_string(), *n)).collect();
        want.sort();
        if peers == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "peers {peers:?}, expected {want:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// One profile id, one connection: a peer may not take the leader's id, a newer
/// registration replaces an older one, the leader's `hello` closes a peer whose id
/// it takes, and `peerUpdate` follows the same rules.
#[cfg(unix)]
#[tokio::test]
async fn peer_registration_and_updates_keep_one_connection_per_profile() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("registration.sock");
    let (h, mut l_in, _l_out) = spawn_compat_host_locked(
        &sock,
        &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
    )
    .await;
    write_native_frame(
        &mut l_in,
        &json!({ "action": "hello", "profileId": "prof_lead" }),
    )
    .await;
    wait_for_peers(&h, &[]).await;

    // The leader's own id is refused.
    let (first, _r, _w) = raw_peer(&sock, "prof_lead", 11).await;
    assert!(
        first.contains("peerRejected") && first.contains("conflicts with leader"),
        "{first}"
    );
    wait_for_peers(&h, &[]).await;

    // A newer registration replaces the older connection.
    let (first, mut old_lines, _old_w) = raw_peer(&sock, "prof_a", 21).await;
    assert!(first.contains("peerRegistered"), "{first}");
    let (first, _new_lines, _new_w) = raw_peer(&sock, "prof_a", 22).await;
    assert!(first.contains("peerRegistered"), "{first}");
    wait_for_peers(&h, &[("prof_a", 22)]).await;
    let closed = tokio::time::timeout(Duration::from_secs(5), old_lines.next_line()).await;
    assert!(
        matches!(closed, Ok(Ok(None)) | Ok(Err(_))),
        "the replaced connection was not closed: {closed:?}"
    );

    // peerUpdate to an id another peer holds replaces that peer; to the leader's id, it is refused.
    let (first, _b_lines, mut b_w) = raw_peer(&sock, "prof_b", 31).await;
    assert!(first.contains("peerRegistered"), "{first}");
    wait_for_peers(&h, &[("prof_a", 22), ("prof_b", 31)]).await;
    b_w.write_all(
        format!(
            "{}\n",
            json!({ "type": "peerUpdate", "profileId": "prof_a" })
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    wait_for_peers(&h, &[("prof_a", 31)]).await;
    let (first, mut c_lines, mut c_w) = raw_peer(&sock, "prof_c", 41).await;
    assert!(first.contains("peerRegistered"), "{first}");
    c_w.write_all(
        format!(
            "{}\n",
            json!({ "type": "peerUpdate", "profileId": "prof_lead" })
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let rejected = tokio::time::timeout(Duration::from_secs(5), c_lines.next_line()).await;
    assert!(
        matches!(&rejected, Ok(Ok(Some(line))) if line.contains("peerRejected")),
        "{rejected:?}"
    );
    wait_for_peers(&h, &[("prof_a", 31)]).await;

    // The leader taking a peer's id closes that peer, and later registrations with it are refused.
    write_native_frame(
        &mut l_in,
        &json!({ "action": "hello", "profileId": "prof_a" }),
    )
    .await;
    wait_for_peers(&h, &[]).await;
    let (first, _r2, _w2) = raw_peer(&sock, "prof_a", 51).await;
    assert!(first.contains("peerRejected"), "{first}");
    assert_eq!(h.host_topology_snapshot()["profileId"], json!("prof_a"));
    h.close();
}

// ── Adversarial audit regression tests ────────────────────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn strict_mode_rejects_unsigned_and_forged_peer_registration_and_allows_signed_peer() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let pqc_dir = tmp.path().join("pqc");
    let sock = tmp.path().join("strict-peer-auth.sock");
    let _store = ensure_provisioned_pqc_store(Some(&pqc_dir)).unwrap();

    let (l_in, mut l_in_tx) = tokio::io::duplex(256 * 1024);
    let (l_out_rx, l_out) = tokio::io::duplex(256 * 1024);
    let (p_in, mut p_in_tx) = tokio::io::duplex(256 * 1024);
    let (p_out_rx, p_out) = tokio::io::duplex(256 * 1024);

    let (leader_h, client_cfg, peer_h) = {
        reset_accepted_manifest_seq_cache_for_tests();
        let _env = EnvReset::set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", Some("cnsa2-strict")),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_dir.to_str().unwrap())),
        ]);
        let leader = start_native_host_with_stdio(
            Some(sock.clone()),
            Some(pqc_dir.clone()),
            &[],
            l_in,
            l_out,
        );
        leader.ready().await.unwrap();
        let cfg = load_pqc_client_config(Some(&pqc_dir)).unwrap();
        let peer = start_native_host_with_stdio(
            Some(sock.clone()),
            Some(pqc_dir.clone()),
            &[],
            p_in,
            p_out,
        );
        peer.ready().await.unwrap();
        (leader, cfg, peer)
    };

    write_native_frame(
        &mut l_in_tx,
        &json!({ "action": "hello", "profileId": "strict_lead" }),
    )
    .await;
    write_native_frame(
        &mut p_in_tx,
        &json!({ "action": "hello", "profileId": "strict_peer" }),
    )
    .await;
    wait_for_peer_connected(&leader_h, "strict_peer").await;

    let forged_kp = HybridSigningKeypair::generate().unwrap();
    let wrong_sig = forged_kp
        .sign(b"chrome-controller-peer-register-v1", &[0u8; 48])
        .unwrap();
    let client_kp_sig = client_cfg
        .client_auth_kp
        .as_ref()
        .unwrap()
        .sign(b"chrome-controller-peer-register-v1", &[0u8; 48])
        .unwrap();

    for (label, extra_sig) in [
        ("unsigned", None),
        (
            "forged-random-key",
            Some(serde_json::to_value(&wrong_sig).unwrap()),
        ),
        (
            "client-key-instead-of-server",
            Some(serde_json::to_value(&client_kp_sig).unwrap()),
        ),
    ] {
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut br = BufReader::new(r).lines();

        let mut sess = PqcIpcClientSession::new(client_cfg.clone(), None).unwrap();
        let hello = sess.start_handshake().unwrap();
        let mut hb = serde_json::to_vec(&hello).unwrap();
        hb.push(b'\n');
        w.write_all(&hb).await.unwrap();
        w.flush().await.unwrap();

        let sh_line = br.next_line().await.unwrap().unwrap();
        let sh_val: Value = serde_json::from_str(&sh_line).unwrap();
        let finish = sess.process_server_hello(&sh_val).unwrap();
        let mut fb = serde_json::to_vec(&finish).unwrap();
        fb.push(b'\n');

        let mut reg = json!({
            "action": "__registerPeer",
            "profileId": format!("attacker_{label}"),
            "pid": 9999,
        });
        if let Some(sig_val) = extra_sig {
            reg["peerAuthSignature"] = sig_val;
        }
        let reg_line = sess.encrypt_outgoing_frame_line(&reg).unwrap();
        w.write_all(&fb).await.unwrap();
        w.write_all(&reg_line).await.unwrap();
        w.flush().await.unwrap();

        let resp_line = br.next_line().await.unwrap().unwrap();
        let resp_raw: Value = serde_json::from_str(&resp_line).unwrap();
        let resp = sess.decrypt_incoming_frame(&resp_raw).unwrap();
        assert_eq!(resp["type"], json!("peerRejected"), "{label}: {resp:?}");
        let eof = tokio::time::timeout(Duration::from_secs(2), br.next_line()).await;
        assert!(
            matches!(eof, Ok(Ok(None)) | Ok(Err(_))),
            "{label}: leader must close rejected connection, got {eof:?}"
        );
    }

    // Legitimate peer remained intact and attacker never entered topology
    let peers = topology_peers(&leader_h);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].0, "strict_peer");

    drop((l_in_tx, l_out_rx, p_in_tx, p_out_rx));
    peer_h.close();
    leader_h.close();
}

#[cfg(unix)]
#[tokio::test]
async fn register_peer_rejected_after_ordinary_request_and_max_peers_enforced() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "peer-gates.sock", |m| {
        Some((0, json!({ "id": m["id"], "result": [] })))
    })
    .await;

    // 1. Ordinary request first -> __registerPeer must be rejected and connection closed.
    let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    w.write_all(b"{\"id\":1,\"action\":\"hostPing\"}\n")
        .await
        .unwrap();
    let pong = lines.next_line().await.unwrap().unwrap();
    assert!(pong.contains("\"pong\":true"), "{pong}");
    w.write_all(
        format!(
            "{}\n",
            json!({ "action": "__registerPeer", "profileId": "late_peer", "pid": 555 })
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let rej = lines.next_line().await.unwrap().unwrap();
    assert!(rej.contains("peerRejected"), "{rej}");
    let closed = tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await;
    assert!(matches!(closed, Ok(Ok(None)) | Ok(Err(_))), "{closed:?}");

    // 2. Register 32 distinct peers -> OK; 33rd -> rejected; re-registering existing peer -> OK.
    let mut kept = Vec::new();
    for i in 0..32 {
        let (first, lr, lw) = raw_peer(&sock, &format!("p_{i}"), 1000 + i as u64).await;
        assert!(first.contains("peerRegistered"), "peer {i}: {first}");
        kept.push((lr, lw));
    }
    let (overflow, _or, _ow) = raw_peer(&sock, "p_overflow", 2000).await;
    assert!(
        overflow.contains("peerRejected") && overflow.contains("Maximum peer limit"),
        "{overflow}"
    );
    let (replace_ok, _rr, _rw) = raw_peer(&sock, "p_0", 3000).await;
    assert!(replace_ok.contains("peerRegistered"), "{replace_ok}");

    drop(kept);
    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn stale_peer_update_cannot_evict_replacement_peer() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "stale-update.sock", |m| {
        Some((0, json!({ "id": m["id"], "result": [] })))
    })
    .await;

    let (first1, mut old_lines, mut old_w) = raw_peer(&sock, "prof_x", 101).await;
    assert!(first1.contains("peerRegistered"));
    let (first2, _new_lines, _new_w) = raw_peer(&sock, "prof_x", 202).await;
    assert!(first2.contains("peerRegistered"));
    wait_for_peers(&h, &[("prof_x", 202)]).await;

    // Even if a peerUpdate races from the evicted connection, replacement pid 202 must survive.
    let _ = old_w
        .write_all(
            format!(
                "{}\n",
                json!({ "type": "peerUpdate", "profileId": "prof_x" })
            )
            .as_bytes(),
        )
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), old_lines.next_line()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(topology_peers(&h), vec![("prof_x".to_string(), 202)]);

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn permanent_peer_rejection_stops_reconnect_storm_and_recovers_on_rename() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);

    // 1. Initial permanent rejection fails ready() and does not retry.
    let fake_sock2 = tmp.path().join("storm2.sock");
    let listener2 = tokio::net::UnixListener::bind(&fake_sock2).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_sock2, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let count2 = Arc::new(AtomicU64::new(0));
    let count2_c = Arc::clone(&count2);
    let server2 = tokio::spawn(async move {
        while let Ok((s, _)) = listener2.accept().await {
            let count2_c = Arc::clone(&count2_c);
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                        if msg["action"] == "__registerPeer" {
                            count2_c.fetch_add(1, Ordering::Relaxed);
                            let _ = w
                                .write_all(
                                    b"{\"type\":\"peerRejected\",\"success\":false,\"error\":\"Peer profileId conflicts with leader profileId\"}\n",
                                )
                                .await;
                        }
                    }
                }
            });
        }
    });
    let (p_in2, _p_in2_tx) = tokio::io::duplex(64 * 1024);
    let (_p_out2_rx, p_out2) = tokio::io::duplex(64 * 1024);
    let storm_peer = start_native_host_with_stdio(
        Some(fake_sock2),
        Some(empty_pqc.clone()),
        &[],
        p_in2,
        p_out2,
    );
    let res = storm_peer.ready().await;
    assert!(res.is_err(), "permanent rejection must fail ready()");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        count2.load(Ordering::Relaxed),
        1,
        "permanently rejected peer must not retry"
    );

    // 2. Post-registration peerRejected frame halts reconnection until profileId changes via hello.
    let fake_sock3 = tmp.path().join("storm3.sock");
    let listener3 = tokio::net::UnixListener::bind(&fake_sock3).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_sock3, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let count3 = Arc::new(AtomicU64::new(0));
    let count3_c = Arc::clone(&count3);
    let server3 = tokio::spawn(async move {
        while let Ok((s, _)) = listener3.accept().await {
            let count3_c = Arc::clone(&count3_c);
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                        if msg["action"] == "__registerPeer" {
                            let n = count3_c.fetch_add(1, Ordering::Relaxed) + 1;
                            if n == 1 {
                                let _ = w
                                    .write_all(
                                        b"{\"type\":\"peerRegistered\",\"profileId\":\"p3\",\"leaderProfileId\":\"lead\"}\n",
                                    )
                                    .await;
                                tokio::time::sleep(Duration::from_millis(40)).await;
                                let _ = w
                                    .write_all(
                                        b"{\"type\":\"peerRejected\",\"success\":false,\"error\":\"Peer profileId conflicts with leader profileId\"}\n",
                                    )
                                    .await;
                                return;
                            }
                            let _ = w
                                .write_all(
                                    b"{\"type\":\"peerRegistered\",\"profileId\":\"p3\",\"leaderProfileId\":\"lead\"}\n",
                                )
                                .await;
                            while let Ok(Some(_)) = lines.next_line().await {}
                        }
                    }
                }
            });
        }
    });
    let (p_in3, mut p_in3_tx) = tokio::io::duplex(64 * 1024);
    let (_p_out3_rx, p_out3) = tokio::io::duplex(64 * 1024);
    let peer3 = start_native_host_with_stdio(Some(fake_sock3), Some(empty_pqc), &[], p_in3, p_out3);
    peer3.ready().await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        count3.load(Ordering::Relaxed),
        1,
        "peer receiving peerRejected must stop automatic re-election storm"
    );

    write_native_frame(
        &mut p_in3_tx,
        &json!({ "action": "hello", "profileId": "prof_fixed" }),
    )
    .await;
    let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while count3.load(Ordering::Relaxed) < 2 {
        assert!(
            tokio::time::Instant::now() < recover_deadline,
            "peer did not reconnect after profileId changed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    peer3.close();
    storm_peer.close();
    server2.abort();
    server3.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_extraction_rejects_missing_or_wrong_guard_nonce() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "nonce.sock", |m| {
        let id = m["id"].clone();
        match (
            m["action"].as_str().unwrap_or(""),
            m.get("tabId")
                .or_else(|| m.get("targetTabId"))
                .and_then(Value::as_u64),
        ) {
            ("preflightSecretTarget", Some(tid)) => {
                Some((0, json!({ "id": id, "result": { "tabId": tid } })))
            }
            ("evaluateOnPage", Some(10)) => Some((
                0,
                json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": {
                                "secret": "ForgedMissingNonce#1",
                                "guard": { "guarded": true, "masked": 1, "residual": 0 }
                            }
                        }
                    }
                }),
            )),
            ("evaluateOnPage", Some(20)) => Some((
                0,
                json!({
                    "id": id,
                    "result": {
                        "result": {
                            "value": {
                                "secret": "ForgedWrongNonce#2",
                                "guard": {
                                    "guarded": true,
                                    "masked": 1,
                                    "residual": 0,
                                    "guardNonce": "00000000000000000000000000000000"
                                }
                            }
                        }
                    }
                }),
            )),
            ("removeTab", _) => Some((0, json!({ "id": id, "result": { "removed": true } }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    })
    .await;

    for (req_id, tab_id, secret) in [
        (1, 10, "ForgedMissingNonce#1"),
        (2, 20, "ForgedWrongNonce#2"),
    ] {
        let before_rm = log
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "removeTab")
            .count();
        let r = compat_ipc(
            &sock,
            json!({ "id": req_id, "action": "extractSecretGuarded", "tabId": tab_id, "selector": "#s" }),
        )
        .await;
        assert_eq!(r["success"], json!(false), "{r}");
        let dumped = serde_json::to_string(&r).unwrap();
        assert!(!dumped.contains(secret), "secret leaked: {dumped}");
        let after_rm = log
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == "removeTab")
            .count();
        assert_eq!(
            after_rm,
            before_rm + 1,
            "failed nonce verification on tab {tab_id} must close source tab"
        );
    }

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn leader_redacts_cross_profile_secrets_and_propagates_peer_lock_quarantine() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let _env = EnvReset::set(&[
        (
            "CHROME_CONTROLLER_IPC_POLICY",
            Some("compatibility-local-unix"),
        ),
        (
            "CHROME_CONTROLLER_PQC_DIR",
            Some(empty_pqc.to_str().unwrap()),
        ),
    ]);
    let sock = tmp.path().join("cross-redact.sock");
    let (leader_h, l_in, l_out, peer_h, p_in, p_out) =
        start_compat_two_profile_mesh(&sock, "prof_lead", "prof_peer").await;

    let (l_task, _l_log) = spawn_delayed_mock_chrome_responder(l_out, l_in, |msg| {
        let id = msg["id"].clone();
        match msg["action"].as_str().unwrap_or("") {
            "hasTab" => Some((
                0,
                json!({ "id": id, "result": { "exists": msg["tabId"] == 10 } }),
            )),
            "preflightSecretTarget" => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            "evaluateOnPage" => {
                if msg.get("sensitive") == Some(&json!(true)) {
                    Some((0, guarded_eval_reply_for(msg, "LeaderOnlySecret#11")))
                } else {
                    Some((
                        0,
                        json!({
                            "id": id,
                            "result": { "echo": "PeerOnlySecret#22 and PeerInjectedCross#33" }
                        }),
                    ))
                }
            }
            "queryTabs" => Some((0, json!({ "id": id, "result": [{ "id": 10 }] }))),
            _ => Some((0, json!({ "id": id, "result": { "success": true } }))),
        }
    });
    let (p_task, _p_log) = spawn_delayed_mock_chrome_responder(p_out, p_in, |msg| {
        let id = msg["id"].clone();
        match (
            msg["action"].as_str().unwrap_or(""),
            msg.get("tabId").and_then(Value::as_u64),
        ) {
            ("hasTab", Some(tid)) => Some((
                0,
                json!({ "id": id, "result": { "exists": tid == 20 || tid == 30 } }),
            )),
            ("preflightSecretTarget", _) => Some((
                0,
                json!({ "id": id, "result": { "tabId": msg["targetTabId"] } }),
            )),
            ("evaluateOnPage", Some(20)) => {
                if msg.get("sensitive") == Some(&json!(true)) {
                    let expr = msg["expression"].as_str().unwrap_or("");
                    if expr.contains("guardNonce") {
                        Some((0, guarded_eval_reply_for(msg, "PeerOnlySecret#22")))
                    } else {
                        Some((
                            0,
                            json!({ "id": id, "result": { "result": { "value": { "injected": true } } } }),
                        ))
                    }
                } else {
                    Some((
                        0,
                        json!({
                            "id": id,
                            "result": { "echo": "leaked LeaderOnlySecret#11" }
                        }),
                    ))
                }
            }
            ("evaluateOnPage", Some(30)) => Some((0, json!({ "id": id, "error": "boom" }))),
            ("removeTab", Some(30)) => Some((0, json!({ "id": id, "error": "cannot close" }))),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    });

    // 1. Extract on leader -> peer output containing leader secret must be redacted by leader.
    let l_ext = compat_ipc(
        &sock,
        json!({ "id": 1, "action": "extractSecretGuarded", "tabId": 10, "selector": "#s" }),
    )
    .await;
    assert_eq!(l_ext["result"]["value"], json!("LeaderOnlySecret#11"));
    let p_echo = compat_ipc(
        &sock,
        json!({ "id": 2, "action": "evaluateOnPage", "tabId": 20, "expression": "1" }),
    )
    .await;
    let p_dump = serde_json::to_string(&p_echo).unwrap();
    assert!(!p_dump.contains("LeaderOnlySecret#11"), "{p_dump}");
    assert!(p_dump.contains("[SECURE_CLIPBOARD_REDACTED]"), "{p_dump}");

    // 2. Extract and inject on peer -> leader output containing peer secrets must be redacted by leader.
    let p_ext = compat_ipc(
        &sock,
        json!({ "id": 3, "action": "extractSecretGuarded", "tabId": 20, "selector": "#s" }),
    )
    .await;
    assert_eq!(p_ext["result"]["value"], json!("PeerOnlySecret#22"));
    let p_inj = compat_ipc(
        &sock,
        json!({
            "id": 4,
            "action": "injectSecretGuarded",
            "tabId": 20,
            "selector": "#pw",
            "value": "PeerInjectedCross#33"
        }),
    )
    .await;
    assert_eq!(p_inj["success"], json!(true), "{p_inj}");
    let l_echo = compat_ipc(
        &sock,
        json!({ "id": 5, "action": "evaluateOnPage", "tabId": 10, "expression": "1" }),
    )
    .await;
    let l_dump = serde_json::to_string(&l_echo).unwrap();
    assert!(!l_dump.contains("PeerOnlySecret#22"), "{l_dump}");
    assert!(!l_dump.contains("PeerInjectedCross#33"), "{l_dump}");

    // 3. Quarantine on peer propagates to leader hostPing (scalar-only) and hostStatus (per-profile),
    //    and fan-out actions fail closed instead of dropping the quarantine error.
    let q_res = compat_ipc(
        &sock,
        json!({ "id": 6, "action": "extractSecretGuarded", "tabId": 30, "selector": "#s" }),
    )
    .await;
    assert_eq!(q_res["success"], json!(false));
    assert!(q_res["error"]
        .as_str()
        .unwrap_or("")
        .contains("quarantined"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let ping = leader_h.liveness_snapshot();
        if ping["anyBrowserOutputQuarantined"] == json!(true) {
            assert_eq!(ping["browserOutputQuarantined"], json!(false));
            for (k, v) in ping.as_object().unwrap() {
                assert!(
                    !v.is_array() && !v.is_object(),
                    "hostPing key {k} must stay scalar, got {v}"
                );
            }
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "peer quarantine did not propagate: {ping}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let status = compat_ipc(&sock, json!({ "id": 7, "action": "hostStatus" })).await;
    assert_eq!(status["result"]["anyBrowserOutputQuarantined"], json!(true));
    let peer_entry = status["result"]["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["profileId"] == "prof_peer")
        .unwrap();
    assert_eq!(peer_entry["browserOutputQuarantined"], json!(true));

    for (req_id, act) in [
        (8, "queryTabs"),
        (9, "cleanupManagedTabs"),
        (10, "setOverlayHidden"),
        (11, "getOverlayState"),
    ] {
        let r = compat_ipc(&sock, json!({ "id": req_id, "action": act })).await;
        assert_eq!(r["success"], json!(false), "{act} must fail closed: {r}");
        assert!(
            r["error"].as_str().unwrap_or("").contains("quarantined"),
            "{act} must surface quarantine error: {r}"
        );
    }

    peer_h.close();
    leader_h.close();
    l_task.abort();
    p_task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn batch_validation_broadcast_routing_and_single_target_annotation() {
    let _g = ENV_LOCK.lock().await;

    // Part A: single profile validation (empty, >MAX_BATCH_ACTIONS, invalid item profileId)
    {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "batch-single.sock", |m| {
            Some((0, json!({ "id": m["id"], "result": [] })))
        })
        .await;

        let empty = compat_ipc(&sock, json!({ "id": 1, "action": "batch", "actions": [] })).await;
        assert_eq!(empty["success"], json!(false), "{empty}");

        let too_many: Vec<Value> = (0..=MAX_BATCH_ACTIONS)
            .map(|_| json!({ "action": "queryTabs" }))
            .collect();
        let over = compat_ipc(
            &sock,
            json!({ "id": 2, "action": "batch", "actions": too_many }),
        )
        .await;
        assert_eq!(over["success"], json!(false), "{over}");

        let bad_item_pid = compat_ipc(
            &sock,
            json!({
                "id": 3,
                "action": "batch",
                "actions": [{ "action": "queryTabs", "profileId": "../evil" }]
            }),
        )
        .await;
        assert_eq!(bad_item_pid["success"], json!(false), "{bad_item_pid}");
        assert!(
            log.lock().unwrap().is_empty(),
            "invalid batch must not reach Chrome"
        );

        h.close();
        task.abort();
    }

    // Part B: multi-profile invalid timeout rejected before probing, stray tabId on queryTabs
    // still broadcasts, and single-target batch annotates profileId on queryTabs/createTab.
    {
        let tmp = TempDir::new().unwrap();
        let (_env, sock, h, task, log) = start_compat_leader(&tmp, "batch-multi.sock", |m| {
            let id = m["id"].clone();
            match m["action"].as_str().unwrap_or("") {
                "hasTab" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
                "queryTabs" => Some((0, json!({ "id": id, "result": [{ "id": 11 }] }))),
                _ => Some((0, json!({ "id": id, "result": {} }))),
            }
        })
        .await;
        let seen = register_fake_peer(
            &sock,
            "prof_peer",
            Arc::new(|a: &str, p: &Value| match a {
                "hasTab" => peer_ok(json!({ "exists": p["tabId"] == 22 })),
                "queryTabs" => peer_ok(json!([{ "id": 22 }])),
                "batch" => peer_ok(json!({
                    "mode": "sequential",
                    "success": true,
                    "results": [
                        { "index": 0, "action": "queryTabs", "success": true, "result": [{ "id": 22 }] },
                        { "index": 1, "action": "createTab", "success": true, "result": { "id": 23 } }
                    ]
                })),
                _ => (0, json!({ "success": false, "error": "unexpected" })),
            }),
        )
        .await;

        let bad_to = compat_ipc(
            &sock,
            json!({
                "id": 1,
                "action": "batch",
                "requestTimeoutMs": 0,
                "actions": [
                    { "action": "clickSelector", "tabId": 22, "selector": "#a" },
                    { "action": "queryTabs" }
                ]
            }),
        )
        .await;
        assert_eq!(bad_to["success"], json!(false), "{bad_to}");
        assert!(
            peer_actions(&seen).is_empty(),
            "invalid batch timeout must reject before probing"
        );

        let bc = compat_ipc(
            &sock,
            json!({
                "id": 2,
                "action": "batch",
                "mode": "sequential",
                "actions": [
                    { "action": "queryTabs", "tabId": 22 }
                ]
            }),
        )
        .await;
        assert_eq!(bc["success"], json!(true), "{bc}");
        assert_eq!(
            bc["result"]["results"][0]["result"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "{bc}"
        );
        assert!(log.lock().unwrap().iter().any(|a| a == "queryTabs"));

        let single = compat_ipc(
            &sock,
            json!({
                "id": 3,
                "action": "batch",
                "profileId": "prof_peer",
                "mode": "sequential",
                "actions": [
                    { "action": "queryTabs" },
                    { "action": "createTab", "url": "https://x.test" }
                ]
            }),
        )
        .await;
        assert_eq!(single["success"], json!(true), "{single}");
        let sres = single["result"]["results"].as_array().unwrap();
        assert_eq!(
            sres[0]["result"][0]["profileId"],
            json!("prof_peer"),
            "{single}"
        );
        assert_eq!(
            sres[1]["result"]["profileId"],
            json!("prof_peer"),
            "{single}"
        );

        h.close();
        task.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn choose_create_target_uses_has_window_and_fails_closed_on_indeterminate() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "has-window.sock", |m| {
        let id = m["id"].clone();
        match m["action"].as_str().unwrap_or("") {
            "hasWindow" => Some((0, json!({ "id": id, "result": { "exists": false } }))),
            "getProfileSummary" => Some((
                0,
                json!({ "id": id, "result": { "windowCount": 1, "hasFocusedWindow": true, "tabCount": 1 } }),
            )),
            "createTab" => panic!("must not fall through to leader when peer window probe is indeterminate or owns window"),
            _ => Some((0, json!({ "id": id, "result": {} }))),
        }
    })
    .await;
    let seen = register_fake_peer(
        &sock,
        "prof_peer",
        Arc::new(|a: &str, p: &Value| match a {
            "hasWindow" if p["windowId"] == 555 => peer_ok(json!({ "exists": true })),
            "hasWindow" if p["windowId"] == 666 => (
                0,
                json!({ "success": false, "error": "Browser output is locked" }),
            ),
            "createTab" => peer_ok(json!({ "id": 88, "windowId": 555 })),
            "getProfileSummary" => {
                peer_ok(json!({ "windowCount": 1, "hasFocusedWindow": false, "tabCount": 1 }))
            }
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;

    let ok = compat_ipc(
        &sock,
        json!({ "id": 1, "action": "createTab", "windowId": 555, "url": "https://w.test" }),
    )
    .await;
    assert_eq!(ok["success"], json!(true), "{ok}");
    assert_eq!(ok["result"]["profileId"], json!("prof_peer"));
    assert!(!peer_actions(&seen).iter().any(|a| a == "queryTabs"));
    assert!(!log.lock().unwrap().iter().any(|a| a == "queryTabs"));

    let blocked = compat_ipc(
        &sock,
        json!({ "id": 2, "action": "createTab", "windowId": 666, "url": "https://w.test" }),
    )
    .await;
    assert_eq!(blocked["success"], json!(false), "{blocked}");
    assert!(
        blocked["error"]
            .as_str()
            .unwrap_or("")
            .contains("Cannot verify windowId 666"),
        "{blocked}"
    );

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn top_level_send_command_blocks_disallowed_cdp_methods() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "cdp-block.sock", |m| {
        Some((0, json!({ "id": m["id"], "result": { "ok": true } })))
    })
    .await;

    for method in [
        "Network.getCookies",
        "Browser.close",
        "DOM.setFileInputFiles",
    ] {
        let r = compat_ipc(
            &sock,
            json!({ "id": 1, "action": "sendCommand", "tabId": 1, "method": method }),
        )
        .await;
        assert_eq!(r["success"], json!(false), "{method}: {r}");
        assert!(
            r["error"].as_str().unwrap_or("").contains("disallowed"),
            "{method}: {r}"
        );
    }
    assert!(
        log.lock().unwrap().is_empty(),
        "blocked CDP methods must never reach Chrome"
    );

    let allowed = compat_ipc(
        &sock,
        json!({ "id": 2, "action": "sendCommand", "tabId": 1, "method": "Runtime.evaluate" }),
    )
    .await;
    assert_eq!(allowed["success"], json!(true), "{allowed}");

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn backpressured_ipc_writer_closes_socket_and_reclaims_semaphore_slot() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "bp.sock", |m| {
        Some((
            0,
            json!({ "id": m["id"], "result": { "pad": "x".repeat(64 * 1024) } }),
        ))
    })
    .await;

    // Open a raw socket and flood 400 requests without ever reading responses.
    let mut stalled = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let mut reqs = Vec::new();
    for i in 1..=400 {
        reqs.extend_from_slice(format!("{{\"id\":{i},\"action\":\"queryTabs\"}}\n").as_bytes());
    }
    stalled.write_all(&reqs).await.unwrap();
    stalled.flush().await.unwrap();

    // Leader should trip writer backpressure, abort the writer task, and close the socket.
    let mut drain = vec![0u8; 64 * 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_eof_or_err = false;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), stalled.read(&mut drain)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                saw_eof_or_err = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Err(_) => continue,
        }
    }
    drop(stalled);
    assert!(
        saw_eof_or_err,
        "backpressured IPC writer must drop writer_half and close the socket FD"
    );
    let ok = compat_ipc(&sock, json!({ "id": 1000, "action": "hostPing" })).await;
    assert_eq!(ok["success"], json!(true), "{ok}");
    // Verify the semaphore permit was actually returned (no leak).
    let reclaimed_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h.available_ipc_permits() < 128 && tokio::time::Instant::now() < reclaimed_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        h.available_ipc_permits(),
        128,
        "backpressured IPC connection must reclaim its MAX_IPC_CONNECTIONS permit"
    );

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn leader_guard_capacity_checked_before_peer_extract_and_failed_peer_inject_does_not_consume_slot(
) {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "peer-guard-cap.sock", |m| {
        if m["action"] == "hasTab" {
            return Some((0, json!({ "id": m["id"], "result": { "exists": false } })));
        }
        Some((0, json!({ "id": m["id"], "result": {} })))
    })
    .await;

    let seen = register_fake_peer(
        &sock,
        "prof_peer",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" if p["tabId"] == 77 => peer_ok(json!({ "exists": true })),
            "injectSecretGuarded" => (
                0,
                json!({ "success": false, "error": "Guarded target admission failed" }),
            ),
            "extractSecretGuarded" => peer_ok(json!({ "value": "peer-secret", "masked": 1 })),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;

    // 64 failed peer injectSecretGuarded calls must NOT consume leader guard slots.
    for i in 0..64 {
        let r = compat_ipc(
            &sock,
            json!({
                "id": 100 + i,
                "action": "injectSecretGuarded",
                "profileId": "prof_peer",
                "tabId": 77,
                "selector": "#pw",
                "value": format!("failed-secret-{i:04}-padding"),
                "ttlSeconds": 300
            }),
        )
        .await;
        assert_eq!(r["success"], json!(false), "attempt {i}: {r}");
    }

    // Because no slots were consumed, the 65th peer extract must still succeed!
    let ok_extract = compat_ipc(
        &sock,
        json!({
            "id": 200,
            "action": "extractSecretGuarded",
            "profileId": "prof_peer",
            "tabId": 77,
            "selector": "#sec",
            "ttlSeconds": 300
        }),
    )
    .await;
    assert_eq!(ok_extract["success"], json!(true), "{ok_extract}");
    assert_eq!(ok_extract["result"]["value"], json!("peer-secret"));

    // Fill remaining 63 leader guard slots via successful peer inject (simulated by unique values).
    let seen_ok = register_fake_peer(
        &sock,
        "prof_peer_ok",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" if p["tabId"] == 88 => peer_ok(json!({ "exists": true })),
            "injectSecretGuarded" => peer_ok(json!({ "injected": true })),
            "extractSecretGuarded" => peer_ok(json!({ "value": "should-never-run", "masked": 1 })),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    for i in 0..63 {
        let r = compat_ipc(
            &sock,
            json!({
                "id": 300 + i,
                "action": "injectSecretGuarded",
                "profileId": "prof_peer_ok",
                "tabId": 88,
                "selector": "#pw",
                "value": format!("ok-secret-{i:04}-padding"),
                "ttlSeconds": 300
            }),
        )
        .await;
        assert_eq!(r["success"], json!(true), "fill {i}: {r}");
    }

    let before_extracts = peer_actions(&seen_ok)
        .iter()
        .filter(|a| a.as_str() == "extractSecretGuarded")
        .count();
    let full_err = compat_ipc(
        &sock,
        json!({
            "id": 400,
            "action": "extractSecretGuarded",
            "profileId": "prof_peer_ok",
            "tabId": 88,
            "selector": "#sec",
            "ttlSeconds": 300
        }),
    )
    .await;
    assert_eq!(full_err["success"], json!(false), "{full_err}");
    assert!(
        peer_actions(&seen_ok)
            .iter()
            .filter(|a| a.as_str() == "extractSecretGuarded")
            .count()
            == before_extracts,
        "leader must check guard capacity BEFORE forwarding extractSecretGuarded to peer"
    );
    let _ = seen;

    // External IPC clients must NEVER be allowed to invoke internal __recoveryRemoveTab.
    let rec_err = compat_ipc(
        &sock,
        json!({ "id": 401, "action": "__recoveryRemoveTab", "tabId": 88 }),
    )
    .await;
    assert_eq!(rec_err["success"], json!(false), "{rec_err}");
    assert!(
        rec_err["error"]
            .as_str()
            .unwrap_or("")
            .contains("Unknown action"),
        "{rec_err}"
    );

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn single_target_peer_batch_succeeds_after_slow_peer_routing_probe() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, _log) = start_compat_leader(&tmp, "batch-jitter.sock", |m| {
        if m["action"] == "hasTab" {
            return Some((0, json!({ "id": m["id"], "result": { "exists": false } })));
        }
        Some((0, json!({ "id": m["id"], "result": {} })))
    })
    .await;

    let _owner = register_fake_peer(
        &sock,
        "prof_owner",
        Arc::new(|a: &str, p: &Value| match a {
            "hasTab" if p["tabId"] == 51 => peer_ok(json!({ "exists": true })),
            "batch" => peer_ok(json!({ "success": true, "results": [{ "ok": true }] })),
            _ => (0, json!({ "success": false, "error": "unexpected" })),
        }),
    )
    .await;
    // Unresponsive second peer stalls past PROFILE_PROBE_WAIT_MS (3000ms); owner answers immediately
    // so settle_routing_probes exits after ROUTING_COLLISION_GRACE_MS (800ms) while still verifying
    // the single-target peer batch fast path (note ROUTING_PROBE_WAIT_MS is 15000ms).
    let _stalled = register_fake_peer(
        &sock,
        "prof_slow",
        Arc::new(|_a: &str, _p: &Value| {
            (
                4000,
                json!({ "success": true, "result": { "exists": false } }),
            )
        }),
    )
    .await;

    let r = compat_ipc(
        &sock,
        json!({
            "id": 1,
            "action": "batch",
            "mode": "sequential",
            "actions": [{ "action": "clickSelector", "tabId": 51, "selector": "#ok" }]
        }),
    )
    .await;
    assert_eq!(
        r["success"],
        json!(true),
        "single-target batch must tolerate probe jitter: {r}"
    );

    h.close();
    task.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn oversized_guarded_inject_envelope_fails_cleanly_without_closing_tab_or_quarantining() {
    let _g = ENV_LOCK.lock().await;
    let tmp = TempDir::new().unwrap();
    let (_env, sock, h, task, log) = start_compat_leader(&tmp, "oversized-inject.sock", |m| {
        if m["action"] == "preflightSecretTarget" {
            return Some((0, json!({ "id": m["id"], "result": { "ok": true } })));
        }
        Some((0, json!({ "id": m["id"], "result": {} })))
    })
    .await;

    // Exactly 1 MiB passes MAX_SENSITIVE_VALUE_BYTES, but exceeds MAX_HOST_TO_EXTENSION_BYTES once wrapped in JS.
    let big_secret = "S".repeat(1024 * 1024);
    let r = compat_ipc(
        &sock,
        json!({
            "id": 1,
            "action": "injectSecretGuarded",
            "tabId": 12,
            "selector": "#pw",
            "value": big_secret,
            "ttlSeconds": 300
        }),
    )
    .await;
    assert_eq!(r["success"], json!(false), "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap_or("")
            .contains("host-to-extension limit"),
        "{r}"
    );
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|a| a == "removeTab" || a == "evaluateOnPage"),
        "oversized inject must fail before touching tab or sending removeTab: {:?}",
        *log.lock().unwrap()
    );
    let ping = compat_ipc(&sock, json!({ "id": 2, "action": "hostPing" })).await;
    assert_eq!(
        ping["result"]["browserOutputQuarantined"],
        json!(false),
        "{ping}"
    );

    h.close();
    task.abort();
}
