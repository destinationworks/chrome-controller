//! Integration tests for `watchdog`: liveness probing (`alive`, `wedged`, `stale-socket`,
//! `down`), >1MB non-newline protection, PID reuse safety, and `SIGTERM` -> `SIGKILL` escalation.

use chrome_controller::native_host::start_native_host_with_stdio;
use chrome_controller::pqc::ensure_provisioned_pqc_store;
use chrome_controller::watchdog::*;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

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

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.0.as_ref().expect("child").id()
    }
    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let start = std::time::Instant::now();
        loop {
            if let Some(st) = self.0.as_mut().unwrap().try_wait().unwrap() {
                self.0 = None;
                return st;
            }
            if start.elapsed() > timeout {
                panic!("child process did not exit within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[tokio::test]
#[cfg(unix)]
async fn probe_host_distinguishes_down_stale_wedged_spam_and_alive() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("missing.sock");

    let empty_pqc = tmp.path().join("no-pqc");
    let pqc_str = empty_pqc.to_str().unwrap();

    // 1. Missing socket -> Down
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&missing, 500).await;
        assert_eq!(r.state, HostState::Down);
        assert_eq!(exit_code_for_state(r.state), 1);
    }

    // 2. Un-listened socket -> StaleSocket
    let stale = tmp.path().join("stale.sock");
    {
        let listener = std::os::unix::net::UnixListener::bind(&stale).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&stale, fs::Permissions::from_mode(0o600)).unwrap();
        }
        drop(listener);
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&stale, 500).await;
        assert_eq!(r.state, HostState::StaleSocket);
        assert_eq!(exit_code_for_state(r.state), 1);
    }

    // 3. Silent accepting socket -> Wedged after timeout
    let wedged_sock = tmp.path().join("wedged.sock");
    let wedged_listener = tokio::net::UnixListener::bind(&wedged_sock).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wedged_sock, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _wedged_task = tokio::spawn(async move {
        if let Ok((s, _)) = wedged_listener.accept().await {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(s);
        }
    });
    let r_wedged = {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        probe_host(&wedged_sock, 120).await
    };
    assert_eq!(r_wedged.state, HostState::Wedged);
    assert!(format_report(&r_wedged, None).contains("--recover"));

    // 4. Streaming >1MB without newline -> Error immediately (NOT Wedged)
    let spam_sock = tmp.path().join("spam.sock");
    let spam_listener = tokio::net::UnixListener::bind(&spam_sock).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&spam_sock, fs::Permissions::from_mode(0o600)).unwrap();
    }
    tokio::spawn(async move {
        if let Ok((mut s, _)) = spam_listener.accept().await {
            let chunk = vec![b'A'; 128 * 1024];
            for _ in 0..10 {
                if s.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        }
    });
    let r_spam = {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        probe_host(&spam_sock, 2000).await
    };
    assert_eq!(r_spam.state, HostState::Error);
    assert!(r_spam.detail.contains("1048576"));

    // 5. Live CNSA 2.0 strict NativeMessagingHost -> Alive with liveness + exit code 0
    let pqc_dir = tmp.path().join("pqc");
    ensure_provisioned_pqc_store(Some(&pqc_dir)).unwrap();
    let alive_sock = tmp.path().join("alive.sock");
    let (host_in, _chrome_in) = tokio::io::duplex(4096);
    let (_chrome_out, host_out) = tokio::io::duplex(4096);
    let host = {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", Some("cnsa2-strict")),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_dir.to_str().unwrap())),
        ]);
        start_native_host_with_stdio(
            Some(alive_sock.clone()),
            Some(pqc_dir.clone()),
            &[],
            host_in,
            host_out,
        )
    };
    host.ready().await.unwrap();

    let r_alive = {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", Some("cnsa2-strict")),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_dir.to_str().unwrap())),
        ]);
        probe_host(&alive_sock, 3000).await
    };
    assert_eq!(r_alive.state, HostState::Alive);
    assert_eq!(r_alive.pid, Some(std::process::id()));
    assert_eq!(exit_code_for_state(r_alive.state), 0);
    assert!(format_report(&r_alive, None).contains("chrome: connected=true"));
    host.close();
}

