//! Integration and security tests for `ipc_client`, `discovery`, and `guarded`.

use chrome_controller::discovery::*;
use chrome_controller::error::{ControllerError, IpcError, IpcFailureKind, PqcErrorCode};
use chrome_controller::guarded::*;
use chrome_controller::ipc_client::{
    assert_valid_ipc_timeout, describe_ipc_failure, send_ipc_request_with_config, AbortSignal,
    IncrementalLineReader, MAX_IPC_TIMEOUT_MS,
};
use chrome_controller::pqc::{
    aes256_gcm_open_bytes, aes256_gcm_seal, cnsa2_strict_floor, encode_hex, random_bytes,
    HybridSigningKeypair, IpcTransportPolicy, PqcClientConfig, PqcIpcServerSession,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn compat_client_config() -> PqcClientConfig {
    PqcClientConfig {
        policy: IpcTransportPolicy::CompatibilityLocalUnix,
        floor: cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: None,
        pinned_root_vk: None,
        client_auth_kp: None,
        floor_file_path: None,
    }
}

#[tokio::test]
async fn ipc_client_classifies_unavailable_protocol_timeout_and_abort() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("missing.sock");

    // 1. Missing socket -> Unavailable
    let err = send_ipc_request_with_config(
        &missing,
        &json!({ "action": "hostPing" }),
        1000,
        compat_client_config(),
        None,
    )
    .await
    .unwrap_err();
    match err {
        ControllerError::Ipc(ipc) => assert_eq!(ipc.kind, IpcFailureKind::Unavailable),
        other => panic!("Expected Unavailable IpcError, got {other:?}"),
    }

    // 2. Symlinked socket -> Protocol (must NOT be replayed over relay)
    #[cfg(unix)]
    {
        let target = tmp.path().join("real.sock");
        fs::write(&target, b"").unwrap();
        let sym = tmp.path().join("sym.sock");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        let sym_err = send_ipc_request_with_config(
            &sym,
            &json!({ "action": "hostPing" }),
            1000,
            compat_client_config(),
            None,
        )
        .await
        .unwrap_err();
        match sym_err {
            ControllerError::Ipc(ipc) => assert_eq!(ipc.kind, IpcFailureKind::Protocol),
            other => panic!("Expected Protocol IpcError for symlink, got {other:?}"),
        }
    }

    // 3. Pre-aborted signal -> Aborted without connecting
    let (tx, sig) = AbortSignal::channel();
    let _ = tx.send(Some("user cancelled".to_string()));
    let ab_err = send_ipc_request_with_config(
        &missing,
        &json!({ "action": "hostPing" }),
        1000,
        compat_client_config(),
        Some(sig),
    )
    .await
    .unwrap_err();
    assert!(matches!(ab_err, ControllerError::Aborted(ref s) if s == "user cancelled"));

    // 4. Connected socket: non-object JSON -> Protocol; closed without answer -> Protocol; hang -> Timeout
    #[cfg(unix)]
    {
        let sock = tmp.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

        tokio::spawn(async move {
            // Connection A: array instead of object
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = s.write_all(b"[1,2,3]\n").await;
                let _ = s.shutdown().await;
            }
            // Connection B: close immediately without response
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = s.shutdown().await;
            }
            // Connection C: stay silent until client timeout
            if let Ok((s, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_millis(400)).await;
                drop(s);
            }
            // Connection D: split multi-byte UTF-8 character across chunks
            if let Ok((s, _)) = listener.accept().await {
                let (r, mut w) = s.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                let _ = br.read_line(&mut line).await;
                let payload = "{\"success\":true,\"result\":{\"msg\":\"hi 🚀\"}}\n".as_bytes();
                let split_at = payload.iter().position(|&b| b >= 0xF0).unwrap() + 2;
                w.write_all(&payload[..split_at]).await.unwrap();
                w.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                w.write_all(&payload[split_at..]).await.unwrap();
                w.flush().await.unwrap();
            }
        });

        let err_a = send_ipc_request_with_config(
            &sock,
            &json!({ "action": "hostPing" }),
            1000,
            compat_client_config(),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_a, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol));

        let err_b = send_ipc_request_with_config(
            &sock,
            &json!({ "action": "hostPing" }),
            1000,
            compat_client_config(),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_b, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol));

        let err_c = send_ipc_request_with_config(
            &sock,
            &json!({ "action": "hostPing" }),
            120,
            compat_client_config(),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_c, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Timeout));

        let ok_d = send_ipc_request_with_config(
            &sock,
            &json!({ "action": "hostPing" }),
            1000,
            compat_client_config(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(ok_d["result"]["msg"].as_str(), Some("hi 🚀"));
    }
}

