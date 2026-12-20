//! Client side of the Native Messaging IPC socket.
//!
//! Every transport failure is classified into [`IpcError`] (`unavailable`,
//! `timeout`, or `protocol`), because only `unavailable` proves the request never
//! reached the host and may safely be replayed over the HTTP relay.

use crate::constants::MAX_IPC_HANDSHAKE_LINE_BYTES;
use crate::error::{ControllerError, IpcError, PqcError};
use crate::pqc::policy::IpcTransportPolicy;
use crate::pqc::session::{PqcClientConfig, PqcIpcClientSession};
use crate::pqc::store::load_pqc_client_config;
use serde_json::{Map, Value};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

/// Maximum millisecond value accepted by JS `setTimeout` (`2^31 - 1`).
pub const MAX_IPC_TIMEOUT_MS: u64 = i32::MAX as u64;

/// Maximum incoming IPC response line size (covers Chrome's 64 MB limit after PQC byte-array encoding).
pub const MAX_IPC_RESPONSE_LINE_BYTES: usize = 260 * 1024 * 1024;

/// Lightweight abort signal handle compatible with cooperative async cancellation.
#[derive(Clone)]
pub struct AbortSignal {
    rx: watch::Receiver<Option<String>>,
}

impl AbortSignal {
    pub fn channel() -> (watch::Sender<Option<String>>, Self) {
        let (tx, rx) = watch::channel(None);
        (tx, Self { rx })
    }

    pub fn check_aborted(&self) -> Result<(), ControllerError> {
        if let Some(reason) = self.rx.borrow().as_ref() {
            return Err(ControllerError::Aborted(reason.clone()));
        }
        Ok(())
    }

    async fn aborted(&mut self) -> String {
        if let Some(reason) = self.rx.borrow().as_ref() {
            return reason.clone();
        }
        loop {
            if self.rx.changed().await.is_err() {
                // Sender dropped without aborting: pend forever until I/O finishes.
                std::future::pending::<()>().await;
            }
            if let Some(reason) = self.rx.borrow().as_ref() {
                return reason.clone();
            }
        }
    }
}

/// Validates that an IPC timeout is within `[1, 2^31 - 1]` milliseconds.
pub fn assert_valid_ipc_timeout(timeout_ms: u64) -> Result<u64, ControllerError> {
    if !(1..=MAX_IPC_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(ControllerError::InvalidInput(format!(
            "IPC timeout must be an integer between 1 and {MAX_IPC_TIMEOUT_MS} ms, got {timeout_ms}"
        )));
    }
    Ok(timeout_ms)
}

#[cfg(unix)]
pub(crate) fn check_unix_socket_security(socket_path: &Path) -> Result<(), ControllerError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let uid = crate::pqc::store::current_uid();
    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(parent) {
            Ok(parent_meta) => {
                if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
                    return Err(ControllerError::Ipc(IpcError::protocol(format!(
                        "refused IPC socket in non-directory or symlinked parent {}",
                        parent.display()
                    ))));
                }
                if parent_meta.uid() != uid {
                    return Err(ControllerError::Ipc(IpcError::protocol(format!(
                        "refused IPC socket directory owned by another user at {}",
                        parent.display()
                    ))));
                }
                if (parent_meta.mode() & 0o022) != 0 {
                    return Err(ControllerError::Ipc(IpcError::protocol(format!(
                        "refused IPC socket in group/world-writable directory {}",
                        parent.display()
                    ))));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(ControllerError::Ipc(IpcError::unavailable(err.to_string()))),
        }
    }
    match std::fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "refused symlinked IPC socket at {}",
                    socket_path.display()
                ))));
            }
            if !meta.file_type().is_socket() {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "refused non-socket IPC path at {}",
                    socket_path.display()
                ))));
            }
            if meta.uid() != uid {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "refused IPC socket owned by another user at {}",
                    socket_path.display()
                ))));
            }
            if (meta.mode() & 0o077) != 0 {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "refused IPC socket with insecure permissions at {}",
                    socket_path.display()
                ))));
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ControllerError::Ipc(IpcError::unavailable(err.to_string()))),
    }
}

