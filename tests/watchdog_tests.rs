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

    // 4. Streaming >1MB without newline -> Wedged immediately
    let spam_sock = tmp.path().join("spam.sock");
    let spam_listener = tokio::net::UnixListener::bind(&spam_sock).unwrap();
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
    assert_eq!(r_spam.state, HostState::Wedged);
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
    assert!(!is_host_process_command(
        "/usr/local/bin/chrome-controller watchdog --recover"
    ));
    assert!(!is_host_process_command(
        "/usr/local/bin/chrome-controller mcp"
    ));
    assert!(!is_host_process_command("/bin/sleep 60"));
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

    // 2. Real clean-SIGTERM exit matching `chrome-controller native-host` in argv
    let mut clean_child = ChildGuard(Some(
        Command::new("/bin/sh")
            .args([
                "-c",
                "trap 'kill $child 2>/dev/null; exit 0' TERM; printf 'r\\n'; /bin/sleep 30 & child=$!; wait $child",
                "sh",
                "chrome-controller",
                "native-host",
            ])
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
    assert!(rec_clean.attempted);
    assert!(rec_clean.killed);
    assert!(!rec_clean.escalated_to_sigkill);
    clean_child.wait_exit(Duration::from_secs(2));

    // 3. Real SIGTERM-trapping process matching host identity -> recover_host escalates to SIGKILL & EOF!
    let mut trap_child = ChildGuard(Some(
        Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' TERM; printf 'r\\n'; while true; do :; done",
                "sh",
                "chrome-controller",
                "native-host",
            ])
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