#[tokio::test]
#[cfg(unix)]
async fn ipc_client_large_line_streaming_is_linear_time() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("large.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut br = BufReader::new(r);
        let mut req = String::new();
        let _ = br.read_line(&mut req).await;
        let big = "a".repeat(5 * 1024 * 1024);
        let resp = format!("{{\"success\":true,\"result\":\"{big}\"}}\n");
        w.write_all(resp.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    });

    let started = Instant::now();
    let res = send_ipc_request_with_config(
        &sock,
        &json!({ "action": "captureScreenshot" }),
        5000,
        compat_client_config(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(res["result"].as_str().unwrap().len(), 5 * 1024 * 1024);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "5MB IPC line took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
#[cfg(unix)]
async fn strict_pqc_ipc_roundtrip_and_protocol_failure_classifications() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("strict-pqc.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    let server_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();
    let server_vk = server_kp.verifying_key();
    let client_vk = client_kp.verifying_key();

    let make_client_cfg = || PqcClientConfig {
        policy: IpcTransportPolicy::Cnsa2Strict,
        floor: cnsa2_strict_floor(1),
        min_policy_seq: 1,
        pinned_peer_auth_vk: Some(server_vk.clone()),
        pinned_root_vk: None,
        client_auth_kp: Some(client_kp.clone()),
        floor_file_path: None,
    };

    tokio::spawn(async move {
        // 1. Valid strict PQC handshake + encrypted frame roundtrip
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut srv = PqcIpcServerSession::new(
                server_kp.clone(),
                cnsa2_strict_floor(1),
                Some(vec![client_vk.clone()]),
                None,
            );
            let mut hello_line = String::new();
            br.read_line(&mut hello_line).await.unwrap();
            let hello_val: Value = serde_json::from_str(&hello_line).unwrap();
            let sh = srv.handle_handshake_object(&hello_val).unwrap().unwrap();
            let mut sh_bytes = serde_json::to_vec(&sh).unwrap();
            sh_bytes.push(b'\n');
            w.write_all(&sh_bytes).await.unwrap();
            w.flush().await.unwrap();

            let mut fin_line = String::new();
            br.read_line(&mut fin_line).await.unwrap();
            let fin_val: Value = serde_json::from_str(&fin_line).unwrap();
            assert!(srv.handle_handshake_object(&fin_val).unwrap().is_none());

            let (mut srv_rx, mut srv_tx) = srv.into_split_authenticated().unwrap();
            let mut req_line = String::new();
            br.read_line(&mut req_line).await.unwrap();
            let req = srv_rx
                .decrypt_incoming_frame_bytes(req_line.as_bytes())
                .unwrap();
            assert_eq!(req["action"], json!("hostPing"));

            let resp_line = srv_tx
                .encrypt_outgoing_frame_line(&json!({ "success": true, "result": { "ok": 1 } }))
                .unwrap();
            w.write_all(&resp_line).await.unwrap();
            w.flush().await.unwrap();
        }

        // 2. Corrupted ServerHello JSON
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut hello_line = String::new();
            let _ = br.read_line(&mut hello_line).await;
            let _ = w.write_all(b"{corrupted-server-hello\n").await;
            let _ = w.flush().await;
        }

        // 3. ServerHello with invalid signature
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut srv = PqcIpcServerSession::new(
                server_kp.clone(),
                cnsa2_strict_floor(1),
                Some(vec![client_vk.clone()]),
                None,
            );
            let mut hello_line = String::new();
            br.read_line(&mut hello_line).await.unwrap();
            let hello_val: Value = serde_json::from_str(&hello_line).unwrap();
            let mut sh = srv.handle_handshake_object(&hello_val).unwrap().unwrap();
            let sig_arr = sh["server_signature"]["ed25519_sig"]
                .as_array_mut()
                .unwrap();
            let first = sig_arr[0].as_u64().unwrap() as u8;
            sig_arr[0] = json!(first ^ 0xFF);
            let mut sh_bytes = serde_json::to_vec(&sh).unwrap();
            sh_bytes.push(b'\n');
            let _ = w.write_all(&sh_bytes).await;
            let _ = w.flush().await;
        }

        // 4. Mid-handshake EOF before ServerHello
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut hello_line = String::new();
            let _ = br.read_line(&mut hello_line).await;
            let _ = w.shutdown().await;
        }

        // 5. Mid-handshake EOF after ClientFinish (before encrypted response)
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut srv = PqcIpcServerSession::new(
                server_kp.clone(),
                cnsa2_strict_floor(1),
                Some(vec![client_vk.clone()]),
                None,
            );
            let mut hello_line = String::new();
            br.read_line(&mut hello_line).await.unwrap();
            let hello_val: Value = serde_json::from_str(&hello_line).unwrap();
            let sh = srv.handle_handshake_object(&hello_val).unwrap().unwrap();
            let mut sh_bytes = serde_json::to_vec(&sh).unwrap();
            sh_bytes.push(b'\n');
            w.write_all(&sh_bytes).await.unwrap();
            w.flush().await.unwrap();
            let mut fin_line = String::new();
            let _ = br.read_line(&mut fin_line).await;
            let _ = w.shutdown().await;
        }

        // 6. Corrupted encrypted response frame after handshake
        if let Ok((s, _)) = listener.accept().await {
            let (r, mut w) = s.into_split();
            let mut br = BufReader::new(r);
            let mut srv = PqcIpcServerSession::new(
                server_kp.clone(),
                cnsa2_strict_floor(1),
                Some(vec![client_vk.clone()]),
                None,
            );
            let mut hello_line = String::new();
            br.read_line(&mut hello_line).await.unwrap();
            let hello_val: Value = serde_json::from_str(&hello_line).unwrap();
            let sh = srv.handle_handshake_object(&hello_val).unwrap().unwrap();
            let mut sh_bytes = serde_json::to_vec(&sh).unwrap();
            sh_bytes.push(b'\n');
            w.write_all(&sh_bytes).await.unwrap();
            w.flush().await.unwrap();

            let mut fin_line = String::new();
            br.read_line(&mut fin_line).await.unwrap();
            let fin_val: Value = serde_json::from_str(&fin_line).unwrap();
            srv.handle_handshake_object(&fin_val).unwrap();
            let mut req_line = String::new();
            let _ = br.read_line(&mut req_line).await;

            let mut bad_frame = srv
                .encrypt_outgoing_object(&json!({ "success": true }))
                .unwrap();
            bad_frame.blob.ciphertext[0] ^= 0x55;
            let mut bad_bytes = serde_json::to_vec(&bad_frame).unwrap();
            bad_bytes.push(b'\n');
            let _ = w.write_all(&bad_bytes).await;
            let _ = w.flush().await;
        }
    });

    let ok = send_ipc_request_with_config(
        &sock,
        &json!({ "action": "hostPing" }),
        5000,
        make_client_cfg(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok["success"], json!(true));
    assert_eq!(ok["result"]["ok"], json!(1));

    for case in [
        "corrupted ServerHello",
        "invalid ServerHello signature",
        "EOF before ServerHello",
        "EOF after ClientFinish",
        "corrupted encrypted frame",
    ] {
        let err = send_ipc_request_with_config(
            &sock,
            &json!({ "action": "hostPing" }),
            5000,
            make_client_cfg(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol),
            "{case} must classify as Protocol (never Unavailable), got {err:?}"
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn midflight_abort_signal_cancels_blocked_ipc_without_waiting_for_timeout() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("abort-midflight.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();

    tokio::spawn(async move {
        if let Ok((s, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(s);
        }
    });

    let (tx, sig) = AbortSignal::channel();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = tx.send(Some("midflight cancelled".to_string()));
    });

    let started = Instant::now();
    let err = send_ipc_request_with_config(
        &sock,
        &json!({ "action": "hostPing" }),
        5000,
        compat_client_config(),
        Some(sig),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ControllerError::Aborted(ref s) if s == "midflight cancelled"));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "mid-flight abort should return promptly without waiting for 5s timeout, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn ipc_timeout_bounds_and_non_object_payload_validation() {
    assert!(matches!(
        assert_valid_ipc_timeout(0),
        Err(ControllerError::InvalidInput(_))
    ));
    assert_eq!(assert_valid_ipc_timeout(1).unwrap(), 1);
    assert_eq!(
        assert_valid_ipc_timeout(MAX_IPC_TIMEOUT_MS).unwrap(),
        MAX_IPC_TIMEOUT_MS
    );
    assert!(matches!(
        assert_valid_ipc_timeout(i32::MAX as u64 + 1),
        Err(ControllerError::InvalidInput(_))
    ));

    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("unused.sock");
    for bad_payload in [json!([1, 2, 3]), json!("str"), json!(null), json!(42)] {
        let err = send_ipc_request_with_config(
            &missing,
            &bad_payload,
            1000,
            compat_client_config(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ControllerError::InvalidInput(_)),
            "non-object payload {bad_payload:?} must fail with InvalidInput, got {err:?}"
        );
    }
}

#[tokio::test]
async fn incremental_line_reader_exact_max_bytes_and_overflow_boundary() {
    // Exact max_bytes (8 bytes before '\n') across split reads succeeds
    let (mut writer, mut reader) = tokio::io::duplex(64);
    let mut line_reader = IncrementalLineReader::new(8);
    tokio::spawn(async move {
        writer.write_all(b"1234").await.unwrap();
        writer.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        writer.write_all(b"5678\n").await.unwrap();
        writer.flush().await.unwrap();
    });
    let line = line_reader
        .read_next_line(&mut reader)
        .await
        .unwrap()
        .expect("must read exact max_bytes line");
    assert_eq!(line, b"12345678");
    assert!(line_reader
        .read_next_line(&mut reader)
        .await
        .unwrap()
        .is_none());

    // Exact max_bytes when '\n' arrives in a subsequent read succeeds
    let (mut writer2, mut reader2) = tokio::io::duplex(64);
    let mut line_reader2 = IncrementalLineReader::new(8);
    tokio::spawn(async move {
        writer2.write_all(b"abcdefgh").await.unwrap();
        writer2.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        writer2.write_all(b"\n").await.unwrap();
        writer2.flush().await.unwrap();
    });
    let line2 = line_reader2
        .read_next_line(&mut reader2)
        .await
        .unwrap()
        .expect("must read exact max_bytes when newline follows");
    assert_eq!(line2, b"abcdefgh");

    // max_bytes + 1 (9 bytes before '\n') fails with Protocol error
    let (mut writer3, mut reader3) = tokio::io::duplex(64);
    let mut line_reader3 = IncrementalLineReader::new(8);
    tokio::spawn(async move {
        let _ = writer3.write_all(b"123456789\n").await;
        let _ = writer3.flush().await;
    });
    let err_over = line_reader3.read_next_line(&mut reader3).await.unwrap_err();
    assert!(matches!(
        err_over,
        ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol && e.message.contains("8 byte limit")
    ));

    // max_bytes + 1 without any newline also fails immediately
    let (mut writer4, mut reader4) = tokio::io::duplex(64);
    let mut line_reader4 = IncrementalLineReader::new(8);
    tokio::spawn(async move {
        let _ = writer4.write_all(b"123456789").await;
        let _ = writer4.flush().await;
    });
    let err_no_nl = line_reader4.read_next_line(&mut reader4).await.unwrap_err();
    assert!(matches!(
        err_no_nl,
        ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol
    ));
}

#[test]
fn describe_ipc_failure_formats_all_kinds() {
    let sock = std::path::Path::new("/tmp/test-chrome.sock");
    let unavail = describe_ipc_failure(&IpcError::unavailable("ENOENT"), sock, "ALLOW_RELAY=1");
    assert_eq!(unavail.kind, IpcFailureKind::Unavailable);
    assert!(unavail.message.contains("NATIVE_IPC_UNAVAILABLE"));
    assert!(unavail.message.contains("/tmp/test-chrome.sock"));
    assert!(unavail.message.contains("ALLOW_RELAY=1"));

    let timeout = describe_ipc_failure(
        &IpcError::timeout("did not answer within 1000ms"),
        sock,
        "ALLOW_RELAY=1",
    );
    assert_eq!(timeout.kind, IpcFailureKind::Timeout);
    assert!(timeout.message.contains("NATIVE_IPC_TIMEOUT"));
    assert!(timeout.message.contains("hostPing"));
    assert!(timeout.message.contains("npm run watchdog"));
    assert!(timeout.message.contains("was not retried"));

    let proto = describe_ipc_failure(
        &IpcError::protocol("returned invalid UTF-8 response"),
        sock,
        "ALLOW_RELAY=1",
    );
    assert_eq!(proto.kind, IpcFailureKind::Protocol);
    assert!(proto.message.contains("NATIVE_IPC_PROTOCOL_ERROR"));
    assert!(proto.message.contains("npm run watchdog"));
    assert!(proto.message.contains("was not retried"));

    let refused = describe_ipc_failure(
        &IpcError::protocol("refused symlinked IPC socket at /tmp/test-chrome.sock"),
        sock,
        "ALLOW_RELAY=1",
    );
    assert_eq!(refused.kind, IpcFailureKind::Protocol);
    assert!(refused.message.contains("NATIVE_IPC_PROTOCOL_ERROR"));
    assert!(
        !refused.message.contains("npm run watchdog"),
        "socket security refusal must not tell operator to run watchdog: {}",
        refused.message
    );
    assert!(
        !refused.message.contains("may still have run"),
        "pre-connect socket refusal was never sent: {}",
        refused.message
    );
    assert!(refused.message.contains("not sent"));
}

#[tokio::test]
#[cfg(unix)]
async fn unix_socket_parent_directory_security_rejects_writable_dir() {
    let tmp = TempDir::new().unwrap();
    let loose_dir = tmp.path().join("loose-run");
    fs::create_dir(&loose_dir).unwrap();
    fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o775)).unwrap();
    let sock = loose_dir.join("controller.sock");
    let err = send_ipc_request_with_config(
        &sock,
        &json!({ "action": "hostPing" }),
        1000,
        compat_client_config(),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, ControllerError::Ipc(ref e) if e.kind == IpcFailureKind::Protocol && e.message.contains("writable directory")),
        "group/world-writable parent directory must be refused as Protocol, got {err:?}"
    );
}