#[test]
fn is_host_process_command_matches_legacy_and_rust_without_false_positives() {
    assert!(is_host_process_command(
        "node /app/dist/native-host.js chrome-extension://aaa/"
    ));
    assert!(is_host_process_command(
        "/usr/local/bin/chrome-controller native-host"
    ));
    assert!(is_host_process_command(
        "/Users/dst/chrome-controller chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
    ));
    assert!(is_host_process_command(
        "/Users/dst/My App/chrome-controller native-host"
    ));
    assert!(is_host_process_command(
        "C:\\Program Files\\chrome-controller.exe native-host"
    ));
    assert!(is_host_process_command(
        "/usr/local/bin/chrome-controller-native-host"
    ));
    assert!(is_host_process_command(
        "/usr/local/bin/node --inspect=9229 /app/dist/native-host.js chrome-extension://aaa/"
    ));
    assert!(!is_host_process_command(
        "/usr/local/bin/chrome-controller watchdog --recover"
    ));
    assert!(!is_host_process_command(
        "/usr/local/bin/chrome-controller mcp"
    ));
    assert!(!is_host_process_command("/bin/sleep 60"));
    assert!(!is_host_process_command("vim src/native-host.ts"));
    assert!(!is_host_process_command("cat /app/dist/native-host.js"));
    assert!(!is_host_process_command(
        "/bin/sh -c echo chrome-controller native-host"
    ));
    assert!(!is_host_process_command(
        "/usr/local/bin/node /app/other.js native-host.js"
    ));
    assert!(!is_host_process_command(
        "/usr/local/bin/node -e console.log('native-host.js')"
    ));
    assert!(!is_host_process_command(
        "/bin/sh /tmp/chrome-controller native-host"
    ));
}

#[tokio::test]
#[cfg(unix)]
async fn real_recover_host_enforces_identity_handles_clean_sigterm_escalates_and_skips_zombies() {
    use std::io::Read;

    // 1. Real bystander (`sleep`) -> recover_host refuses without signaling!
    let bystander = ChildGuard(Some(
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep"),
    ));
    let rec_bystander = recover_host(bystander.pid(), 50).await;
    assert!(!rec_bystander.attempted);
    assert!(!rec_bystander.killed);
    assert!(process_alive(bystander.pid()));
    drop(bystander);

    // 2. Real clean-SIGTERM exit with real executable basename `chrome-controller` and `native-host` arg
    let bin_dir = TempDir::new().unwrap();
    let fake_host = bin_dir.path().join("chrome-controller");
    std::os::unix::fs::symlink("/bin/sh", &fake_host).unwrap();
    let clean_script = bin_dir.path().join("native-host");
    fs::write(
        &clean_script,
        "trap 'kill $child 2>/dev/null; exit 0' TERM\nprintf 'r\\n'\n/bin/sleep 30 & child=$!\nwait $child\n",
    )
    .unwrap();
    let mut clean_child = ChildGuard(Some(
        Command::new(&fake_host)
            .current_dir(bin_dir.path())
            .arg("native-host")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn clean term child"),
    ));
    let mut r1 = [0u8; 2];
    clean_child
        .0
        .as_mut()
        .unwrap()
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut r1)
        .unwrap();
    let rec_clean = recover_host(clean_child.pid(), 200).await;
    assert!(rec_clean.attempted, "detail: {}", rec_clean.detail);
    assert!(rec_clean.killed);
    assert!(!rec_clean.escalated_to_sigkill);
    clean_child.wait_exit(Duration::from_secs(2));

    // 3. Real SIGTERM-trapping process matching host identity -> recover_host escalates to SIGKILL & EOF!
    let trap_dir = TempDir::new().unwrap();
    let trap_host = trap_dir.path().join("chrome-controller");
    std::os::unix::fs::symlink("/bin/sh", &trap_host).unwrap();
    let trap_script = trap_dir.path().join("native-host");
    fs::write(
        &trap_script,
        "trap '' TERM\nprintf 'r\\n'\nwhile true; do :; done\n",
    )
    .unwrap();
    let mut trap_child = ChildGuard(Some(
        Command::new(&trap_host)
            .current_dir(trap_dir.path())
            .arg("native-host")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn trap child"),
    ));
    let mut trap_stdout = trap_child.0.as_mut().unwrap().stdout.take().unwrap();
    let mut r2 = [0u8; 2];
    trap_stdout.read_exact(&mut r2).unwrap();
    let trap_pid = trap_child.pid();
    let rec_trap = recover_host(trap_pid, 60).await;
    assert!(rec_trap.attempted);
    assert!(rec_trap.killed);
    assert!(rec_trap.escalated_to_sigkill);
    let mut eof_tail = Vec::new();
    assert_eq!(trap_stdout.read_to_end(&mut eof_tail).unwrap(), 0);
    trap_child.wait_exit(Duration::from_secs(2));

    // 4. Un-waited exited child (zombie `Z` state) reports dead before wait()
    let mut zombie = ChildGuard(Some(
        Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn zombie"),
    ));
    for _ in 0..50 {
        if !process_alive(zombie.pid()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !process_alive(zombie.pid()),
        "zombie child must be reported dead"
    );
    zombie.wait_exit(Duration::from_secs(1));

    // 5. EPERM / PID 1 check & symlinked socket refused by probe_host
    assert!(process_alive(1));
    let tmp = TempDir::new().unwrap();
    let real_sock = tmp.path().join("real.sock");
    std::fs::write(&real_sock, b"").unwrap();
    let sym_sock = tmp.path().join("sym.sock");
    std::os::unix::fs::symlink(&real_sock, &sym_sock).unwrap();
    let sym_probe = probe_host(&sym_sock, 200).await;
    assert_eq!(sym_probe.state, HostState::Error);
    assert!(sym_probe.detail.contains("symlink"));
}