/// Sends one JSON object request over IPC and returns the decoded response JSON object.
pub async fn send_ipc_request(
    socket_path: &Path,
    payload: &Value,
    timeout_ms: u64,
    abort: Option<AbortSignal>,
) -> Result<Map<String, Value>, ControllerError> {
    assert_valid_ipc_timeout(timeout_ms)?;
    if let Some(sig) = abort.as_ref() {
        sig.check_aborted()?;
    }
    if !payload.is_object() {
        return Err(ControllerError::InvalidInput(
            "IPC request payload must be a JSON object".to_string(),
        ));
    }
    let mut serialized_payload = serde_json::to_vec(payload)?;
    serialized_payload.push(b'\n');

    let pqc_cfg = tokio::task::spawn_blocking(|| load_pqc_client_config(None))
        .await
        .map_err(|e| {
            ControllerError::Ipc(IpcError::protocol(format!(
                "CNSA 2.0 config task failed ({e})"
            )))
        })??;

    #[cfg(unix)]
    check_unix_socket_security(socket_path)?;

    let fut = send_ipc_inner(socket_path, payload, serialized_payload, pqc_cfg);
    run_with_timeout_and_abort(fut, timeout_ms, abort).await
}

/// Sends one IPC request with an explicit `PqcClientConfig` (useful for unit tests and CLI hooks).
pub async fn send_ipc_request_with_config(
    socket_path: &Path,
    payload: &Value,
    timeout_ms: u64,
    pqc_cfg: PqcClientConfig,
    abort: Option<AbortSignal>,
) -> Result<Map<String, Value>, ControllerError> {
    assert_valid_ipc_timeout(timeout_ms)?;
    if let Some(sig) = abort.as_ref() {
        sig.check_aborted()?;
    }
    if !payload.is_object() {
        return Err(ControllerError::InvalidInput(
            "IPC request payload must be a JSON object".to_string(),
        ));
    }
    let mut serialized_payload = serde_json::to_vec(payload)?;
    serialized_payload.push(b'\n');

    #[cfg(unix)]
    check_unix_socket_security(socket_path)?;

    let fut = send_ipc_inner(socket_path, payload, serialized_payload, pqc_cfg);
    run_with_timeout_and_abort(fut, timeout_ms, abort).await
}

async fn run_with_timeout_and_abort<F>(
    fut: F,
    timeout_ms: u64,
    mut abort: Option<AbortSignal>,
) -> Result<Map<String, Value>, ControllerError>
where
    F: std::future::Future<Output = Result<Map<String, Value>, ControllerError>>,
{
    let timeout_sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(timeout_sleep);
    tokio::pin!(fut);

    match &mut abort {
        Some(sig) => {
            tokio::select! {
                res = &mut fut => res,
                reason = sig.aborted() => Err(ControllerError::Aborted(reason)),
                () = &mut timeout_sleep => Err(ControllerError::Ipc(IpcError::timeout(format!(
                    "did not answer within {timeout_ms}ms"
                )))),
            }
        }
        None => {
            tokio::select! {
                res = &mut fut => res,
                () = &mut timeout_sleep => Err(ControllerError::Ipc(IpcError::timeout(format!(
                    "did not answer within {timeout_ms}ms"
                )))),
            }
        }
    }
}

async fn send_ipc_inner(
    socket_path: &Path,
    payload: &Value,
    serialized_payload: Vec<u8>,
    pqc_cfg: PqcClientConfig,
) -> Result<Map<String, Value>, ControllerError> {
    #[cfg(unix)]
    let stream = tokio::net::UnixStream::connect(socket_path)
        .await
        .map_err(|e| ControllerError::Ipc(IpcError::unavailable(e.to_string())))?;

    #[cfg(windows)]
    let stream = connect_windows_named_pipe(socket_path).await?;

    send_ipc_on_stream(stream, payload, serialized_payload, pqc_cfg).await
}