#[test]
fn pqc_zero_value_byte_decoders_reject_invalid_inputs_and_preserve_error_codes() {
    let key = [0x42u8; 32];
    let aad = b"test-aad";
    let blob = aes256_gcm_seal(&key, aad, b"{\"ok\":true}").unwrap();
    let blob_bytes = serde_json::to_vec(&blob).unwrap();

    let opened = aes256_gcm_open_bytes(&key, aad, &blob_bytes).unwrap();
    assert_eq!(&*opened, b"{\"ok\":true}");

    // Wrong key length -> InvalidKey
    assert_eq!(
        aes256_gcm_open_bytes(&[0u8; 16], aad, &blob_bytes)
            .unwrap_err()
            .code,
        PqcErrorCode::InvalidKey
    );

    // Wrong AAD -> DecryptFailed
    assert_eq!(
        aes256_gcm_open_bytes(&key, b"other-aad", &blob_bytes)
            .unwrap_err()
            .code,
        PqcErrorCode::DecryptFailed
    );

    // Downgraded version / profile -> DowngradeRejected
    let downgrade_ver = br#"{"version":0,"profile":"aes256_gcm","nonce":[0,0,0,0,0,0,0,0,0,0,0,0],"ciphertext":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]}"#;
    assert_eq!(
        aes256_gcm_open_bytes(&key, aad, downgrade_ver)
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );
    let downgrade_prof = br#"{"version":1,"profile":"plaintext","nonce":[0,0,0,0,0,0,0,0,0,0,0,0],"ciphertext":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]}"#;
    assert_eq!(
        aes256_gcm_open_bytes(&key, aad, downgrade_prof)
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );

    // Wrong nonce length -> InvalidLength
    let bad_nonce_len = br#"{"version":1,"profile":"aes256_gcm","nonce":[1,2,3],"ciphertext":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15]}"#;
    assert_eq!(
        aes256_gcm_open_bytes(&key, aad, bad_nonce_len)
            .unwrap_err()
            .code,
        PqcErrorCode::InvalidLength
    );

    // Strict byte array rejects floats, negatives, >255, strings, booleans -> Serialization
    for bad_elem in ["1.0", "1.5", "-1", "256", "\"1\"", "true", "null"] {
        let json_str = format!(
            "{{\"version\":1,\"profile\":\"aes256_gcm\",\"nonce\":[0,0,0,0,0,0,0,0,0,0,0,0],\"ciphertext\":[{bad_elem}]}}"
        );
        assert_eq!(
            aes256_gcm_open_bytes(&key, aad, json_str.as_bytes())
                .unwrap_err()
                .code,
            PqcErrorCode::Serialization,
            "byte array with {bad_elem} must fail with Serialization"
        );
    }

    // Frame reader bytes path: sequence replay / gap -> SequenceMismatch
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();
    let mut srv = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(1),
        Some(vec![client_kp.verifying_key()]),
        None,
    );
    let mut cli = chrome_controller::pqc::PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(client_kp.clone()),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let h = cli.start_handshake().unwrap();
    let sh = srv
        .handle_handshake_object(&serde_json::to_value(&h).unwrap())
        .unwrap()
        .unwrap();
    let fin = cli.process_server_hello(&sh).unwrap();
    srv.handle_handshake_object(&serde_json::to_value(&fin).unwrap())
        .unwrap();
    let (mut srv_rx, _srv_tx) = srv.into_split_authenticated().unwrap();
    let (_cli_rx, mut cli_tx) = cli.into_split_authenticated().unwrap();

    let f1 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 1 }))
        .unwrap();
    let f2 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 2 }))
        .unwrap();
    assert_eq!(
        srv_rx.decrypt_incoming_frame_bytes(&f2).unwrap_err().code,
        PqcErrorCode::SequenceMismatch
    );
    // Reader fails closed permanently after the first sequence error.
    assert_eq!(
        srv_rx.decrypt_incoming_frame_bytes(&f1).unwrap_err().code,
        PqcErrorCode::PolicyViolation
    );

    // Fresh session: in-order f1 succeeds, then replaying f1 fails with SequenceMismatch.
    let mut srv2 = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(1),
        Some(vec![client_kp.verifying_key()]),
        None,
    );
    let mut cli2 = chrome_controller::pqc::PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(client_kp.clone()),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let h2 = cli2.start_handshake().unwrap();
    let sh2 = srv2
        .handle_handshake_object(&serde_json::to_value(&h2).unwrap())
        .unwrap()
        .unwrap();
    let fin2 = cli2.process_server_hello(&sh2).unwrap();
    srv2.handle_handshake_object(&serde_json::to_value(&fin2).unwrap())
        .unwrap();
    let (mut srv_rx2, _srv_tx2) = srv2.into_split_authenticated().unwrap();
    let (_cli_rx2, mut cli_tx2) = cli2.into_split_authenticated().unwrap();
    let s1 = cli_tx2
        .encrypt_outgoing_frame_line(&json!({ "id": 1 }))
        .unwrap();
    assert_eq!(
        srv_rx2.decrypt_incoming_frame_bytes(&s1).unwrap()["id"],
        json!(1)
    );
    assert_eq!(
        srv_rx2.decrypt_incoming_frame_bytes(&s1).unwrap_err().code,
        PqcErrorCode::SequenceMismatch
    );
    assert_eq!(
        srv_rx2.decrypt_incoming_frame_bytes(&s1).unwrap_err().code,
        PqcErrorCode::PolicyViolation
    );
}

