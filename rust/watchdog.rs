//! Native Messaging host watchdog: liveness probe (`hostPing`) and `SIGTERM` -> `SIGKILL` recovery.

use crate::error::ControllerError;
use crate::ipc_client::{send_ipc_request, IncrementalLineReader};
use crate::paths::{get_socket_path, pid_file_path_for_socket, read_host_pid};
use crate::pqc::policy::IpcTransportPolicy;
use crate::pqc::session::{PqcClientConfig, PqcIpcClientSession};
use crate::pqc::store::load_pqc_client_config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 3000;
const MAX_WATCHDOG_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    Alive,
    Wedged,
    StaleSocket,
    Down,
}

impl HostState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Wedged => "wedged",
            Self::StaleSocket => "stale-socket",
            Self::Down => "down",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub state: HostState,
    pub socket_path: String,
    pub pid: Option<u32>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liveness: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryResult {
    pub attempted: bool,
    pub killed: bool,
    pub escalated_to_sigkill: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub is_host: bool,
    pub command: Option<String>,
}

/// Probes `socket_path` with a local `hostPing` request (never forwarded to Chrome).
pub async fn probe_host(socket_path: &Path, timeout_ms: u64) -> ProbeResult {
    let pid = read_host_pid(socket_path);
    let path_str = socket_path.display().to_string();

    #[cfg(unix)]
    if let Err(err) = crate::ipc_client::check_unix_socket_security(socket_path) {
        return ProbeResult {
            state: HostState::Wedged,
            socket_path: path_str,
            pid,
            detail: err.to_string(),
            liveness: None,
            profiles: None,
        };
    }

    #[cfg(unix)]
    if let Err(err) = std::fs::symlink_metadata(socket_path) {
        if err.kind() == ErrorKind::NotFound {
            return ProbeResult {
                state: HostState::Down,
                socket_path: path_str,
                pid,
                detail: "No IPC socket exists; no native host is running.".to_string(),
                liveness: None,
                profiles: None,
            };
        }
    }

    let pqc_cfg = match tokio::task::spawn_blocking(|| load_pqc_client_config(None)).await {
        Ok(Ok(cfg)) => cfg,
        Ok(Err(err)) => {
            return ProbeResult {
                state: HostState::Wedged,
                socket_path: path_str,
                pid,
                detail: format!("PQC IPC configuration failed: {err}"),
                liveness: None,
                profiles: None,
            };
        }
        Err(err) => {
            return ProbeResult {
                state: HostState::Wedged,
                socket_path: path_str,
                pid,
                detail: format!("PQC IPC configuration failed: {err}"),
                liveness: None,
                profiles: None,
            };
        }
    };

    probe_host_with_config(socket_path, timeout_ms, pid, pqc_cfg).await
}

pub(crate) async fn probe_host_with_config(
    socket_path: &Path,
    timeout_ms: u64,
    pid: Option<u32>,
    pqc_cfg: PqcClientConfig,
) -> ProbeResult {
    let path_str = socket_path.display().to_string();

    let fut = async {
        #[cfg(unix)]
        let stream = match tokio::net::UnixStream::connect(socket_path).await {
            Ok(s) => s,
            Err(err) => return map_connect_error(&path_str, pid, &err),
        };
        #[cfg(windows)]
        let stream = match tokio::net::windows::named_pipe::ClientOptions::new().open(socket_path) {
            Ok(s) => s,
            Err(err) => return map_connect_error(&path_str, pid, &err),
        };
        probe_on_stream(stream, &path_str, pid, pqc_cfg).await
    };

    match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
        Ok(result) => result,
        Err(_) => ProbeResult {
            state: HostState::Wedged,
            socket_path: path_str,
            pid,
            detail: format!(
                "Socket accepted the connection but hostPing did not answer within {timeout_ms}ms; the host event loop is not turning."
            ),
            liveness: None,
            profiles: None,
        },
    }
}

fn map_connect_error(socket_path: &str, pid: Option<u32>, err: &std::io::Error) -> ProbeResult {
    match err.kind() {
        ErrorKind::ConnectionRefused => ProbeResult {
            state: HostState::StaleSocket,
            socket_path: socket_path.to_string(),
            pid,
            detail: "Socket file exists but nothing is listening; a dead host left it behind. The next host start removes it automatically.".to_string(),
            liveness: None,
            profiles: None,
        },
        ErrorKind::NotFound => ProbeResult {
            state: HostState::Down,
            socket_path: socket_path.to_string(),
            pid,
            detail: "No IPC socket exists; no native host is running.".to_string(),
            liveness: None,
            profiles: None,
        },
        _ => ProbeResult {
            state: HostState::Wedged,
            socket_path: socket_path.to_string(),
            pid,
            detail: format!("IPC connection failed: {err}"),
            liveness: None,
            profiles: None,
        },
    }
}