#[cfg(windows)]
async fn connect_windows_named_pipe(
    socket_path: &Path,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, ControllerError> {
    use tokio::net::windows::named_pipe::ClientOptions;
    loop {
        match ClientOptions::new().open(socket_path) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(231) => {
                // ERROR_PIPE_BUSY: wait briefly before retrying under connect timeout.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => return Err(ControllerError::Ipc(IpcError::unavailable(e.to_string()))),
        }
    }
}

/// Core stream protocol state machine over any `AsyncRead + AsyncWrite` byte stream.
pub async fn send_ipc_on_stream<S>(
    mut stream: S,
    payload: &Value,
    serialized_payload: Vec<u8>,
    pqc_cfg: PqcClientConfig,
) -> Result<Map<String, Value>, ControllerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session: Option<PqcIpcClientSession> =
        if pqc_cfg.policy == IpcTransportPolicy::CompatibilityLocalUnix {
            stream
                .write_all(&serialized_payload)
                .await
                .map_err(|e| map_connected_io_error("failed writing request", e))?;
            stream
                .flush()
                .await
                .map_err(|e| map_connected_io_error("failed flushing request", e))?;
            None
        } else {
            let (sess, hello) = tokio::task::spawn_blocking(move || {
                let mut s = PqcIpcClientSession::new(pqc_cfg, None)?;
                let h = s.start_handshake()?;
                Ok::<_, PqcError>((s, h))
            })
            .await
            .map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "CNSA 2.0 handshake initialization failed ({e})"
                )))
            })?
            .map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "CNSA 2.0 handshake initialization failed ({e})"
                )))
            })?;
            let mut hello_line = serde_json::to_vec(&hello).map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "IPC client initialization failed ({e})"
                )))
            })?;
            hello_line.push(b'\n');
            stream
                .write_all(&hello_line)
                .await
                .map_err(|e| map_connected_io_error("failed sending ClientHello", e))?;
            stream
                .flush()
                .await
                .map_err(|e| map_connected_io_error("failed flushing ClientHello", e))?;
            Some(sess)
        };

    let mut line_reader = IncrementalLineReader::new(if session.is_some() {
        MAX_IPC_HANDSHAKE_LINE_BYTES
    } else {
        MAX_IPC_RESPONSE_LINE_BYTES
    });
    loop {
        let Some(line_bytes) = line_reader.read_next_line(&mut stream).await? else {
            return Err(ControllerError::Ipc(IpcError::protocol(
                "closed the connection without answering",
            )));
        };

        let Some(sess) = session.as_ref() else {
            let Value::Object(obj) = parse_json_object_line(&line_bytes)? else {
                unreachable!();
            };
            let _ = stream.shutdown().await;
            return Ok(obj);
        };

        if !sess.is_authenticated() {
            let parsed = parse_json_object_line(&line_bytes)?;
            let mut owned_sess = session.take().expect("session present");
            let (mut returned_sess, finish) = tokio::task::spawn_blocking(move || {
                let fin = owned_sess.process_server_hello(&parsed)?;
                Ok::<_, PqcError>((owned_sess, fin))
            })
            .await
            .map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "CNSA 2.0 handshake failed ({e})"
                )))
            })?
            .map_err(map_pqc_handshake_error)?;
            let mut finish_line = serde_json::to_vec(&finish).map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "CNSA 2.0 handshake failed ({e})"
                )))
            })?;
            finish_line.push(b'\n');
            stream
                .write_all(&finish_line)
                .await
                .map_err(|e| map_connected_io_error("failed sending ClientFinish", e))?;
            stream
                .flush()
                .await
                .map_err(|e| map_connected_io_error("failed flushing ClientFinish", e))?;

            let payload_clone = payload.clone();
            let (returned_sess, frame_line) = tokio::task::spawn_blocking(move || {
                let line = returned_sess.encrypt_outgoing_frame_line(&payload_clone)?;
                Ok::<_, PqcError>((returned_sess, line))
            })
            .await
            .map_err(|e| {
                ControllerError::Ipc(IpcError::protocol(format!(
                    "CNSA 2.0 handshake failed ({e})"
                )))
            })?
            .map_err(map_pqc_handshake_error)?;
            session = Some(returned_sess);
            if session
                .as_ref()
                .is_some_and(PqcIpcClientSession::is_authenticated)
            {
                line_reader.set_max_bytes(MAX_IPC_RESPONSE_LINE_BYTES);
            }
            stream
                .write_all(&frame_line)
                .await
                .map_err(|e| map_connected_io_error("failed sending encrypted request", e))?;
            stream
                .flush()
                .await
                .map_err(|e| map_connected_io_error("failed flushing encrypted request", e))?;
            continue;
        }

        let mut owned_sess = session.take().expect("session present");
        let decrypted = tokio::task::spawn_blocking(move || {
            owned_sess.decrypt_incoming_frame_bytes(&line_bytes)
        })
        .await
        .map_err(|e| {
            ControllerError::Ipc(IpcError::protocol(format!(
                "CNSA 2.0 frame decryption failed ({e})"
            )))
        })?
        .map_err(|e| ControllerError::Ipc(IpcError::protocol(e.to_string())))?;
        let _ = stream.shutdown().await;
        return Ok(decrypted);
    }
}