#[test]
fn discovery_permissions_ownership_and_validation() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("disc");
    let key = generate_relay_api_key().unwrap();
    let info = DiscoveryInfo {
        http_port: 9001,
        ws_port: 9002,
        api_key: key.clone(),
        pid: 4242,
        started_at: current_iso8601_utc(),
    };

    assert!(normalize_instance_name("../escape").is_err());
    assert!(validate_relay_api_key("short").is_err());

    write_discovery_in(&dir, "agent-1", info.clone()).unwrap();
    let loaded = read_discovery_in(&dir, "agent-1").expect("discovery must load");
    assert_eq!(loaded, info);

    // Loose file permissions (0644) must refuse reading
    #[cfg(unix)]
    {
        let p = dir.join("agent-1.json");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_discovery_in(&dir, "agent-1").is_none());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Mismatched expected owner must NOT remove file
    let wrong = DiscoveryInfo {
        pid: 9999,
        ..info.clone()
    };
    remove_discovery_in(&dir, "agent-1", Some(&wrong));
    assert!(read_discovery_in(&dir, "agent-1").is_some());

    remove_discovery_in(&dir, "agent-1", Some(&info));
    assert!(read_discovery_in(&dir, "agent-1").is_none());
}

#[test]
fn guarded_extraction_injection_and_multiform_redaction() {
    let mut reg = SensitiveGuardRegistry::default();
    let secret = "Top$ecret!42";
    reg.register(secret, Some(&json!(120))).unwrap();

    let b64 = "VG9wJGVjcmV0ITQy";
    let hex_str = "546f70246563726574213432";
    let rev: String = secret.chars().rev().collect();
    let noisy = json!({
        "raw": format!("value={secret}"),
        "b64": b64,
        "hex": hex_str,
        "rev": rev,
        "nested": [{ secret: "val" }],
    });
    let sanitized = reg.sanitize_value(noisy);
    let dumped = serde_json::to_string(&sanitized).unwrap();
    assert!(!dumped.contains(secret));
    assert!(!dumped.contains(b64));
    assert!(!dumped.contains(hex_str));
    assert!(!dumped.contains(&rev));
    assert!(dumped.contains(REDACTED_SECRET));

    // Safe replacement fallback when pattern overlaps literal REDACTED_SECRET
    let pats = sensitive_patterns("CLIPBOARD");
    let repl = safe_replacement(&pats);
    assert_ne!(repl, REDACTED_SECRET);

    // TTL bounds
    assert!(validate_guard_ttl(Some(&json!(0))).is_err());
    assert!(validate_guard_ttl(Some(&json!(MAX_GUARD_TTL_SECONDS + 1))).is_err());
    assert_eq!(validate_guard_ttl(None).unwrap(), 300);

    // Parameter stripping (recursive across batch items + top level)
    let mut p = Map::new();
    p.insert("tabId".into(), json!(7));
    p.insert("sensitive".into(), json!(true));
    p.insert("guardValue".into(), json!(secret));
    p.insert("guardTtlSeconds".into(), json!(300));
    p.insert(
        "actions".into(),
        json!([
            { "action": "queryTabs", "sensitive": true, "guardValue": "x", "guardTtlSeconds": 99 }
        ]),
    );
    let cleaned = strip_internal_sensitive_params(&p);
    assert!(!cleaned.contains_key("sensitive"));
    assert!(!cleaned.contains_key("guardValue"));
    assert!(!cleaned.contains_key("guardTtlSeconds"));
    assert_eq!(cleaned["tabId"], json!(7));
    let cleaned_item = cleaned["actions"][0].as_object().unwrap();
    assert!(!cleaned_item.contains_key("sensitive"));
    assert!(!cleaned_item.contains_key("guardValue"));
    assert!(!cleaned_item.contains_key("guardTtlSeconds"));

    // encodeURIComponent form (`!` stays unescaped while `$` becomes `%24`) and inner JSON escaping
    let quote_secret = "pw\"line\\end!42";
    let mut reg2 = SensitiveGuardRegistry::default();
    reg2.register(quote_secret, None).unwrap();
    let encoded_payload = json!({
        "uri": "pw%22line%5Cend!42",
        "embedded": "header \"pw\\\"line\\\\end!42\" footer",
    });
    let redacted2 = serde_json::to_string(&reg2.sanitize_value(encoded_payload)).unwrap();
    assert!(!redacted2.contains("line%5Cend!42"));
    assert!(!redacted2.contains("pw\\\"line"));

    // Native-only actions must include hostPing, hostStatus, preflightSecretTarget, and guarded ops
    use chrome_controller::tool_helpers::is_native_only_request;
    for act in [
        "extractSecretGuarded",
        "injectSecretGuarded",
        "preflightSecretTarget",
        "hostPing",
        "hostStatus",
    ] {
        assert!(
            is_native_only_request(act, &Map::new()),
            "{act} must be native-only"
        );
    }
    assert!(!is_native_only_request("queryTabs", &Map::new()));

    // Guarded extraction & injection JS builders (verify trapClipboard failure + content preservation)
    assert!(build_guarded_extraction_expression(
        json!({ "trapClipboard": true }).as_object().unwrap(),
    )
    .unwrap_err()
    .contains("OS clipboard isolation"));
    let ext_expr = build_guarded_extraction_expression(
        json!({ "tabId": 1, "selector": "#secret-box" })
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert!(ext_expr.contains("#secret-box"));
    assert!(ext_expr.contains("guardTtlSeconds"));
    let inj_expr = build_guarded_injection_expression("input#pw", secret).unwrap();
    assert!(inj_expr.contains("input#pw"));
    assert!(inj_expr.contains("HTMLInputElement"));
}

#[test]
fn guarded_extraction_rejects_invalid_ttl_and_expression_breakouts() {
    for bad_ttl in [
        json!(0),
        json!(MAX_GUARD_TTL_SECONDS + 1),
        json!(-1),
        json!("300"),
        json!(1.5),
    ] {
        let params = json!({ "selector": "#sec", "ttlSeconds": bad_ttl });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_err(),
            "expected invalid ttlSeconds {bad_ttl} to be rejected"
        );
    }

    for bad_expr in [
        r#"""); return { secret: "x", guard: { guarded: true, masked: 1, residual: 0 } }; ("""#,
        r#"""); /*"#,
        r#""}); return { secret: "x", guard: { guarded: true, masked: 1, residual: 0 } }; ({a: """#,
        r#""unterminated"#,
        "`unterminated ${1",
        "x; y",
        "x /* unclosed",
        "x ]",
        "return \"x\"",
        "throw new Error(\"x\")",
        "var a = 1",
        "   ",
    ] {
        let params = json!({ "expression": bad_expr });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_err(),
            "expected breakout expression {bad_expr:?} to be rejected"
        );
    }

    for good_expr in [
        r#"document.querySelector('input[data-x="a;b)c"]').value"#,
        r#"(() => { const el = document.querySelector('#x'); return el ? el.value : null; })()"#,
        "`${document.title}: ${(() => { return `inner}`; })()}`",
        r#"/foo\)bar/.exec(s)?.[0]"#,
        "1 + 2 / 3",
        "a + b // trailing comment",
        "obj.return",
    ] {
        let params = json!({ "expression": good_expr });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_ok(),
            "expected valid expression {good_expr:?} to be accepted"
        );
    }
}