async fn probe_on_stream<S>(
    mut stream: S,
    socket_path: &str,
    pid: Option<u32>,
    pqc_cfg: PqcClientConfig,
) -> ProbeResult
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let ping_payload = json!({ "id": 1, "action": "hostPing" });
    let mut session = if pqc_cfg.policy == IpcTransportPolicy::CompatibilityLocalUnix {
        let mut line = serde_json::to_vec(&ping_payload).unwrap_or_default();
        line.push(b'\n');
        if let Err(err) = stream.write_all(&line).await {
            return ProbeResult {
                state: HostState::Wedged,
                socket_path: socket_path.to_string(),
                pid,
                detail: format!("IPC write failed: {err}"),
                liveness: None,
                profiles: None,
            };
        }
        let _ = stream.flush().await;
        None
    } else {
        let mut sess = match PqcIpcClientSession::new(pqc_cfg, None) {
            Ok(s) => s,
            Err(err) => {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: format!("Host probe failed to start CNSA 2.0 handshake: {err}"),
                    liveness: None,
                    profiles: None,
                };
            }
        };
        let hello = match sess.start_handshake() {
            Ok(h) => h,
            Err(err) => {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: format!("Host probe failed to start CNSA 2.0 handshake: {err}"),
                    liveness: None,
                    profiles: None,
                };
            }
        };
        let mut line = serde_json::to_vec(&hello).unwrap_or_default();
        line.push(b'\n');
        if let Err(err) = stream.write_all(&line).await {
            return ProbeResult {
                state: HostState::Wedged,
                socket_path: socket_path.to_string(),
                pid,
                detail: format!("IPC write failed: {err}"),
                liveness: None,
                profiles: None,
            };
        }
        let _ = stream.flush().await;
        Some(sess)
    };

    let mut reader = IncrementalLineReader::new(MAX_WATCHDOG_RESPONSE_BYTES);
    loop {
        let line = match reader.read_next_line(&mut stream).await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: "Host closed connection without answering hostPing.".to_string(),
                    liveness: None,
                    profiles: None,
                };
            }
            Err(ControllerError::Ipc(err)) if err.message.contains("exceeds") => {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: format!(
                        "Host sent more than {MAX_WATCHDOG_RESPONSE_BYTES} bytes without completing a hostPing response."
                    ),
                    liveness: None,
                    profiles: None,
                };
            }
            Err(err) => {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: format!("IPC connection failed: {err}"),
                    liveness: None,
                    profiles: None,
                };
            }
        };

        let Ok(parsed) = serde_json::from_slice::<Value>(&line) else {
            return ProbeResult {
                state: HostState::Wedged,
                socket_path: socket_path.to_string(),
                pid,
                detail: "Host returned an unparseable hostPing response.".to_string(),
                liveness: None,
                profiles: None,
            };
        };

        let Some(sess) = session.as_mut() else {
            return interpret_ping_response(socket_path, pid, &parsed);
        };

        if !sess.is_authenticated() {
            let finish = match sess.process_server_hello(&parsed) {
                Ok(f) => f,
                Err(err) => {
                    return ProbeResult {
                        state: HostState::Wedged,
                        socket_path: socket_path.to_string(),
                        pid,
                        detail: format!("Host failed CNSA 2.0 handshake: {err}"),
                        liveness: None,
                        profiles: None,
                    };
                }
            };
            let mut finish_line = serde_json::to_vec(&finish).unwrap_or_default();
            finish_line.push(b'\n');
            let frame_line = match sess.encrypt_outgoing_frame_line(&ping_payload) {
                Ok(l) => l,
                Err(err) => {
                    return ProbeResult {
                        state: HostState::Wedged,
                        socket_path: socket_path.to_string(),
                        pid,
                        detail: format!("Host failed CNSA 2.0 handshake: {err}"),
                        liveness: None,
                        profiles: None,
                    };
                }
            };
            if stream.write_all(&finish_line).await.is_err()
                || stream.write_all(&frame_line).await.is_err()
            {
                return ProbeResult {
                    state: HostState::Wedged,
                    socket_path: socket_path.to_string(),
                    pid,
                    detail: "IPC connection failed after handshake.".to_string(),
                    liveness: None,
                    profiles: None,
                };
            }
            let _ = stream.flush().await;
            continue;
        }

        return match sess.decrypt_incoming_frame(&parsed) {
            Ok(map) => interpret_ping_response(socket_path, pid, &Value::Object(map)),
            Err(err) => ProbeResult {
                state: HostState::Wedged,
                socket_path: socket_path.to_string(),
                pid,
                detail: format!("Host returned invalid encrypted hostPing response: {err}"),
                liveness: None,
                profiles: None,
            },
        };
    }
}