#[tokio::test]
async fn recover_host_refuses_recycled_pid_and_escalates_sigterm_to_sigkill() {
    // 1. Wrong process identity before SIGTERM -> refuse without signaling
    let sig_sent = Arc::new(AtomicBool::new(false));
    let s1 = Arc::clone(&sig_sent);
    let rec_wrong = recover_host_with_hooks(
        99999,
        10,
        |_| true,
        |_| ProcessIdentity {
            is_host: false,
            command: Some("python3 -m http.server".to_string()),
            start_time: Some("Sun Dec 20 09:00:00 2026".to_string()),
        },
        move |_, _| {
            s1.store(true, Ordering::SeqCst);
            Ok(())
        },
    )
    .await;
    assert!(!rec_wrong.attempted);
    assert!(!rec_wrong.killed);
    assert!(!sig_sent.load(Ordering::SeqCst));

    // 2. Identity changes during SIGTERM grace window -> refuse SIGKILL
    let calls = Arc::new(Mutex::new(Vec::<bool>::new()));
    let c2 = Arc::clone(&calls);
    let check_count = Arc::new(Mutex::new(0usize));
    let rec_recycled = recover_host_with_hooks(
        88888,
        5,
        |_| true,
        move |_| {
            let mut n = check_count.lock().unwrap();
            *n += 1;
            ProcessIdentity {
                is_host: *n == 1,
                command: Some("other-process".to_string()),
                start_time: Some("Sun Dec 20 09:00:00 2026".to_string()),
            }
        },
        move |_, is_sigkill| {
            c2.lock().unwrap().push(is_sigkill);
            Ok(())
        },
    )
    .await;
    assert_eq!(*calls.lock().unwrap(), vec![false]); // only SIGTERM, NO SIGKILL!
    assert!(!rec_recycled.escalated_to_sigkill);
    assert!(rec_recycled.detail.contains("not escalating to SIGKILL"));

    // 2b. lstart changes while is_host stays true -> refuse SIGKILL (recycled into another host)
    let calls_lstart = Arc::new(Mutex::new(Vec::<bool>::new()));
    let cl = Arc::clone(&calls_lstart);
    let check_lstart = Arc::new(Mutex::new(0usize));
    let rec_lstart = recover_host_with_hooks(
        77777,
        5,
        |_| true,
        move |_| {
            let mut n = check_lstart.lock().unwrap();
            *n += 1;
            ProcessIdentity {
                is_host: true,
                command: Some("chrome-controller native-host".to_string()),
                start_time: Some(if *n == 1 {
                    "Sun Dec 20 09:00:00 2026".to_string()
                } else {
                    "Sun Dec 20 09:00:05 2026".to_string()
                }),
            }
        },
        move |_, is_sigkill| {
            cl.lock().unwrap().push(is_sigkill);
            Ok(())
        },
    )
    .await;
    assert_eq!(*calls_lstart.lock().unwrap(), vec![false]);
    assert!(!rec_lstart.escalated_to_sigkill);
    assert!(rec_lstart.detail.contains("not escalating to SIGKILL"));

    // 3. Real OS child process that swallows SIGTERM -> escalated to SIGKILL, killed, and pipe EOF!
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' TERM; printf 'ready\\n'; while true; do :; done",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn trap child");
        let pid = child.id();
        let mut child_stdout = child.stdout.take().unwrap();
        // Synchronize until the SIGTERM trap is armed
        let mut ready_buf = [0u8; 6];
        child_stdout.read_exact(&mut ready_buf).unwrap();

        let (wait_tx, wait_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let status = child.wait();
            let _ = wait_tx.send(status);
        });

        let rec_real = recover_host_with_hooks(
            pid,
            80,
            process_alive,
            |p| ProcessIdentity {
                is_host: p == pid,
                command: Some("chrome-controller native-host".to_string()),
                start_time: Some("Sun Dec 20 09:00:00 2026".to_string()),
            },
            |target, sigkill| {
                let sig = if sigkill {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                let rc = unsafe { libc::kill(target as libc::pid_t, sig) };
                if rc == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error().to_string())
                }
            },
        )
        .await;
        let exit_status = wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("child must exit")
            .expect("wait succeeds");
        let _ = waiter.join();
        let mut trailing = Vec::new();
        assert_eq!(child_stdout.read_to_end(&mut trailing).unwrap(), 0);
        assert!(!exit_status.success());
        assert!(rec_real.attempted);
        assert!(rec_real.escalated_to_sigkill);
        assert!(rec_real.killed);
    }
}