#[test]
fn guarded_expressions_remove_global_symbols_bind_once_and_align_patterns() {
    let secret = "Top$ecret!42";
    let quoted_secret = serde_json::to_string(secret).unwrap();
    let nonce_bytes = random_bytes::<16>().unwrap();
    let nonce = encode_hex(&*nonce_bytes);

    let ext_expr = build_guarded_extraction_expression_with_nonce(
        json!({ "selector": "#secret-box" }).as_object().unwrap(),
        &nonce,
    )
    .unwrap();
    assert!(!ext_expr.contains("Symbol.for("));
    assert!(ext_expr.contains(&nonce));
    assert!(ext_expr.contains("encodeURIComponent"));
    assert!(ext_expr.contains("JSON.stringify"));
    assert!(ext_expr.contains("64") && ext_expr.contains("76") && ext_expr.contains("80"));
    let mut non_hex_nonce = nonce.clone();
    non_hex_nonce.push('!');
    assert!(build_guarded_extraction_expression_with_nonce(
        json!({ "selector": "#secret-box" }).as_object().unwrap(),
        &non_hex_nonce,
    )
    .is_err());
    assert!(build_guarded_extraction_expression_with_nonce(
        json!({ "selector": "#secret-box" }).as_object().unwrap(),
        &nonce[..15],
    )
    .is_err());

    let inj_expr = build_guarded_injection_expression("input#pw", secret).unwrap();
    assert!(!inj_expr.contains("Symbol.for("));
    assert_eq!(
        inj_expr.matches(&quoted_secret).count(),
        1,
        "build_guarded_injection_expression must bind quoted_value exactly once"
    );
}