fn interpret_ping_response(socket_path: &str, pid: Option<u32>, parsed: &Value) -> ProbeResult {
    let Some(obj) = parsed.as_object() else {
        return ProbeResult {
            state: HostState::Wedged,
            socket_path: socket_path.to_string(),
            pid,
            detail: "Host returned an unparseable hostPing response.".to_string(),
            liveness: None,
            profiles: None,
        };
    };

    if obj.get("success").and_then(Value::as_bool) == Some(true) {
        if let Some(res) = obj.get("result").and_then(Value::as_object) {
            let reported_pid = res
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .or(pid);
            return ProbeResult {
                state: HostState::Alive,
                socket_path: socket_path.to_string(),
                pid: reported_pid,
                detail: "Host answered hostPing.".to_string(),
                liveness: Some(res.clone()),
                profiles: None,
            };
        }
    }

    let err_msg = obj
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let detail = if err_msg.to_ascii_lowercase().contains("unknown action") {
        "Host is responsive but predates the hostPing liveness probe; restart it (re-enable the extension) to get full liveness detail.".to_string()
    } else {
        format!("Host is responsive but rejected hostPing: {err_msg}")
    };
    ProbeResult {
        state: HostState::Alive,
        socket_path: socket_path.to_string(),
        pid,
        detail,
        liveness: None,
        profiles: None,
    }
}

/// Checks whether a command line string identifies a Chrome Controller native host process.
pub fn is_host_process_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("native-host.js") || trimmed.contains("native-host.ts") {
        return true;
    }
    let has_host_mode = trimmed
        .split_whitespace()
        .any(|arg| arg == "native-host" || arg.starts_with("chrome-extension://"));
    if !has_host_mode {
        return false;
    }
    for pat in ["chrome-controller.exe", "chrome-controller"] {
        let mut start = 0;
        while let Some(pos) = trimmed[start..].find(pat) {
            let abs = start + pos;
            let prev_ok = abs == 0
                || matches!(
                    trimmed.as_bytes()[abs - 1],
                    b'/' | b'\\' | b' ' | b'\t' | b'"' | b'\''
                );
            let after = abs + pat.len();
            let next_ok = trimmed
                .as_bytes()
                .get(after)
                .is_none_or(|b| matches!(b, b' ' | b'\t' | b'"' | b'\''));
            if prev_ok && next_ok {
                return true;
            }
            start = abs + pat.len();
        }
    }
    false
}

/// Confirms a PID belongs to a Chrome Controller native host before signaling it.
pub fn identify_host_process(pid: u32) -> ProcessIdentity {
    #[cfg(not(unix))]
    {
        let _ = pid;
        ProcessIdentity {
            is_host: false,
            command: None,
        }
    }
    #[cfg(unix)]
    {
        if pid == 0 {
            return ProcessIdentity {
                is_host: false,
                command: None,
            };
        }
        let Ok(out) = Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
        else {
            return ProcessIdentity {
                is_host: false,
                command: None,
            };
        };
        if !out.status.success() {
            return ProcessIdentity {
                is_host: false,
                command: None,
            };
        }
        let command = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if command.is_empty() {
            return ProcessIdentity {
                is_host: false,
                command: None,
            };
        }
        ProcessIdentity {
            is_host: is_host_process_command(&command),
            command: Some(command),
        }
    }
}