#[test]
fn remove_host_pid_file_respects_expected_pid() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("h.sock");
    let pid_file = tmp.path().join("chrome-controller.pid");
    fs::write(&pid_file, "12345\n").unwrap();

    assert!(!remove_host_pid_file(&sock, 99999));
    assert!(pid_file.exists());

    assert!(remove_host_pid_file(&sock, 12345));
    assert!(!pid_file.exists());
}

#[tokio::test]
#[cfg(unix)]
async fn regression_watchdog_error_classification_and_socket_security() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let empty_pqc = tmp.path().join("no-pqc");
    let pqc_str = empty_pqc.to_str().unwrap();

    // 1. Regular file (not socket) -> Error (NOT Wedged)
    let not_sock = tmp.path().join("regular.sock");
    fs::write(&not_sock, b"").unwrap();
    fs::set_permissions(&not_sock, fs::Permissions::from_mode(0o600)).unwrap();
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&not_sock, 300).await;
        assert_eq!(r.state, HostState::Error);
    }

    // 2. Group/world-readable socket (0644) -> Error (NOT Wedged)
    let loose_sock = tmp.path().join("loose.sock");
    let _loose_listener = tokio::net::UnixListener::bind(&loose_sock).unwrap();
    fs::set_permissions(&loose_sock, fs::Permissions::from_mode(0o644)).unwrap();
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&loose_sock, 300).await;
        assert_eq!(r.state, HostState::Error);
    }

    // 3. Invalid PQC config -> Error (NOT Wedged)
    let real_sock = tmp.path().join("real.sock");
    let _real_listener = tokio::net::UnixListener::bind(&real_sock).unwrap();
    fs::set_permissions(&real_sock, fs::Permissions::from_mode(0o600)).unwrap();
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[("CHROME_CONTROLLER_IPC_POLICY", Some("not-a-policy"))]);
        let r = probe_host(&real_sock, 300).await;
        assert_eq!(r.state, HostState::Error);
    }

    // 4. Active host error JSON response -> Error (NOT Alive or Wedged)
    let err_sock = tmp.path().join("err-reply.sock");
    let err_listener = tokio::net::UnixListener::bind(&err_sock).unwrap();
    fs::set_permissions(&err_sock, fs::Permissions::from_mode(0o600)).unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = err_listener.accept().await {
            let _ = s
                .write_all(b"{\"id\":1,\"success\":false,\"error\":\"boom\"}\n")
                .await;
        }
    });
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&err_sock, 500).await;
        assert_eq!(r.state, HostState::Error);
        assert!(r.detail.contains("boom"));
    }

    // 5. Unexpected EOF on close -> Error (NOT Wedged)
    let eof_sock = tmp.path().join("eof.sock");
    let eof_listener = tokio::net::UnixListener::bind(&eof_sock).unwrap();
    fs::set_permissions(&eof_sock, fs::Permissions::from_mode(0o600)).unwrap();
    tokio::spawn(async move {
        if let Ok((s, _)) = eof_listener.accept().await {
            drop(s);
        }
    });
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            (
                "CHROME_CONTROLLER_IPC_POLICY",
                Some("compatibility-local-unix"),
            ),
            ("CHROME_CONTROLLER_PQC_DIR", Some(pqc_str)),
        ]);
        let r = probe_host(&eof_sock, 500).await;
        assert_eq!(r.state, HostState::Error);
    }

    // 6. paths.rs: relative XDG_RUNTIME_DIR ignored; read_host_pid rejects writable & oversized PID files
    {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[("XDG_RUNTIME_DIR", Some("relative/dir"))]);
        let resolved = chrome_controller::paths::get_socket_path();
        assert!(!resolved.to_string_lossy().contains("relative/dir"));
    }
    let pid_sock = tmp.path().join("p.sock");
    let pid_path = tmp.path().join("chrome-controller.pid");
    fs::write(&pid_path, "42\n").unwrap();
    fs::set_permissions(&pid_path, fs::Permissions::from_mode(0o664)).unwrap();
    assert_eq!(chrome_controller::paths::read_host_pid(&pid_sock), None);
    fs::set_permissions(&pid_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(chrome_controller::paths::read_host_pid(&pid_sock), Some(42));
    fs::write(&pid_path, format!("{}\n", "9".repeat(70))).unwrap();
    assert_eq!(chrome_controller::paths::read_host_pid(&pid_sock), None);

    // 7. install_host.rs: preserves 0600 launcher as 0700 (never widens to 0755) & refuses
    //    manifest overwrite if PQC store verification fails.
    let fake_home = tmp.path().join("ih-home");
    fs::create_dir_all(&fake_home).unwrap();
    let launcher = tmp.path().join("my-launcher.sh");
    fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o600)).unwrap();
    let bad_pqc = tmp.path().join("bad-pqc");
    fs::create_dir_all(&bad_pqc).unwrap();
    fs::set_permissions(&bad_pqc, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(bad_pqc.join("root-vk.hex"), "corrupt\n").unwrap();
    let bin = env!("CARGO_BIN_EXE_chrome-controller");
    let bad_out = Command::new(bin)
        .args([
            "install-host",
            "abcdefghijklmnopabcdefghijklmnop",
            "--launcher",
            launcher.to_str().unwrap(),
        ])
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .env("CHROME_CONTROLLER_PQC_DIR", &bad_pqc)
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    assert_eq!(
        fs::metadata(&launcher).unwrap().permissions().mode() & 0o777,
        0o700,
        "install-host must add only owner execute bit (0600 -> 0700), never widen to 0755"
    );
    let hosts_dir = {
        let _g = ENV_LOCK.lock().await;
        let _e = EnvReset::set(&[
            ("HOME", Some(fake_home.to_str().unwrap())),
            (
                "XDG_CONFIG_HOME",
                Some(fake_home.join(".config").to_str().unwrap()),
            ),
        ]);
        chrome_controller::paths::native_messaging_hosts_dir().unwrap()
    };
    assert!(
        !hosts_dir.join("com.dst.chrome_controller.json").exists(),
        "manifest must not be installed when PQC store provisioning fails"
    );

    // 8. --recover via CLI refuses HostState::Error (never kills a PID for Error state)
    let err_sock_cli = tmp.path().join("err-cli.sock");
    let err_cli_listener = std::os::unix::net::UnixListener::bind(&err_sock_cli).unwrap();
    fs::set_permissions(&err_sock_cli, fs::Permissions::from_mode(0o600)).unwrap();
    let cli_srv = std::thread::spawn(move || {
        use std::io::Write;
        if let Ok((mut s, _)) = err_cli_listener.accept() {
            let _ = s.write_all(b"{\"id\":1,\"success\":false,\"error\":\"boom\"}\n");
            let _ = s.flush();
        }
    });
    let cli_err = Command::new(bin)
        .args(["watchdog", "--recover", "--json"])
        .env("CHROME_CONTROLLER_SOCKET", &err_sock_cli)
        .env("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix")
        .env("CHROME_CONTROLLER_PQC_DIR", pqc_str)
        .output()
        .unwrap();
    cli_srv.join().unwrap();
    let parsed_err: serde_json::Value = serde_json::from_slice(&cli_err.stdout).unwrap();
    assert_eq!(parsed_err["state"], serde_json::json!("error"));
    assert!(parsed_err.get("recovery").is_none());
}