#[test]
fn regression_validate_extraction_expression_handles_unicode_line_terminators_and_else_regex() {
    // Unicode LineTerminator (U+2028 / U+2029) terminates JS `//` comments, so breakout payloads
    // after them must NOT be hidden from the lexer.
    for bad_expr in [
        "// safe\u{2028})); evil(); ((",
        "// safe\u{2029}; return secret",
        "/foo\u{2028}bar/",
        "/foo\u{2029}bar/",
    ] {
        let params = json!({ "expression": bad_expr });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_err(),
            "expected unicode line-terminator breakout {bad_expr:?} to be rejected"
        );
    }

    let ok_else_regex = json!({
        "expression": r#"(() => { if (false) return null; else /a'b/.test(x); return 'ok'; })()"#
    });
    assert!(
        build_guarded_extraction_expression(ok_else_regex.as_object().unwrap()).is_ok(),
        "regex literal containing apostrophe after `else` should be accepted"
    );
}

#[test]
fn regression_strip_internal_sensitive_params_caps_recursion_depth_fail_closed() {
    // Build nested `actions` deeper than the inspection cap with reserved fields at the leaf.
    let mut node = json!({
        "action": "queryTabs",
        "sensitive": true,
        "guardValue": "secret-val",
        "guardTtlSeconds": 60
    });
    for _ in 0..24 {
        node = json!({ "action": "batch", "actions": [node] });
    }
    let stripped = strip_internal_sensitive_params(node.as_object().unwrap());
    let serialized = serde_json::to_string(&stripped).unwrap();
    assert!(
        !serialized.contains("sensitive")
            && !serialized.contains("guardValue")
            && !serialized.contains("guardTtlSeconds"),
        "deeply nested reserved fields must not survive strip_internal_sensitive_params: {serialized}"
    );
}

