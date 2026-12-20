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
    for bad_video in [
        json!({ "action": "captureVideo", "tabId": 1, "fps": 999, "duration": 999 }),
        json!({ "action": "captureVideo", "tabId": 1, "fps": 30, "duration": 60 }),
        json!({ "action": "captureVideo", "tabId": 1, "fps": 0.1, "duration": 1 }),
    ] {
        let (st_bad_video, _) = send_relay_http_request(&cfg, &bad_video, 2000)
            .await
            .unwrap();
        assert_eq!(
            st_bad_video,
            StatusCode::BAD_REQUEST,
            "expected 400 on connected relay for {bad_video}"
        );
    }
    let (st_bad_batch_video, bad_batch_body) = send_relay_http_request(
        &cfg,
        &json!({ "action": "batch", "actions": [{ "action": "captureVideo", "tabId": 1, "fps": 30, "duration": 60 }] }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(
        st_bad_batch_video,
        StatusCode::MULTI_STATUS,
        "{bad_batch_body:?}"
    );
    assert_eq!(
        bad_batch_body.get("success"),
        Some(&json!(false)),
        "{bad_batch_body:?}"
    );
    assert!(
        bad_batch_body
            .get("results")
            .and_then(|v| v.get(0))
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Invalid captureVideo frame count 1800"),
        "{bad_batch_body:?}"
    );
    assert!(
        captured.lock().unwrap().is_empty(),
        "invalid captureVideo requests must never be forwarded to Chrome"
    );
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
    let (st_batch_guard, _) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "batch",
            "mode": "sequential",
            "actions": [{
                "action": "queryTabs",
                "guardValue": "leak"
            }]
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_batch_guard, StatusCode::FORBIDDEN);
    let (st_ok_batch, _) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "batch",
            "mode": "sequential",
            "actions": [{
                "action": "queryTabs",
                "sensitive": false,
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

#[test]
fn compiled_binary_mcp_and_relay_help() {
    let bin = env!("CARGO_BIN_EXE_chrome-controller");
    for sub in ["mcp", "relay", "server"] {
        let out = Command::new(bin).args([sub, "--help"]).output().unwrap();
        assert!(out.status.success(), "{sub} --help exited {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Usage:"),
            "{sub} --help missing Usage: {stdout}"
        );
        let short = Command::new(bin).args([sub, "-h"]).output().unwrap();
        assert!(short.status.success(), "{sub} -h exited {:?}", short.status);
    }
}

#[tokio::test]
async fn relay_server_replaces_ws_fails_only_old_pending_and_ignores_stale_reply() {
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
    wait_for_extension_ready(&server).await;

    let cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: TEST_API_KEY.to_string(),
    };

    let cfg_a = cfg.clone();
    let req_a = tokio::spawn(async move {
        send_relay_http_request(
            &cfg_a,
            &json!({ "action": "queryTabs", "requestTimeoutMs": 10_000 }),
            12_000,
        )
        .await
        .unwrap()
    });

    let msg_a_txt = match tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        WsMessage::Text(t) => t,
        other => panic!("expected text frame on ws1, got {other:?}"),
    };
    let msg_a: Value = serde_json::from_str(&msg_a_txt).unwrap();
    let id_a = msg_a["id"].as_u64().unwrap();

    // Connect ws2 while ws1 stays open -> req_a MUST fail immediately without waiting 10s!
    let s2 = TcpStream::connect(("127.0.0.1", server.ws_port))
        .await
        .unwrap();
    let (mut ws2, _) = tokio_tungstenite::client_async(make_req(), s2)
        .await
        .unwrap();

    let replace_start = std::time::Instant::now();
    let (st_a, body_a) = tokio::time::timeout(Duration::from_secs(2), req_a)
        .await
        .expect("old WS request must fail immediately when replaced")
        .unwrap();
    assert_eq!(st_a, StatusCode::BAD_REQUEST);
    assert!(
        body_a["error"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("disconnected"),
        "unexpected error for replaced WS request: {body_a:?}"
    );
    assert!(replace_start.elapsed() < Duration::from_secs(2));

    // Send req_b on ws2; spoofed reply from ws1 with id_b must be ignored, ws2 reply wins.
    let cfg_b = cfg.clone();
    let req_b = tokio::spawn(async move {
        send_relay_http_request(&cfg_b, &json!({ "action": "queryTabs" }), 4_000)
            .await
            .unwrap()
    });
    let msg_b_txt = match tokio::time::timeout(Duration::from_secs(2), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        WsMessage::Text(t) => t,
        other => panic!("expected text frame on ws2, got {other:?}"),
    };
    let msg_b: Value = serde_json::from_str(&msg_b_txt).unwrap();
    let id_b = msg_b["id"].as_u64().unwrap();
    assert_ne!(id_a, id_b);

    let _ = ws1
        .send(WsMessage::Text(
            json!({ "id": id_b, "result": { "from": "stale-ws1" } })
                .to_string()
                .into(),
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    ws2.send(WsMessage::Text(
        json!({ "id": id_b, "result": { "from": "active-ws2" } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();

    let (st_b, body_b) = req_b.await.unwrap();
    assert_eq!(st_b, StatusCode::OK);
    assert_eq!(body_b["result"]["from"], json!("active-ws2"));

    server.close();
}

#[tokio::test]
async fn relay_server_rejects_empty_action_disallowed_cdp_over_cap_typing_and_invalid_utf8_binary()
{
    use chrome_controller::chrome_wait::DEFAULT_CHROME_WAIT_MS;
    use chrome_controller::relay_server::DEFAULT_TIMEOUT_MS;

    assert_eq!(DEFAULT_TIMEOUT_MS, DEFAULT_CHROME_WAIT_MS);

    let server = start_relay_server(RelayServerConfig {
        ws_port: 0,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        ..Default::default()
    })
    .await
    .unwrap();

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
    let (mut ws, _) = tokio_tungstenite::client_async(ws_req, stream)
        .await
        .unwrap();
    wait_for_extension_ready(&server).await;

    let ext_task = tokio::spawn(async move {
        while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
            let msg: Value = serde_json::from_str(&txt).unwrap();
            if msg["action"] == "sendCommand" && msg["method"] == "Input.insertText" {
                // Inject an invalid UTF-8 binary frame before replying validly!
                ws.send(WsMessage::Binary(vec![0xff, 0xfe, 0xfd].into()))
                    .await
                    .unwrap();
            }
            ws.send(WsMessage::Text(
                json!({ "id": msg["id"], "result": { "ok": true } })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        }
    });

    let cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{}", server.http_port),
        http_port: server.http_port,
        api_key: TEST_API_KEY.to_string(),
    };

    let (st_empty, _) = send_relay_http_request(&cfg, &json!({ "action": "" }), 2000)
        .await
        .unwrap();
    assert_eq!(st_empty, StatusCode::BAD_REQUEST);

    for blocked in [
        "Network.getCookies",
        " Network.getCookies ",
        "Browser.close",
        "DOM.setFileInputFiles",
    ] {
        let (st_cdp, _) = send_relay_http_request(
            &cfg,
            &json!({ "action": "sendCommand", "tabId": 1, "method": blocked }),
            2000,
        )
        .await
        .unwrap();
        assert_eq!(st_cdp, StatusCode::FORBIDDEN, "must block CDP {blocked:?}");
    }

    let (st_ws_method, _) = send_relay_http_request(
        &cfg,
        &json!({ "action": "sendCommand", "tabId": 1, "method": "   " }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_ws_method, StatusCode::BAD_REQUEST);

    // Over-cap animated typing is rejected cleanly before hitting Chrome via chrome_wait_ms
    let (st_typing, body_typing) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "sendCommand",
            "tabId": 1,
            "method": "Input.insertText",
            "commandParams": { "text": "x".repeat(5000), "animateTyping": true }
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_typing, StatusCode::BAD_REQUEST);
    assert!(
        body_typing["error"]
            .as_str()
            .unwrap_or("")
            .contains("120000"),
        "expected chrome_wait_ms over-cap error, got {body_typing:?}"
    );

    // Valid short animated typing survives preceding invalid UTF-8 binary frame
    let (st_ok, _) = send_relay_http_request(
        &cfg,
        &json!({
            "action": "sendCommand",
            "tabId": 1,
            "method": "Input.insertText",
            "commandParams": { "text": "hi", "animateTyping": true }
        }),
        2000,
    )
    .await
    .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    ext_task.abort();
    server.close();
}

#[tokio::test]
async fn relay_client_url_validation_discovery_matching_and_limited_response() {
    use chrome_controller::discovery::{current_iso8601_utc, write_discovery, DiscoveryInfo};
    use chrome_controller::relay_client::{
        resolve_mcp_relay_config, resolve_pi_relay_config, MAX_RELAY_RESPONSE_BYTES,
    };

    for bad_url in [
        "http://127.0.0.1:0",
        "http://127.0.0.1:8898/extra",
        "http://127.0.0.1:8898/?q=1",
        "http://127.0.0.1:8898/#frag",
        "http://127.0.0.1:8898/?",
        "http://127.0.0.1:8898/#",
    ] {
        assert!(
            validate_loopback_relay_url(bad_url).is_err(),
            "must reject {bad_url}"
        );
    }

    const {
        assert!(MAX_RELAY_RESPONSE_BYTES >= 16 * 1024 * 1024);
    }

    let tmp = TempDir::new().unwrap();
    let _cli_lock = CLI_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = CliEnvReset::set(&[
        ("HOME", Some(tmp.path().to_str().unwrap())),
        ("CHROME_CONTROLLER_INSTANCE", Some("harmony-test")),
        ("CHROME_CONTROLLER_URL", None),
        ("CHROME_CONTROLLER_API_KEY", None),
        ("HTTP_PORT", None),
        ("API_KEY", None),
    ]);
    let disc_key = "d".repeat(48);
    write_discovery(
        "harmony-test",
        DiscoveryInfo {
            http_port: 19123,
            ws_port: 19124,
            api_key: disc_key.clone(),
            pid: std::process::id(),
            started_at: current_iso8601_utc(),
        },
    )
    .unwrap();

    // localhost and [::1] match discovery by loopback port
    for url in ["http://localhost:19123", "http://[::1]:19123"] {
        let _u = CliEnvReset::set(&[("CHROME_CONTROLLER_URL", Some(url))]);
        let mcp_cfg = resolve_mcp_relay_config().unwrap();
        let pi_cfg = resolve_pi_relay_config().unwrap();
        assert_eq!(mcp_cfg, pi_cfg);
        assert_eq!(mcp_cfg.http_port, 19123);
        assert_eq!(mcp_cfg.api_key, disc_key);
    }

    // API key alone falls back to discovery.http_port (not hardcoded 8898)
    let explicit_key = "e".repeat(48);
    {
        let _k = CliEnvReset::set(&[("CHROME_CONTROLLER_API_KEY", Some(&explicit_key))]);
        let mcp_cfg = resolve_mcp_relay_config().unwrap();
        let pi_cfg = resolve_pi_relay_config().unwrap();
        assert_eq!(mcp_cfg, pi_cfg);
        assert_eq!(mcp_cfg.http_port, 19123);
        assert_eq!(mcp_cfg.api_key, explicit_key);
    }

    // Invalid HTTP_PORT is rejected cleanly via parse_relay_port
    {
        let _p = CliEnvReset::set(&[("HTTP_PORT", Some("0"))]);
        assert!(resolve_mcp_relay_config().is_err());
        assert!(resolve_pi_relay_config().is_err());
    }
    {
        let _p = CliEnvReset::set(&[("HTTP_PORT", Some("99999"))]);
        assert!(resolve_mcp_relay_config().is_err());
        assert!(resolve_pi_relay_config().is_err());
    }
}

#[cfg(unix)]
#[test]
fn discovery_rejects_symlinks_and_protects_target_permissions() {
    use chrome_controller::discovery::{
        current_iso8601_utc, read_discovery_in, write_discovery_in, DiscoveryInfo,
    };
    use std::os::unix::fs::{symlink, PermissionsExt};

    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link_dir = tmp.path().join("link");
    symlink(&real_dir, &link_dir).unwrap();

    let info = DiscoveryInfo {
        http_port: 8898,
        ws_port: 8899,
        api_key: "a".repeat(48),
        pid: std::process::id(),
        started_at: current_iso8601_utc(),
    };
    assert!(write_discovery_in(&link_dir, "test", info.clone()).is_err());
    assert_eq!(
        std::fs::metadata(&real_dir).unwrap().permissions().mode() & 0o777,
        0o755,
        "symlink target directory permissions must remain untouched"
    );

    // Real dir with loose perms is tightened via fchmod
    write_discovery_in(&real_dir, "test", info.clone()).unwrap();
    assert_eq!(
        std::fs::metadata(&real_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(read_discovery_in(&real_dir, "test"), Some(info));

    // Symlinked discovery file is rejected
    let secret_file = tmp.path().join("secret.json");
    std::fs::write(&secret_file, "{}").unwrap();
    std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sym_disc = real_dir.join("sym.json");
    symlink(&secret_file, &sym_disc).unwrap();
    assert!(read_discovery_in(&real_dir, "sym").is_none());
}

#[tokio::test]
async fn relay_server_header_read_timeout_and_body_io_error_distinction() {
    let server = start_relay_server(RelayServerConfig {
        ws_port: 0,
        http_port: 0,
        api_key: Some(TEST_API_KEY.to_string()),
        write_discovery_file: false,
        max_body_bytes: Some(1024),
        ..Default::default()
    })
    .await
    .unwrap();

    // Truncated body (Content-Length 100, only 5 bytes sent then FIN) must NOT claim "exceeds 1024 bytes".
    let mut trunc = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    trunc
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {TEST_API_KEY}\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{abc"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    trunc.shutdown().await.unwrap();
    let mut buf = Vec::new();
    trunc.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.contains("400"),
        "expected 400 on truncated body, got: {text}"
    );
    assert!(
        !text.contains("exceeds 1024 bytes"),
        "body I/O error must not be misreported as LengthLimitError: {text}"
    );

    // Keep an idle HTTP connection and a slow-header connection open, then verify close() returns promptly.
    let mut slow = TcpStream::connect(("127.0.0.1", server.http_port))
        .await
        .unwrap();
    slow.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n")
        .await
        .unwrap();
    server.close();
    let mut slow_buf = Vec::new();
    let res = tokio::time::timeout(Duration::from_secs(2), slow.read_to_end(&mut slow_buf)).await;
    assert!(
        res.is_ok(),
        "close() must terminate open slow HTTP connections"
    );
}

#[tokio::test]
async fn relay_client_rejects_oversized_response_body() {
    use chrome_controller::relay_client::MAX_RELAY_RESPONSE_BYTES;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = s.read(&mut req_buf).await;
            let total = MAX_RELAY_RESPONSE_BYTES + 128;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
            );
            if s.write_all(hdr.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b'a'; 64 * 1024];
            let mut sent = 0usize;
            while sent < total {
                let n = (total - sent).min(chunk.len());
                if s.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
                sent += n;
            }
        }
    });

    let cfg = RelayClientConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        http_port: port,
        api_key: TEST_API_KEY.to_string(),
    };
    let err = send_relay_http_request(&cfg, &json!({ "action": "queryTabs" }), 10_000)
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("size")
            || err.to_string().to_lowercase().contains("limit"),
        "expected response size limit error, got: {err}"
    );
    srv.abort();
}