fn parse_json_object_line(line_bytes: &[u8]) -> Result<Value, ControllerError> {
    let line_str = std::str::from_utf8(line_bytes)
        .map_err(|_| ControllerError::Ipc(IpcError::protocol("returned invalid UTF-8 response")))?;
    let parsed: Value = serde_json::from_str(line_str).map_err(|_| {
        ControllerError::Ipc(IpcError::protocol("returned an unparseable response"))
    })?;
    if !parsed.is_object() {
        return Err(ControllerError::Ipc(IpcError::protocol(
            "returned a malformed response that is not a JSON object",
        )));
    }
    Ok(parsed)
}

fn map_connected_io_error(context: &str, err: std::io::Error) -> ControllerError {
    ControllerError::Ipc(IpcError::protocol(format!(
        "connection failed after the request was sent ({context}: {err})"
    )))
}

fn map_pqc_handshake_error(err: PqcError) -> ControllerError {
    ControllerError::Ipc(IpcError::protocol(err.to_string()))
}

/// O(N) byte-level newline line reader supporting multi-byte UTF-8 split across chunks
/// and enforcing a hard upper line-size bound.
pub struct IncrementalLineReader {
    pending: Vec<u8>,
    max_bytes: usize,
}

impl IncrementalLineReader {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            pending: Vec::new(),
            max_bytes,
        }
    }

    pub(crate) fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    pub async fn read_next_line<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, ControllerError> {
        let mut scan_from = 0usize;
        loop {
            if let Some(rel) = self.pending[scan_from..].iter().position(|&b| b == b'\n') {
                let nl = scan_from + rel;
                if nl > self.max_bytes {
                    return Err(ControllerError::Ipc(IpcError::protocol(format!(
                        "IPC message line exceeds {} byte limit",
                        self.max_bytes
                    ))));
                }
                let line = self.pending[..nl].to_vec();
                self.pending.drain(..=nl);
                return Ok(Some(line));
            }
            scan_from = self.pending.len();
            if self.pending.len() > self.max_bytes {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "IPC message line exceeds {} byte limit",
                    self.max_bytes
                ))));
            }

            let mut chunk = [0u8; 16 * 1024];
            let n = reader
                .read(&mut chunk)
                .await
                .map_err(|e| map_connected_io_error("connection read failed", e))?;
            if n == 0 {
                return Ok(None);
            }
            if let Some(rel) = chunk[..n].iter().position(|&b| b == b'\n') {
                if self.pending.len() + rel > self.max_bytes {
                    return Err(ControllerError::Ipc(IpcError::protocol(format!(
                        "IPC message line exceeds {} byte limit",
                        self.max_bytes
                    ))));
                }
            } else if self.pending.len() + n > self.max_bytes {
                return Err(ControllerError::Ipc(IpcError::protocol(format!(
                    "IPC message line exceeds {} byte limit",
                    self.max_bytes
                ))));
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Formats an operator-actionable IPC failure message matching TS parity.
pub fn describe_ipc_failure(error: &IpcError, socket_path: &Path, relay_hint: &str) -> IpcError {
    let not_retried = "The command may still have run in Chrome, so it was not retried.";
    let path_str = socket_path.display();
    match error.kind {
        crate::error::IpcFailureKind::Unavailable => IpcError::unavailable(format!(
            "NATIVE_IPC_UNAVAILABLE: Native Messaging IPC at {path_str} is unavailable ({}). \
Zero-ports Native Messaging is the primary protocol. Fallback to network relay requires explicit activation ({relay_hint}).",
            error.message
        )),
        crate::error::IpcFailureKind::Timeout => IpcError::timeout(format!(
            "NATIVE_IPC_TIMEOUT: Native host at {path_str} accepted the request but {}. \
A healthy host answers a slow Chrome with its own timeout before this, so the host is probably wedged. \
Run `npm run watchdog` to confirm: it probes with hostPing, which the host answers locally without Chrome. {not_retried}",
            error.message
        )),
        crate::error::IpcFailureKind::Protocol => {
            if error.message.starts_with("refused ") {
                IpcError::protocol(format!(
                    "NATIVE_IPC_PROTOCOL_ERROR: Refused insecure IPC socket at {path_str}: {}. \
Check ownership and permissions on the socket path and its parent directory. The request was not sent.",
                    error.message
                ))
            } else {
                IpcError::protocol(format!(
                    "NATIVE_IPC_PROTOCOL_ERROR: Native host at {path_str} {}. \
Run `npm run watchdog` to check whether the host is still alive. {not_retried}",
                    error.message
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::MAX_IPC_HANDSHAKE_LINE_BYTES;
    use crate::pqc::policy::cnsa2_strict_floor;
    use crate::pqc::primitives::HybridSigningKeypair;
    use serde_json::json;

    #[tokio::test]
    async fn regression_incremental_line_reader_rejects_coalesced_overlimit_line() {
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        let mut line_reader = IncrementalLineReader::new(64);
        writer
            .write_all(b"short\n01234567890123456789\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let first = line_reader
            .read_next_line(&mut reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, b"short");
        // Lower cap to 8 bytes while the second 20-byte line is already coalesced in pending buffer.
        line_reader.set_max_bytes(8);
        let err = line_reader.read_next_line(&mut reader).await.unwrap_err();
        assert!(matches!(
            err,
            ControllerError::Ipc(ref e) if e.kind == crate::error::IpcFailureKind::Protocol
        ));
    }

    #[tokio::test]
    async fn regression_send_ipc_on_stream_caps_handshake_line_at_1mib() {
        let server_kp = HybridSigningKeypair::generate().unwrap();
        let client_kp = HybridSigningKeypair::generate().unwrap();
        let cfg = PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(client_kp),
            floor_file_path: None,
        };
        let (mut server_stream, client_stream) = tokio::io::duplex(2 * 1024 * 1024);
        tokio::spawn(async move {
            // Drain ClientHello line first, then send >1 MiB ServerHello line.
            let mut srv_reader = IncrementalLineReader::new(MAX_IPC_HANDSHAKE_LINE_BYTES);
            let _ = srv_reader.read_next_line(&mut server_stream).await;
            let mut huge = Vec::with_capacity(MAX_IPC_HANDSHAKE_LINE_BYTES + 16);
            huge.extend_from_slice(b"{\"pad\":\"");
            huge.resize(MAX_IPC_HANDSHAKE_LINE_BYTES + 1, b'x');
            huge.extend_from_slice(b"\"}\n");
            let _ = server_stream.write_all(&huge).await;
            let _ = server_stream.flush().await;
        });
        let payload = json!({ "id": 1, "action": "hostPing" });
        let serialized = serde_json::to_vec(&payload).unwrap();
        let err = send_ipc_on_stream(client_stream, &payload, serialized, cfg)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ControllerError::Ipc(ref e)
                    if e.kind == crate::error::IpcFailureKind::Protocol
                        && e.message.contains("1048576")
            ),
            "expected 1 MiB handshake cap rejection, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn regression_check_unix_socket_security_rejects_non_socket_and_loose_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("not-a-socket");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_unix_socket_security(&file).is_err());

        let sock = tmp.path().join("loose.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(check_unix_socket_security(&sock).is_err());
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_unix_socket_security(&sock).is_ok());
    }
}