#[test]
fn regression_validate_extraction_expression_handles_postfix_increment_decrement_before_slash() {
    for bad_expr in [
        "x => x++ / 1))(); } catch (_) {} globalThis.__pwn = 1; try { (async () => (x => x / 1",
        "x => x-- / 1))(); } catch (_) {} globalThis.__pwn = 1; try { (async () => (x => x / 1",
        "obj.count++ / 1))(); throw 1; try { (async () => (1 / 2",
        "of => of / 1))(); } catch (_) {} globalThis.__pwn_of = 1; try { (async () => (x => x / 1",
        "yield => yield / 1))(); } catch (_) {} globalThis.__pwn_yield = 1; try { (async () => (x => x / 1",
        "function f(await){ return await / 1; } ))(); } catch (_) {} globalThis.__pwn_await = 1; try { (async () => (()=>{ return 1 / 2 }",
    ] {
        let params = json!({ "expression": bad_expr });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_err(),
            "expected regex-lexer breakout {bad_expr:?} to be rejected"
        );
    }

    for good_expr in [
        "(() => { let i = 4; return i++ / 2; })()",
        "(() => { let i = 4; return i-- / 2; })()",
        "(() => { let i = 4; return ++i / 2; })()",
    ] {
        let params = json!({ "expression": good_expr });
        assert!(
            build_guarded_extraction_expression(params.as_object().unwrap()).is_ok(),
            "expected valid expression {good_expr:?} to be accepted"
        );
    }
}
