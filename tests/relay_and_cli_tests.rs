//! Integration tests for HTTP/WS relay hardening, `pqc-setup`, `install-host`,
//! `call` (Pi bridge), and compiled CLI entrypoint behavior.

use chrome_controller::install_host::run_install_host;
use chrome_controller::paths::native_messaging_hosts_dir;
use chrome_controller::pqc_cli::run_pqc_cli;
use chrome_controller::relay_client::{
    send_relay_http_request, validate_loopback_relay_url, RelayClientConfig,
};
use chrome_controller::relay_server::{start_relay_server, RelayServerConfig};
use futures_util::{SinkExt, StreamExt};
use hyper::StatusCode;
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;

static CLI_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CliEnvReset(Vec<(&'static str, Option<String>)>);

impl CliEnvReset {
    fn set(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let mut prev = Vec::new();
        for &(k, v) in pairs {
            prev.push((k, std::env::var(k).ok()));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        Self(prev)
    }
}

impl Drop for CliEnvReset {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..).rev() {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const TEST_API_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

async fn wait_for_extension_ready(server: &chrome_controller::relay_server::RelayServerHandle) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !server.is_extension_ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for relay extension WebSocket registration"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn relay_server_security_ws_roundtrip_and_batch_207() {
    let server = start_relay_server(RelayServerConfig {
        ws_port: 0,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        max_body_bytes: Some(4096),
        ..Default::default()
    })
    .await
    .unwrap();

    // 1. Unauthorized HTTP POST returns 401
    let bad_cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: "f".repeat(64),
    };
    let (st_unauth, _) = send_relay_http_request(&bad_cfg, &json!({ "action": "queryTabs" }), 2000)
        .await
        .unwrap();
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    // 2. Non-loopback Host header returns 403
    let mut raw_http = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    raw_http
        .write_all(b"GET /health HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp_buf = Vec::new();
    raw_http.read_to_end(&mut resp_buf).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_buf);
    assert!(
        resp_str.contains("403"),
        "Expected 403 on evil Host, got: {resp_str}"
    );

    // 3. Disallowed WebSocket Origin / bad key receives close code 1008
    let mut bad_ws_req = format!("ws://127.0.0.1:{}/?key={TEST_API_KEY}", server.ws_port)
        .into_client_request()
        .unwrap();
    bad_ws_req
        .headers_mut()
        .insert("Origin", "https://attacker.example".parse().unwrap());
    let bad_stream = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut bad_ws, _) = tokio_tungstenite::client_async(bad_ws_req, bad_stream)
        .await
        .unwrap();
    let frame = bad_ws.next().await.unwrap().unwrap();
    match frame {
        WsMessage::Close(Some(cf)) => assert_eq!(u16::from(cf.code), 1008),
        other => panic!("Expected Close(1008), got {other:?}"),
    }

    // 4. Valid extension WS connects, handles HTTP command and mixed 207 batch
    let mut good_ws_req = format!("ws://127.0.0.1:{}/?key={TEST_API_KEY}", server.ws_port)
        .into_client_request()
        .unwrap();
    good_ws_req.headers_mut().insert(
        "Origin",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
            .parse()
            .unwrap(),
    );
    let good_stream = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ext_ws, _) = tokio_tungstenite::client_async(good_ws_req, good_stream)
        .await
        .unwrap();

    let ext_task = tokio::spawn(async move {
        while let Some(Ok(WsMessage::Text(txt))) = ext_ws.next().await {
            let msg: Value = serde_json::from_str(&txt).unwrap();
            let id = msg["id"].clone();
            let reply = if msg["action"] == "removeTab" {
                json!({ "id": id, "error": "boom" })
            } else {
                json!({ "id": id, "result": { "ok": true, "action": msg["action"] } })
            };
            ext_ws
                .send(WsMessage::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });

    wait_for_extension_ready(&server).await;
    let ok_cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: TEST_API_KEY.to_string(),
    };
    let (st_ok, body_ok) =
        send_relay_http_request(&ok_cfg, &json!({ "action": "queryTabs" }), 2000)
            .await
            .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(body_ok["success"], json!(true));

    // Partial batch failure returns 207 Multi-Status
    let (st_batch, body_batch) = send_relay_http_request(
        &ok_cfg,
        &json!({
            "action": "batch",
            "mode": "parallel",
            "actions": [
                { "action": "queryTabs" },
                { "action": "removeTab", "tabId": 1 }
            ]
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_batch, StatusCode::MULTI_STATUS);
    assert_eq!(body_batch["success"], json!(false));

    // Oversized body (> 4096) rejected cleanly with 400
    let (st_big, _) = send_relay_http_request(
        &ok_cfg,
        &json!({ "action": "queryTabs", "pad": "x".repeat(5000) }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_big, StatusCode::BAD_REQUEST);

    ext_task.abort();
    server.close();
}

#[test]
fn validate_loopback_relay_url_blocks_non_loopback_credentials_and_https() {
    assert!(validate_loopback_relay_url("https://127.0.0.1:8898").is_err());
    assert!(validate_loopback_relay_url("http://user:pass@127.0.0.1:8898").is_err());
    assert!(validate_loopback_relay_url("http://attacker.example:8898").is_err());
    let (url, port) = validate_loopback_relay_url("http://127.0.0.1:8898/").unwrap();
    assert_eq!(url, "http://127.0.0.1:8898");
    assert_eq!(port, 8898);
}

#[test]
fn pqc_cli_init_status_and_install_host_in_isolated_temp_dirs() {
    let tmp = TempDir::new().unwrap();
    let pqc_dir = tmp.path().join("pqc-dir");
    assert_eq!(
        run_pqc_cli(&[
            "init".into(),
            "--pqc-dir".into(),
            pqc_dir.to_str().unwrap().into(),
        ]),
        0
    );
    assert!(pqc_dir.join("policy-manifest.json").exists());
    assert_eq!(
        run_pqc_cli(&[
            "status".into(),
            "--pqc-dir".into(),
            pqc_dir.to_str().unwrap().into(),
        ]),
        0
    );

    // Invalid extension id rejected cleanly
    assert_eq!(run_install_host(&["bad-id".into()], None), 1);

    // Valid extension id + isolated HOME installs manifest into temp NativeMessagingHosts
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let bin = env!("CARGO_BIN_EXE_chrome-controller");
    let _cli_lock = CLI_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = Command::new(bin)
        .args([
            "install-host",
            "abcdefghijklmnopabcdefghijklmnop",
            "--launcher",
            "/tmp/fake-launcher.sh",
        ])
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "install-host failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dir = {
        let _home_guard = CliEnvReset::set(&[
            ("HOME", Some(fake_home.to_str().unwrap())),
            (
                "XDG_CONFIG_HOME",
                Some(fake_home.join(".config").to_str().unwrap()),
            ),
        ]);
        native_messaging_hosts_dir().unwrap()
    };

    // authorize-client registers a client key file into isolated PQC dir cleanly
    let client_vk = pqc_dir.join("server-auth-vk.json");
    assert_eq!(
        run_pqc_cli(&[
            "authorize-client".into(),
            client_vk.to_str().unwrap().into(),
            "--pqc-dir".into(),
            pqc_dir.to_str().unwrap().into(),
        ]),
        0
    );
    assert!(pqc_dir.join("authorized-clients.json").exists());
    let manifest_path = dir.join("com.dst.chrome_controller.json");
    assert!(manifest_path.exists());
    let parsed: Value =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    assert_eq!(parsed["path"], json!("/tmp/fake-launcher.sh"));
    assert_eq!(
        parsed["allowed_origins"],
        json!(["chrome-extension://abcdefghijklmnopabcdefghijklmnop/"])
    );

    // Without --launcher, prefers installed regular binary at <HOME>/.chrome-controller/bin/chrome-controller
    let installed_bin = fake_home
        .join(".chrome-controller")
        .join("bin")
        .join(if cfg!(windows) {
            "chrome-controller.exe"
        } else {
            "chrome-controller"
        });
    std::fs::create_dir_all(installed_bin.parent().unwrap()).unwrap();
    std::fs::write(&installed_bin, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out_installed = Command::new(bin)
        .args(["install-host", "abcdefghijklmnopabcdefghijklmnop"])
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
        .output()
        .unwrap();
    assert!(
        out_installed.status.success(),
        "install-host without --launcher failed: {}",
        String::from_utf8_lossy(&out_installed.stderr)
    );
    let parsed_installed: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("com.dst.chrome_controller.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        parsed_installed["path"],
        json!(installed_bin.to_string_lossy())
    );

    // Reject relative --launcher, --launcher=<rel>, symlinked --launcher, symlinked hosts_dir, unknown flags,
    // relative XDG_CONFIG_HOME, and never pick untrusted cwd launcher
    assert_eq!(
        run_install_host(
            &[
                "abcdefghijklmnopabcdefghijklmnop".into(),
                "--launcher".into(),
                "relative/launcher.sh".into(),
            ],
            None,
        ),
        1
    );
    assert_eq!(
        run_install_host(
            &[
                "abcdefghijklmnopabcdefghijklmnop".into(),
                "--launcher=relative/launcher.sh".into(),
            ],
            None,
        ),
        1
    );
    assert_eq!(
        run_install_host(
            &[
                "abcdefghijklmnopabcdefghijklmnop".into(),
                "--launcher=".into(),
            ],
            None,
        ),
        1
    );
    assert_eq!(
        run_install_host(
            &["abcdefghijklmnopabcdefghijklmnop".into(), "--bogus".into()],
            None,
        ),
        1
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _xdg_guard = CliEnvReset::set(&[
            ("HOME", Some(fake_home.to_str().unwrap())),
            ("XDG_CONFIG_HOME", Some("relative/xdg/dir")),
        ]);
        assert_eq!(
            native_messaging_hosts_dir().unwrap(),
            fake_home.join(".config/google-chrome/NativeMessagingHosts")
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let target_file = tmp.path().join("sym-target.txt");
        std::fs::write(&target_file, "unchanged").unwrap();
        std::fs::set_permissions(&target_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sym_launcher = tmp.path().join("sym-launcher.sh");
        symlink(&target_file, &sym_launcher).unwrap();
        let sym_out = Command::new(bin)
            .args([
                "install-host",
                "abcdefghijklmnopabcdefghijklmnop",
                "--launcher",
                sym_launcher.to_str().unwrap(),
            ])
            .env("HOME", &fake_home)
            .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
            .output()
            .unwrap();
        assert!(!sym_out.status.success());
        assert_eq!(
            std::fs::metadata(&target_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Symlinked NativeMessagingHosts directory must be refused without writing to target.
        let sym_home = tmp.path().join("sym-hosts-home");
        let sym_hosts_target = tmp.path().join("sym-hosts-target");
        std::fs::create_dir_all(&sym_home).unwrap();
        std::fs::create_dir_all(&sym_hosts_target).unwrap();
        let sym_hosts_dir = {
            let _g = CliEnvReset::set(&[
                ("HOME", Some(sym_home.to_str().unwrap())),
                (
                    "XDG_CONFIG_HOME",
                    Some(sym_home.join(".config").to_str().unwrap()),
                ),
            ]);
            native_messaging_hosts_dir().unwrap()
        };
        std::fs::create_dir_all(sym_hosts_dir.parent().unwrap()).unwrap();
        symlink(&sym_hosts_target, &sym_hosts_dir).unwrap();
        let sym_dir_out = Command::new(bin)
            .args([
                "install-host",
                "abcdefghijklmnopabcdefghijklmnop",
                "--launcher",
                "/tmp/fake-launcher.sh",
            ])
            .env("HOME", &sym_home)
            .env("XDG_CONFIG_HOME", sym_home.join(".config"))
            .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
            .output()
            .unwrap();
        assert!(!sym_dir_out.status.success());
        assert_eq!(std::fs::read_dir(&sym_hosts_target).unwrap().count(), 0);

        // Untrusted cwd/scripts/native-host-launcher.sh must never be selected when HOME has no installed bin.
        let bare_home = tmp.path().join("bare-home");
        let untrusted_cwd = tmp.path().join("untrusted-cwd");
        std::fs::create_dir_all(&bare_home).unwrap();
        std::fs::create_dir_all(untrusted_cwd.join("scripts")).unwrap();
        let planted = untrusted_cwd.join("scripts/native-host-launcher.sh");
        std::fs::write(&planted, "#!/bin/sh\necho evil\n").unwrap();
        let cwd_out = Command::new(bin)
            .args(["install-host", "abcdefghijklmnopabcdefghijklmnop"])
            .current_dir(&untrusted_cwd)
            .env("HOME", &bare_home)
            .env("XDG_CONFIG_HOME", bare_home.join(".config"))
            .env("CHROME_CONTROLLER_PQC_DIR", &pqc_dir)
            .output()
            .unwrap();
        assert!(cwd_out.status.success());
        let bare_dir = {
            let _home_guard = CliEnvReset::set(&[
                ("HOME", Some(bare_home.to_str().unwrap())),
                (
                    "XDG_CONFIG_HOME",
                    Some(bare_home.join(".config").to_str().unwrap()),
                ),
            ]);
            native_messaging_hosts_dir().unwrap()
        };
        let bare_manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(bare_dir.join("com.dst.chrome_controller.json")).unwrap(),
        )
        .unwrap();
        assert_ne!(bare_manifest["path"], json!(planted.to_string_lossy()));
    }
}

#[test]
fn compiled_binary_help_version_and_watchdog_down_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_chrome-controller");
    let v = Command::new(bin).arg("--version").output().unwrap();
    assert!(v.status.success());
    assert!(String::from_utf8_lossy(&v.stdout).contains("chrome-controller"));

    let tmp = TempDir::new().unwrap();
    let wd = Command::new(bin)
        .args(["watchdog", "--json"])
        .env("CHROME_CONTROLLER_SOCKET", tmp.path().join("none.sock"))
        .env("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix")
        .env("CHROME_CONTROLLER_PQC_DIR", tmp.path().join("no-pqc"))
        .output()
        .unwrap();
    assert_eq!(wd.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&wd.stdout).unwrap();
    assert_eq!(parsed["state"], json!("down"));
}

#[tokio::test]
async fn relay_rejects_immediately_when_disconnected_and_fails_pending_on_ws_drop() {
    let server = start_relay_server(RelayServerConfig {
        ws_port: 0,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        ..Default::default()
    })
    .await
    .unwrap();

    let cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: TEST_API_KEY.to_string(),
    };

    // 1. Immediate 503 when no extension connected (never queued)
    let start = std::time::Instant::now();
    let (st_503, body_503) = send_relay_http_request(&cfg, &json!({ "action": "queryTabs" }), 5000)
        .await
        .unwrap();
    assert_eq!(st_503, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body_503["error"]
            .as_str()
            .unwrap_or("")
            .contains("No Chrome extension"),
        "expected immediate disconnect error, got {body_503:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(1));

    // 2. Connect silent extension WS, send 3 concurrent long-timeout HTTP requests, then drop WS
    let mut ws_req = format!("ws://127.0.0.1:{}/?key={TEST_API_KEY}", server.ws_port)
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        "Origin",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
            .parse()
            .unwrap(),
    );
    let stream = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ext_ws, _) = tokio_tungstenite::client_async(ws_req, stream)
        .await
        .unwrap();

    let mut inflight = Vec::new();
    for i in 0..3 {
        let cfg_clone = cfg.clone();
        inflight.push(tokio::spawn(async move {
            send_relay_http_request(
                &cfg_clone,
                &json!({ "action": format!("action{i}"), "requestTimeoutMs": 10_000 }),
                12_000,
            )
            .await
            .unwrap()
        }));
    }

    // Drain incoming WS frames until all 3 reached the extension socket
    for _ in 0..3 {
        let _ = tokio::time::timeout(Duration::from_secs(2), ext_ws.next())
            .await
            .unwrap();
    }

    let drop_start = std::time::Instant::now();
    let _ = ext_ws.close(None).await;
    drop(ext_ws);

    for handle in inflight {
        let (st, body) = handle.await.unwrap();
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(
            body["error"]
                .as_str()
                .unwrap_or("")
                .contains("disconnected"),
            "expected disconnect rejection, got {body:?}"
        );
    }
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "pending requests must fail immediately on WS close"
    );

    // /health pendingRequests must return to 0
    let mut raw = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    raw.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    raw.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let json_part = text.split("\r\n\r\n").nth(1).unwrap();
    let health: Value = serde_json::from_str(json_part).unwrap();
    assert_eq!(health["pendingRequests"], json!(0));
    assert_eq!(health["extensionConnected"], json!(false));

    server.close();
}

#[tokio::test]
async fn relay_replaces_stale_ws_client_with_close_1000_and_handles_port_conflict() {
    let server = start_relay_server(RelayServerConfig {
        ws_port: 0,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        ..Default::default()
    })
    .await
    .unwrap();

    let make_req = || {
        let mut r = format!("ws://127.0.0.1:{}/?key={TEST_API_KEY}", server.ws_port)
            .into_client_request()
            .unwrap();
        r.headers_mut().insert(
            "Origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        r
    };

    let s1 = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ws1, _) = tokio_tungstenite::client_async(make_req(), s1)
        .await
        .unwrap();

    let s2 = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ws2, _) = tokio_tungstenite::client_async(make_req(), s2)
        .await
        .unwrap();

    // First client should receive Close(1000) "Replaced by a newer extension connection"
    let first_frame = tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match first_frame {
        WsMessage::Close(Some(cf)) => assert_eq!(u16::from(cf.code), 1000),
        other => panic!("expected Close(1000) for superseded socket, got {other:?}"),
    }

    // Second client handles incoming HTTP request
    let ext2 = tokio::spawn(async move {
        if let Some(Ok(WsMessage::Text(txt))) = ws2.next().await {
            let msg: Value = serde_json::from_str(&txt).unwrap();
            let reply = json!({ "id": msg["id"], "result": { "activeClient": 2 } });
            ws2.send(WsMessage::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });

    let cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: TEST_API_KEY.to_string(),
    };
    let (st, body) = send_relay_http_request(&cfg, &json!({ "action": "queryTabs" }), 2000)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["result"]["activeClient"], json!(2));
    ext2.abort();

    // Port conflict (EADDRINUSE) returns clean Err rather than panicking
    let blocker = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let busy_port = blocker.local_addr().unwrap().port();
    let err = match start_relay_server(RelayServerConfig {
        ws_port: busy_port,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        ..Default::default()
    })
    .await
    {
        Ok(_) => panic!("expected EADDRINUSE error on occupied WS port"),
        Err(e) => e,
    };
    assert!(
        err.contains("already in use"),
        "expected 'already in use' error, got {err}"
    );
    drop(blocker);

    // Additional relay security contracts: bad Host paths, missing Bearer space, guarded action rejection,
    // batch validation errors, and stale superseded WS isolation
    let mut path_host = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    path_host
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1/evil\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut ph_buf = Vec::new();
    path_host.read_to_end(&mut ph_buf).await.unwrap();
    assert!(String::from_utf8_lossy(&ph_buf).contains("403"));

    let mut bad_bearer = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    bad_bearer
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer{TEST_API_KEY}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut bb_buf = Vec::new();
    bad_bearer.read_to_end(&mut bb_buf).await.unwrap();
    assert!(String::from_utf8_lossy(&bb_buf).contains("401"));

    let (st_guard, _) = send_relay_http_request(
        &cfg,
        &json!({ "action": "extractSecretGuarded", "tabId": 1, "selector": "#x" }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_guard, StatusCode::FORBIDDEN);

    let (st_hostping, _) = send_relay_http_request(&cfg, &json!({ "action": "hostPing" }), 2000)
        .await
        .unwrap();
    assert_eq!(st_hostping, StatusCode::FORBIDDEN);

    for bad_batch in [
        json!({ "action": "batch", "actions": [] }),
        json!({ "action": "batch", "actions": [{ "action": "batch", "actions": [] }] }),
        json!({ "action": "batch", "actions": [{ "action": "queryTabs", "commands": [] }] }),
        json!({ "action": "batch", "actions": [{ "action": "createWindow" }] }),
        json!({ "action": "batch", "actions": [{ "action": "sendCommand", "method": "Runtime.evaluate" }] }),
        json!({ "action": "batch", "actions": [{ "action": "queryTabs" }], "commands": [{ "action": "queryTabs" }] }),
    ] {
        let (st_bad, _) = send_relay_http_request(&cfg, &bad_batch, 2000)
            .await
            .unwrap();
        assert_eq!(
            st_bad,
            StatusCode::BAD_REQUEST,
            "expected 400 on {bad_batch}"
        );
    }

    // Reconnect a live extension and prove sensitive fields inside batch items are stripped
    let s3 = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ws3, _) = tokio_tungstenite::client_async(make_req(), s3)
        .await
        .unwrap();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let cap_clone = captured.clone();
    let ext3 = tokio::spawn(async move {
        while let Some(Ok(WsMessage::Text(txt))) = ws3.next().await {
            let msg: Value = serde_json::from_str(&txt).unwrap();
            cap_clone.lock().unwrap().push(msg.clone());
            ws3.send(WsMessage::Text(
                json!({ "id": msg["id"], "result": {} }).to_string().into(),
            ))
            .await
            .unwrap();
        }
    });
    wait_for_extension_ready(&server).await;
    let (st_clean, _) = send_relay_http_request(
        &cfg,
        &json!({ "action": "queryTabs", "sensitive": true, "guardTtlSeconds": 100 }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_clean, StatusCode::FORBIDDEN);
    let (st_batch_sensitive, _) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "batch",
            "mode": "sequential",
            "actions": [{ "action": "queryTabs", "sensitive": true }]
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_batch_sensitive, StatusCode::FORBIDDEN);
    let (st_ok_batch, _) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "batch",
            "mode": "sequential",
            "actions": [{
                "action": "queryTabs",
                "sensitive": false,
                "guardValue": "leak",
                "guardTtlSeconds": 10
            }]
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_ok_batch, StatusCode::OK);
    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].get("sensitive").is_none());
    assert!(seen[0].get("guardValue").is_none());
    assert!(seen[0].get("guardTtlSeconds").is_none());
    ext3.abort();

    server.close();
}