/// Returns `true` if `pid` exists (`kill(pid, 0)` succeeds or fails with `EPERM`).
pub fn process_alive(pid: u32) -> bool {
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: `pid` is strictly positive and fits `pid_t`; signal `0` sends no signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            // A zombie (`Z` stat) waiting for parent `waitpid()` still responds to `kill(pid, 0)`.
            if let Ok(out) = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
            {
                if out.status.success() {
                    let stat = String::from_utf8_lossy(&out.stdout);
                    if stat.trim().starts_with('Z') {
                        return false;
                    }
                }
            }
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(unix)]
fn send_posix_signal(pid: u32, sig: i32) -> Result<(), std::io::Error> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid PID {pid}"),
        ));
    }
    // SAFETY: `pid` is strictly positive and fits `pid_t`.
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Escalates `SIGTERM` -> `SIGKILL` against a verified wedged native host process.
pub async fn recover_host(pid: u32, sigterm_grace_ms: u64) -> RecoveryResult {
    recover_host_with_hooks(
        pid,
        sigterm_grace_ms,
        process_alive,
        identify_host_process,
        |target_pid, sigkill| {
            #[cfg(unix)]
            {
                let sig = if sigkill {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                send_posix_signal(target_pid, sig).map_err(|e| e.to_string())
            }
            #[cfg(not(unix))]
            {
                let _ = (target_pid, sigkill);
                Err("Process signaling is unsupported on this platform".to_string())
            }
        },
    )
    .await
}

pub async fn recover_host_with_hooks<A, I, K>(
    pid: u32,
    sigterm_grace_ms: u64,
    is_alive: A,
    identify: I,
    signal_fn: K,
) -> RecoveryResult
where
    A: Fn(u32) -> bool,
    I: Fn(u32) -> ProcessIdentity,
    K: Fn(u32, bool) -> Result<(), String>,
{
    if !is_alive(pid) {
        return RecoveryResult {
            attempted: false,
            killed: false,
            escalated_to_sigkill: false,
            detail: format!("PID {pid} is not running."),
        };
    }

    let first_id = identify(pid);
    if !first_id.is_host {
        let cmd_desc = match first_id.command {
            Some(c) => format!(" (running: {c})"),
            None => " (process could not be identified)".to_string(),
        };
        return RecoveryResult {
            attempted: false,
            killed: false,
            escalated_to_sigkill: false,
            detail: format!(
                "Refusing to signal PID {pid}: it is not a Chrome Controller native host{cmd_desc}. \
The PID file is probably stale and the PID has been reused."
            ),
        };
    }

    if let Err(err) = signal_fn(pid, false) {
        return RecoveryResult {
            attempted: true,
            killed: false,
            escalated_to_sigkill: false,
            detail: format!("SIGTERM to PID {pid} failed: {err}"),
        };
    }

    if sigterm_grace_ms > 0 {
        tokio::time::sleep(Duration::from_millis(sigterm_grace_ms)).await;
    }

    if !is_alive(pid) {
        return RecoveryResult {
            attempted: true,
            killed: true,
            escalated_to_sigkill: false,
            detail: format!("PID {pid} exited on SIGTERM."),
        };
    }

    // Re-confirm identity before unblockable SIGKILL in case the PID recycled during the grace period.
    if !identify(pid).is_host {
        return RecoveryResult {
            attempted: true,
            killed: false,
            escalated_to_sigkill: false,
            detail: format!(
                "PID {pid} is no longer a native host after SIGTERM; not escalating to SIGKILL."
            ),
        };
    }

    if let Err(err) = signal_fn(pid, true) {
        return RecoveryResult {
            attempted: true,
            killed: false,
            escalated_to_sigkill: true,
            detail: format!("SIGKILL to PID {pid} failed: {err}"),
        };
    }

    tokio::time::sleep(Duration::from_millis(250)).await;
    let killed = !is_alive(pid);
    RecoveryResult {
        attempted: true,
        killed,
        escalated_to_sigkill: true,
        detail: if killed {
            format!("PID {pid} swallowed SIGTERM (wedged event loop) and was killed with SIGKILL.")
        } else {
            format!("PID {pid} survived SIGKILL; it is likely blocked in the kernel.")
        },
    }
}

/// Removes the PID file only when it still matches `expected_pid`.
pub fn remove_host_pid_file(socket_path: &Path, expected_pid: u32) -> bool {
    if read_host_pid(socket_path) != Some(expected_pid) {
        return false;
    }
    let pid_path = pid_file_path_for_socket(socket_path);
    match std::fs::remove_file(&pid_path) {
        Ok(()) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => {
            eprintln!("Could not remove stale PID file: {err}");
            false
        }
    }
}

pub fn exit_code_for_state(state: HostState) -> i32 {
    if state == HostState::Alive {
        0
    } else {
        1
    }
}

pub fn format_report(probe: &ProbeResult, recovery: Option<&RecoveryResult>) -> String {
    let pid_text = probe
        .pid
        .map_or_else(|| "unknown".to_string(), |p| p.to_string());
    let mut lines = vec![
        format!("state:  {}", probe.state.as_str()),
        format!("socket: {}", probe.socket_path),
        format!("pid:    {pid_text}"),
        format!("detail: {}", probe.detail),
    ];

    if let Some(l) = probe.liveness.as_ref() {
        let uptime_s = l
            .get("uptimeMs")
            .and_then(Value::as_f64)
            .map_or(0, |ms| (ms / 1000.0).round() as u64);
        let connected = l
            .get("chromeConnected")
            .and_then(Value::as_bool)
            .map_or("undefined".to_string(), |b| b.to_string());
        let last_msg = match l.get("lastChromeMessageAt") {
            Some(Value::Number(n)) => n.to_string(),
            _ => "never".to_string(),
        };
        let pending = l
            .get("pendingRequests")
            .and_then(Value::as_u64)
            .map_or("undefined".to_string(), |n| n.to_string());
        lines.push(format!("uptime: {uptime_s}s"));
        lines.push(format!(
            "chrome: connected={connected} lastMessageAt={last_msg} pending={pending}"
        ));
    }

    let raw_profiles = probe.profiles.as_deref().or_else(|| {
        probe
            .liveness
            .as_ref()
            .and_then(|l| l.get("profiles"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    });
    if let Some(entries) = raw_profiles {
        let summary: Vec<String> = entries
            .iter()
            .filter_map(Value::as_object)
            .map(|entry| {
                let id = entry
                    .get("profileId")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let role = entry.get("role").and_then(Value::as_str).unwrap_or("host");
                let pid_suffix = entry
                    .get("pid")
                    .and_then(Value::as_u64)
                    .filter(|&p| p > 0)
                    .map_or_else(String::new, |p| format!(" pid={p}"));
                format!("{id}({role}{pid_suffix})")
            })
            .collect();
        if !summary.is_empty() {
            lines.push(format!("profiles: {}", summary.join(", ")));
        }
    }

    if probe.state == HostState::Wedged && recovery.is_none() {
        lines.push("hint:   run with --recover to escalate SIGTERM -> SIGKILL, then re-enable the extension in chrome://extensions.".to_string());
    }
    if let Some(rec) = recovery {
        lines.push(format!("recovery: {}", rec.detail));
    }
    lines.join("\n")
}

/// Runs the `chrome-controller watchdog` CLI command and prints human or `--json` output.
pub async fn run_watchdog_cli(argv: &[String]) -> i32 {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!("Usage:\n  chrome-controller watchdog [--json] [--recover] [--timeout <ms>]");
        return 0;
    }
    let json_mode = argv.iter().any(|a| a == "--json");
    let recover = argv.iter().any(|a| a == "--recover");

    let timeout_ms = if let Some(idx) = argv.iter().position(|a| a == "--timeout") {
        let Some(raw) = argv.get(idx + 1) else {
            eprintln!("Watchdog --timeout must be an integer from 1 to 120000 milliseconds");
            return 2;
        };
        let Ok(n) = raw.parse::<u64>() else {
            eprintln!("Watchdog --timeout must be an integer from 1 to 120000 milliseconds");
            return 2;
        };
        if !(1..=120_000).contains(&n) {
            eprintln!("Watchdog --timeout must be an integer from 1 to 120000 milliseconds");
            return 2;
        }
        n
    } else {
        DEFAULT_PROBE_TIMEOUT_MS
    };

    let socket_path = get_socket_path();
    let mut probe = probe_host(&socket_path, timeout_ms).await;
    if probe.state == HostState::Alive {
        if let Ok(status) = send_ipc_request(
            &socket_path,
            &json!({ "id": 2, "action": "hostStatus" }),
            timeout_ms,
            None,
        )
        .await
        {
            if status.get("success").and_then(Value::as_bool) == Some(true) {
                if let Some(profiles) = status
                    .get("result")
                    .and_then(|r| r.get("profiles"))
                    .and_then(Value::as_array)
                {
                    probe.profiles = Some(profiles.clone());
                }
            }
        }
    }

    let recovery = if recover && probe.state == HostState::Wedged {
        if let Some(pid) = probe.pid {
            let rec = recover_host(pid, 2000).await;
            if rec.killed {
                remove_host_pid_file(&socket_path, pid);
            }
            Some(rec)
        } else {
            Some(RecoveryResult {
                attempted: false,
                killed: false,
                escalated_to_sigkill: false,
                detail: "Host is wedged but no PID file was found; kill the Chrome-spawned chrome-controller native-host process manually.".to_string(),
            })
        }
    } else {
        None
    };

    if json_mode {
        let mut obj = serde_json::to_value(&probe).unwrap_or_else(|_| json!({}));
        if let Some(rec) = recovery.as_ref() {
            if let Some(m) = obj.as_object_mut() {
                m.insert(
                    "recovery".to_string(),
                    serde_json::to_value(rec).unwrap_or(Value::Null),
                );
            }
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!("{}", format_report(&probe, recovery.as_ref()));
    }
    exit_code_for_state(probe.state)
}
