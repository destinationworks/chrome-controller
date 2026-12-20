//! Chrome Native Messaging host with CNSA 2.0 PQC IPC, multi-profile leader-peer mesh,
//! guarded secret extraction/injection, and browser output quarantine.

use crate::chrome_wait::{
    chrome_wait_ms, fits_remaining_budget, longest_wait_ms, peer_forward_timeout_ms,
    routed_request_budget_ms, HOST_LOCAL_WAIT_MS, PEER_FORWARD_MARGIN_MS, PROFILE_PROBE_WAIT_MS,
    ROUTING_COLLISION_GRACE_MS, ROUTING_PROBE_WAIT_MS,
};
use crate::constants::{
    is_allowed_batch_action, is_allowed_batch_cdp_method, is_disallowed_top_level_cdp_method,
    is_tab_targeted_action, MAX_BATCH_ACTIONS, MAX_HOST_TO_EXTENSION_BYTES,
    MAX_IPC_HANDSHAKE_LINE_BYTES, MAX_IPC_LINE_BYTES, MAX_NATIVE_MESSAGE_BYTES,
};
use crate::discovery::{normalize_instance_name, read_discovery};
use crate::guarded::{
    build_guarded_extraction_expression_with_nonce, build_guarded_injection_expression,
    strip_internal_sensitive_params, validate_guard_ttl, SensitiveGuardRegistry,
    MAX_SENSITIVE_GUARDS, MAX_SENSITIVE_VALUE_BYTES,
};
use crate::ipc_client::{IncrementalLineReader, MAX_IPC_RESPONSE_LINE_BYTES};
use crate::paths::{get_socket_path, pid_file_path_for_socket};
use crate::pqc::policy::IpcTransportPolicy;
use crate::pqc::primitives::{
    constant_time_equal, encode_hex, random_bytes, HybridSignature, HybridVerifyingKey,
    SHA384_DIGEST_LEN,
};
use crate::pqc::session::{
    PqcClientConfig, PqcFrameReader, PqcFrameWriter, PqcIpcClientSession, PqcIpcServerSession,
    PqcServerConfig,
};
use crate::pqc::store::{load_pqc_client_config, load_pqc_server_config};
use crate::tool_helpers::finite_number_or_default;
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Notify, Semaphore};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};

const PEER_RECONNECT_BASE_MS: u64 = 20;
const PEER_RECONNECT_MAX_MS: u64 = 2000;
const MAX_PEERS: usize = 32;
const MAX_IPC_CONNECTIONS: usize = 128;
const IPC_WRITER_QUEUE_CAPACITY: usize = 256;
const PEER_REGISTER_DOMAIN: &[u8] = b"chrome-controller-peer-register-v1";

/// Leader-to-peer request, never sent to Chrome or accepted from IPC clients:
/// the peer answers "is this tab yours?" for a guarded action, falling back to
/// metadata-only admission when its own output lock refuses `hasTab`.
const GUARDED_OWNERSHIP_PROBE: &str = "__probeGuardedTarget";
/// Leader-to-peer recovery close after a failed leader-side guard registration.
/// Never accepted from external IPC clients (it bypasses the output lock to close a secret tab).
const RECOVERY_REMOVE_TAB: &str = "__recoveryRemoveTab";
const OUTPUT_LOCK_PREFIX: &str = "Browser output is locked";
const OUTPUT_QUARANTINED_PREFIX: &str = "Browser output is quarantined";

fn is_metadata_only_action(action: &str) -> bool {
    matches!(
        action,
        "hasTab" | "hasWindow" | "getProfileSummary" | "preflightSecretTarget"
    )
}

fn is_broadcast_action(action: &str) -> bool {
    matches!(
        action,
        "queryTabs" | "cleanupManagedTabs" | "setOverlayHidden" | "getOverlayState"
    )
}

fn is_output_lock_or_quarantine_error(msg: &str) -> bool {
    msg.starts_with(OUTPUT_LOCK_PREFIX) || msg.starts_with(OUTPUT_QUARANTINED_PREFIX)
}

fn is_permanent_peer_rejection(msg: &str) -> bool {
    msg.contains("conflicts with leader")
        || msg.contains("Invalid peer profileId")
        || msg.contains("Unauthorized peer registration")
        || msg.contains("peerAuthSignature")
}

enum PeerAuthMode<'a> {
    Compat,
    Strict {
        server_vk: &'a HybridVerifyingKey,
        transcript_hash: &'a [u8; SHA384_DIGEST_LEN],
    },
}

fn create_target_score(summary: &Map<String, Value>) -> u8 {
    if summary.get("hasFocusedWindow").and_then(Value::as_bool) == Some(true) {
        3
    } else if finite_number_or_default(summary.get("windowCount"), 0.0) > 0.0 {
        2
    } else if finite_number_or_default(summary.get("tabCount"), 0.0) > 0.0 {
        1
    } else {
        0
    }
}

/// Runs routing probes concurrently; resolves when all answer or `grace_ms` after
/// the first answer matching `is_decisive`. Unanswered probes yield `None` while
/// spawned probe tasks run to their own timeout so `pending_requests` clears cleanly.
async fn settle_routing_probes<T, Fut, F>(
    probes: Vec<Fut>,
    is_decisive: Option<F>,
    grace_ms: u64,
) -> Vec<Option<T>>
where
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
    F: Fn(&T) -> bool,
{
    let total = probes.len();
    let mut results: Vec<Option<T>> = (0..total).map(|_| None).collect();
    if total == 0 {
        return results;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<(usize, T)>();
    for (idx, probe) in probes.into_iter().enumerate() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let val = probe.await;
            let _ = tx.send((idx, val));
        });
    }
    drop(tx);

    let mut remaining = total;
    let mut grace_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    loop {
        tokio::select! {
            biased;
            msg = rx.recv() => {
                let Some((idx, val)) = msg else { break; };
                let decisive = is_decisive.as_ref().is_some_and(|pred| pred(&val));
                results[idx] = Some(val);
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
                if decisive && grace_sleep.is_none() {
                    grace_sleep = Some(Box::pin(tokio::time::sleep(Duration::from_millis(grace_ms))));
                }
            }
            _ = async {
                if let Some(ref mut sleep) = grace_sleep {
                    sleep.as_mut().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                break;
            }
        }
    }
    results
}

/// Current role of a native messaging host instance within the multi-profile mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRole {
    Starting,
    Leader,
    Peer,
    Closed,
}

impl HostRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Leader => "leader",
            Self::Peer => "peer",
            Self::Closed => "closed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Clone)]
struct WriterBackpressure {
    backpressured: Arc<AtomicBool>,
    close_notify: Arc<Notify>,
}

impl WriterBackpressure {
    async fn wait(&self) {
        loop {
            let notified = self.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.backpressured.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
struct ConnectionWriter {
    tx: mpsc::Sender<Value>,
    signal: WriterBackpressure,
}

impl ConnectionWriter {
    fn channel(capacity: usize) -> (Self, mpsc::Receiver<Value>, WriterBackpressure) {
        let (tx, rx) = mpsc::channel(capacity);
        let signal = WriterBackpressure {
            backpressured: Arc::new(AtomicBool::new(false)),
            close_notify: Arc::new(Notify::new()),
        };
        let writer = Self {
            tx,
            signal: signal.clone(),
        };
        (writer, rx, signal)
    }

    fn send(&self, payload: Value) -> bool {
        match self.tx.try_send(payload) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.signal.backpressured.store(true, Ordering::Release);
                self.signal.close_notify.notify_waiters();
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    fn is_backpressured(&self) -> bool {
        self.signal.backpressured.load(Ordering::Acquire)
    }

    async fn wait_backpressured(&self) {
        self.signal.wait().await;
    }
}

struct PeerConnection {
    conn_id: u64,
    profile_id: String,
    pid: u64,
    extension_id: Option<String>,
    started_at: u64,
    sensitive_extraction_in_progress: bool,
    browser_output_quarantined: bool,
    writer: ConnectionWriter,
    abort_tx: Option<oneshot::Sender<()>>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

#[derive(Clone)]
enum TargetRef {
    Local {
        profile_id: String,
    },
    Peer {
        conn_id: u64,
        profile_id: String,
        writer: ConnectionWriter,
    },
}

impl TargetRef {
    fn profile_id(&self) -> &str {
        match self {
            Self::Local { profile_id } | Self::Peer { profile_id, .. } => profile_id,
        }
    }
}

#[derive(Default)]
struct GuardState {
    guards: SensitiveGuardRegistry,
    reserved_guard_slots: usize,
    sensitive_extraction_in_progress: bool,
    browser_output_quarantined: bool,
    output_lock_epoch: u64,
    in_flight_ordinary_ops: usize,
}

struct ReservedGuardSlot {
    inner: Arc<HostInner>,
}

impl Drop for ReservedGuardSlot {
    fn drop(&mut self) {
        let mut g = self
            .inner
            .guard_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.reserved_guard_slots = g.reserved_guard_slots.saturating_sub(1);
    }
}

struct HostIdentity {
    profile_id: String,
    extension_id: Option<String>,
    chrome_connected: bool,
    last_chrome_message_at: Option<u64>,
}

struct MeshState {
    /// This host's own profile identity. It lives under the mesh lock so that no
    /// path can hold an identity lock and a mesh lock in opposite orders.
    identity: HostIdentity,
    role: HostRole,
    peers: HashMap<u64, PeerConnection>,
    peer_conn_seq: u64,
    leader_writer: Option<ConnectionWriter>,
    leader_abort_tx: Option<oneshot::Sender<()>>,
    reconnect_attempt: u32,
    reconnect_scheduled: bool,
    peer_rejection_halted: bool,
    socket_identity: Option<SocketIdentity>,
    pid_file_written: bool,
    accept_task: Option<JoinHandle<()>>,
}

struct PendingRequestEntry {
    action: String,
    tx: oneshot::Sender<Result<Value, String>>,
}

struct HostInner {
    socket_path: PathBuf,
    pqc_dir: Option<PathBuf>,
    auto_provision_pqc: bool,
    started_at_ms: u64,
    chrome_out_tx: Mutex<Option<mpsc::UnboundedSender<Zeroizing<Vec<u8>>>>>,
    pending_requests: Mutex<HashMap<u64, PendingRequestEntry>>,
    request_id_counter: AtomicU64,
    peer_request_id_counter: AtomicU64,
    guard_state: Mutex<GuardState>,
    mesh: Mutex<MeshState>,
    pqc_server_cfg: Mutex<Option<PqcServerConfig>>,
    ipc_conn_semaphore: Arc<Semaphore>,
    close_lock: Mutex<()>,
    closed: AtomicBool,
    cleanup_finished: AtomicBool,
    close_notify: Notify,
}

type ReadyReceiverSlot = Arc<Mutex<Option<oneshot::Receiver<Result<(), String>>>>>;

/// Handle to a running [`NativeMessagingHost`].
#[derive(Clone)]
pub struct NativeHostHandle {
    inner: Arc<HostInner>,
    ready_rx: ReadyReceiverSlot,
}

impl NativeHostHandle {
    /// Awaits initial leader socket bind or peer registration.
    pub async fn ready(&self) -> Result<(), String> {
        let rx = {
            let mut guard = self.ready_rx.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        match rx {
            Some(r) => r
                .await
                .unwrap_or_else(|_| Err("Native Host startup cancelled".to_string())),
            None => Ok(()),
        }
    }

    pub fn liveness_snapshot(&self) -> Value {
        self.inner.liveness_snapshot()
    }

    pub fn host_topology_snapshot(&self) -> Value {
        self.inner.host_topology_snapshot()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn available_ipc_permits(&self) -> usize {
        self.inner.ipc_conn_semaphore.available_permits()
    }

    /// Waits until the host closes and finishes socket/PID cleanup.
    pub async fn wait_until_closed(&self) {
        loop {
            let notified = self.inner.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.cleanup_finished.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Gracefully shuts down listeners, peer links, Chrome stdio, and owned socket/PID files.
    pub fn close(&self) {
        self.inner.close();
    }
}

/// Starts the native messaging host bound to OS stdin/stdout and the configured IPC socket.
pub fn start_native_host(
    custom_socket_path: Option<PathBuf>,
    pqc_dir: Option<PathBuf>,
    argv: &[String],
) -> NativeHostHandle {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    start_native_host_with_stdio(custom_socket_path, pqc_dir, argv, stdin, stdout)
}

/// Starts the native messaging host over arbitrary async Chrome streams (for production & tests).
pub fn start_native_host_with_stdio<R, W>(
    custom_socket_path: Option<PathBuf>,
    pqc_dir: Option<PathBuf>,
    argv: &[String],
    chrome_in: R,
    chrome_out: W,
) -> NativeHostHandle
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let env_socket = std::env::var("CHROME_CONTROLLER_SOCKET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_pqc = std::env::var("CHROME_CONTROLLER_PQC_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let auto_provision_pqc = custom_socket_path.is_none()
        && env_socket.is_none()
        && env_pqc.is_none()
        && pqc_dir.is_none();

    let socket_path = custom_socket_path.unwrap_or_else(get_socket_path);
    let rand_suffix = random_bytes::<4>()
        .map(|b| crate::pqc::primitives::encode_hex(&*b))
        .unwrap_or_else(|_| "00000000".to_string());
    let profile_id = format!("host-{}-{rand_suffix}", std::process::id());
    let extension_id = extract_extension_id_from_argv(argv);

    let (chrome_out_tx, chrome_out_rx) = mpsc::unbounded_channel();
    let inner = Arc::new(HostInner {
        socket_path,
        pqc_dir,
        auto_provision_pqc,
        started_at_ms: now_ms(),
        chrome_out_tx: Mutex::new(Some(chrome_out_tx)),
        pending_requests: Mutex::new(HashMap::new()),
        request_id_counter: AtomicU64::new(1),
        peer_request_id_counter: AtomicU64::new(1),
        guard_state: Mutex::new(GuardState::default()),
        mesh: Mutex::new(MeshState {
            identity: HostIdentity {
                profile_id,
                extension_id,
                chrome_connected: true,
                last_chrome_message_at: None,
            },
            role: HostRole::Starting,
            peers: HashMap::new(),
            peer_conn_seq: 1,
            leader_writer: None,
            leader_abort_tx: None,
            reconnect_attempt: 0,
            reconnect_scheduled: false,
            peer_rejection_halted: false,
            socket_identity: None,
            pid_file_written: false,
            accept_task: None,
        }),
        pqc_server_cfg: Mutex::new(None),
        ipc_conn_semaphore: Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS)),
        close_lock: Mutex::new(()),
        closed: AtomicBool::new(false),
        cleanup_finished: AtomicBool::new(false),
        close_notify: Notify::new(),
    });

    spawn_chrome_writer(chrome_out, chrome_out_rx, Arc::clone(&inner));
    spawn_chrome_reader(chrome_in, Arc::clone(&inner));

    let (ready_tx, ready_rx) = oneshot::channel();
    let startup_inner = Arc::clone(&inner);
    tokio::spawn(async move {
        let res = startup_inner.setup_ipc_or_join_leader(true).await;
        if let Err(ref msg) = res {
            eprintln!("Native Messaging host startup failed: {msg}");
        }
        let _ = ready_tx.send(res);
    });

    NativeHostHandle {
        inner,
        ready_rx: Arc::new(Mutex::new(Some(ready_rx))),
    }
}

fn spawn_chrome_writer<W>(
    mut chrome_out: W,
    mut rx: mpsc::UnboundedReceiver<Zeroizing<Vec<u8>>>,
    inner: Arc<HostInner>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if inner.closed.load(Ordering::Acquire) {
                break;
            }
            if let Err(err) = chrome_out.write_all(&frame).await {
                eprintln!("Chrome Native Messaging stdout write error: {err}");
                break;
            }
            let _ = chrome_out.flush().await;
        }
    });
}

fn spawn_chrome_reader<R>(mut chrome_in: R, inner: Arc<HostInner>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut len_buf = [0u8; 4];
        loop {
            if inner.closed.load(Ordering::Acquire) {
                break;
            }
            match chrome_in.read_exact(&mut len_buf).await {
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::UnexpectedEof => {
                    eprintln!("Chrome Native Messaging stdin closed");
                    inner.close();
                    break;
                }
                Err(err) => {
                    eprintln!("Chrome Native Messaging stdin error: {err}");
                    inner.close();
                    break;
                }
            }
            let frame_len = u32::from_le_bytes(len_buf) as usize;
            if frame_len > MAX_NATIVE_MESSAGE_BYTES {
                eprintln!(
                    "Chrome Native Messaging frame exceeds maximum size ({frame_len} > {MAX_NATIVE_MESSAGE_BYTES} bytes)"
                );
                inner.close();
                break;
            }
            let mut body = zeroize::Zeroizing::new(vec![0u8; frame_len]);
            if let Err(err) = chrome_in.read_exact(&mut body).await {
                if err.kind() == ErrorKind::UnexpectedEof {
                    eprintln!("Chrome Native Messaging stdin closed");
                } else {
                    eprintln!("Chrome Native Messaging stdin error: {err}");
                }
                inner.close();
                break;
            }
            match serde_json::from_slice::<Value>(&body) {
                Ok(Value::Object(obj)) => inner.handle_message_from_chrome(obj),
                Ok(_) => eprintln!("Ignoring non-object Native Messaging payload from Chrome"),
                Err(err) => eprintln!("Failed to parse JSON from Chrome: {err}"),
            }
        }
    });
}

struct ExtractionLockGuard {
    inner: Arc<HostInner>,
    armed: bool,
    quarantine_on_drop: bool,
}

impl ExtractionLockGuard {
    fn disarm(&mut self) {
        self.quarantine_on_drop = false;
        self.armed = false;
    }
}

impl Drop for ExtractionLockGuard {
    fn drop(&mut self) {
        if self.armed {
            {
                let mut g = self
                    .inner
                    .guard_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                g.sensitive_extraction_in_progress = false;
                if self.quarantine_on_drop {
                    g.browser_output_quarantined = true;
                }
                g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
            }
            self.inner.notify_leader_guard_state();
        }
    }
}

struct OrdinaryOpGuard {
    inner: Arc<HostInner>,
    armed: bool,
}

impl OrdinaryOpGuard {
    fn finish(&mut self, g: &mut GuardState) {
        if self.armed {
            g.in_flight_ordinary_ops = g.in_flight_ordinary_ops.saturating_sub(1);
            self.armed = false;
        }
    }
}

impl Drop for OrdinaryOpGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut g = self
                .inner
                .guard_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.in_flight_ordinary_ops = g.in_flight_ordinary_ops.saturating_sub(1);
            self.armed = false;
        }
    }
}

impl HostInner {
    fn notify_leader_guard_state(&self) {
        let (locked, quarantined) = {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.sensitive_extraction_in_progress,
                g.browser_output_quarantined,
            )
        };
        let leader_writer = {
            let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            if mesh.role == HostRole::Peer {
                mesh.leader_writer.clone()
            } else {
                None
            }
        };
        if let Some(writer) = leader_writer {
            writer.send(json!({
                "type": "peerUpdate",
                "sensitiveExtractionInProgress": locked,
                "browserOutputQuarantined": quarantined,
            }));
        }
    }

    fn send_to_chrome(&self, payload: &Value) -> Result<(), String> {
        let body = Zeroizing::new(serde_json::to_vec(payload).map_err(|e| e.to_string())?);
        if body.len() > MAX_HOST_TO_EXTENSION_BYTES {
            return Err(format!(
                "Native Messaging payload exceeds {MAX_HOST_TO_EXTENSION_BYTES}-byte host-to-extension limit"
            ));
        }
        let mut frame = Zeroizing::new(Vec::with_capacity(4 + body.len()));
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        let tx = {
            let guard = self.chrome_out_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .cloned()
                .ok_or_else(|| "Native Messaging host is closing".to_string())?
        };
        tx.send(frame)
            .map_err(|_| "Chrome stdout channel is closed".to_string())
    }

    fn handle_message_from_chrome(self: &Arc<Self>, mut msg: Map<String, Value>) {
        let now = now_ms();
        {
            let mut mesh_guard = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let id = &mut mesh_guard.identity;
            id.last_chrome_message_at = Some(now);
        }
        if let Some(id_val) = msg.get("id").and_then(|v| v.as_u64()) {
            let entry = {
                let mut pending = self
                    .pending_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                pending.remove(&id_val)
            };
            if let Some(entry) = entry {
                if let Some(err) = msg.get("error").filter(|v| {
                    !v.is_null()
                        && **v != Value::Bool(false)
                        && !matches!(v, Value::String(s) if s.is_empty())
                }) {
                    let msg_str = err
                        .as_str()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| err.to_string());
                    let _ = entry.tx.send(Err(msg_str));
                } else {
                    let result = msg.remove("result").unwrap_or(Value::Null);
                    let _ = entry.tx.send(Ok(result));
                }
            }
            return;
        }

        let action = msg.get("action").and_then(Value::as_str).unwrap_or("");
        if action == "getRelayConfig" {
            self.send_relay_config_to_chrome();
            return;
        }
        if action == "hello" {
            let requested_profile = msg
                .get("profileId")
                .and_then(Value::as_str)
                .filter(|s| is_valid_profile_id(s))
                .map(|s| s.to_string());
            let requested_ext = msg
                .get("extensionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            let (locked, quarantined) = {
                let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    g.sensitive_extraction_in_progress,
                    g.browser_output_quarantined,
                )
            };
            // Update the identity and find peers it now collides with in one
            // critical section, so a peer registering meanwhile is either seen
            // here or refused by `accept_peer_registration`.
            let (new_pid, new_ext, conflicts, leader_writer, resume_reelection) = {
                let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                let prev_pid = mesh.identity.profile_id.clone();
                if let Some(ref pid) = requested_profile {
                    mesh.identity.profile_id = pid.clone();
                }
                if let Some(ref ext) = requested_ext {
                    mesh.identity.extension_id = Some(ext.clone());
                }
                let new_pid = mesh.identity.profile_id.clone();
                let profile_changed = new_pid != prev_pid;
                let conflict_ids: Vec<u64> =
                    if requested_profile.is_some() && mesh.role != HostRole::Peer {
                        mesh.peers
                            .values()
                            .filter(|p| p.profile_id == new_pid)
                            .map(|p| p.conn_id)
                            .collect()
                    } else {
                        Vec::new()
                    };
                let conflicts = remove_peers(&mut mesh, conflict_ids);
                let leader_writer = if mesh.role == HostRole::Peer {
                    mesh.leader_writer.clone()
                } else {
                    None
                };
                let resume_reelection = mesh.role == HostRole::Starting
                    && mesh.peer_rejection_halted
                    && profile_changed;
                if resume_reelection {
                    mesh.peer_rejection_halted = false;
                    mesh.reconnect_attempt = 0;
                }
                (
                    new_pid,
                    mesh.identity.extension_id.clone(),
                    conflicts,
                    leader_writer,
                    resume_reelection,
                )
            };
            for peer in conflicts {
                finish_closed_peer(
                    peer,
                    &format!("Peer {new_pid} conflicts with leader profileId"),
                );
            }

            if let Some(writer) = leader_writer {
                writer.send(json!({
                    "type": "peerUpdate",
                    "profileId": new_pid,
                    "extensionId": new_ext,
                    "sensitiveExtractionInProgress": locked,
                    "browserOutputQuarantined": quarantined,
                }));
            } else if resume_reelection {
                self.schedule_leader_reelection();
            }
            return;
        }

        let (locked, quarantined) = {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.sensitive_extraction_in_progress,
                g.browser_output_quarantined,
            )
        };
        if locked || quarantined {
            return;
        }
        let sanitized = self.sanitize_sensitive_output(Value::Object(msg));
        eprintln!("Received event from Chrome Extension: {sanitized}");
    }

    fn send_relay_config_to_chrome(&self) {
        let instance_raw =
            std::env::var("CHROME_CONTROLLER_INSTANCE").unwrap_or_else(|_| "default".into());
        let instance = normalize_instance_name(&instance_raw).unwrap_or_else(|_| "default".into());
        let Some(discovery) = read_discovery(&instance) else {
            let _ = self.send_to_chrome(&json!({ "event": "relayConfigUnavailable" }));
            return;
        };
        let _ = self.send_to_chrome(&json!({
            "event": "relayConfig",
            "relay": {
                "instance": instance,
                "wsPort": discovery.ws_port,
                "apiKey": discovery.api_key,
                "pid": discovery.pid,
                "startedAt": discovery.started_at,
            }
        }));
    }

    async fn request_from_chrome(
        &self,
        action: &str,
        params: &Map<String, Value>,
        internal_sensitive: bool,
    ) -> Result<Value, String> {
        let mut forwarded = if internal_sensitive {
            let mut m = params.clone();
            m.insert("sensitive".to_string(), Value::Bool(true));
            m
        } else {
            strip_internal_sensitive_params(params)
        };

        let timeout_ms = chrome_wait_ms(action, &forwarded)?;
        let id = self.request_id_counter.fetch_add(1, Ordering::Relaxed);
        forwarded.insert("id".to_string(), Value::from(id));
        forwarded.insert("action".to_string(), Value::String(action.to_string()));

        struct PendingRequestGuard<'a> {
            pending: &'a Mutex<HashMap<u64, PendingRequestEntry>>,
            id: u64,
            armed: bool,
        }
        impl Drop for PendingRequestGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                    p.remove(&self.id);
                }
            }
        }

        let (tx, rx) = oneshot::channel();
        {
            if self.closed.load(Ordering::Acquire) {
                return Err("Native Messaging host is closing".to_string());
            }
            let mut pending = self
                .pending_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert(
                id,
                PendingRequestEntry {
                    action: action.to_string(),
                    tx,
                },
            );
        }
        let mut pending_guard = PendingRequestGuard {
            pending: &self.pending_requests,
            id,
            armed: true,
        };

        self.send_to_chrome(&Value::Object(forwarded))?;

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => {
                pending_guard.armed = false;
                res
            }
            Ok(Err(_)) => {
                pending_guard.armed = false;
                Err("Native Messaging host is closing".to_string())
            }
            Err(_) => Err(format!(
                "Native Messaging request timed out after {timeout_ms}ms"
            )),
        }
    }

    fn sanitize_sensitive_output(&self, value: Value) -> Value {
        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
        g.guards.sanitize_value(value)
    }

    fn sanitize_sensitive_error(&self, msg: &str) -> String {
        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
        g.guards.sanitize_str(msg)
    }

    fn try_begin_guarded_op(
        self: &Arc<Self>,
        lock_msg: &str,
    ) -> Result<ExtractionLockGuard, String> {
        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            if g.browser_output_quarantined {
                return Err("Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host".to_string());
            }
            let has_pending_page = {
                let p = self
                    .pending_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                p.values()
                    .any(|entry| !is_metadata_only_action(&entry.action))
            };
            if g.sensitive_extraction_in_progress
                || g.in_flight_ordinary_ops > 0
                || has_pending_page
            {
                return Err(lock_msg.to_string());
            }
            g.sensitive_extraction_in_progress = true;
            g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
        }
        self.notify_leader_guard_state();
        Ok(ExtractionLockGuard {
            inner: Arc::clone(self),
            armed: true,
            quarantine_on_drop: false,
        })
    }

    async fn admit_secret_target(&self, tab_id: u64) -> Result<(), String> {
        let mut params = Map::new();
        params.insert("targetTabId".to_string(), Value::from(tab_id));
        params.insert("sensitive".to_string(), Value::Bool(true));
        match self
            .request_from_chrome("preflightSecretTarget", &params, true)
            .await
        {
            Ok(Value::Object(obj))
                if obj.get("tabId").and_then(crate::chrome_wait::json_safe_u64) == Some(tab_id) =>
            {
                Ok(())
            }
            _ => Err("Guarded target admission failed; no secret operation started".to_string()),
        }
    }

    async fn extract_secret_guarded(
        self: &Arc<Self>,
        params: &Map<String, Value>,
    ) -> Result<Value, String> {
        {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            if g.browser_output_quarantined {
                return Err("Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host".to_string());
            }
        }
        let tab_id = extract_positive_int(params.get("tabId"))
            .ok_or_else(|| "Guarded extraction requires a valid tabId".to_string())?;
        let ttl = validate_guard_ttl(params.get("ttlSeconds"))?;
        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            g.guards.assert_capacity()?;
        }
        let guard_nonce =
            encode_hex(&*random_bytes::<16>().map_err(|e| format!("CSPRNG failure: {e}"))?);
        let expression = build_guarded_extraction_expression_with_nonce(params, &guard_nonce)?;
        let mut eval_params = Map::new();
        eval_params.insert("tabId".to_string(), Value::from(tab_id));
        eval_params.insert("expression".to_string(), Value::String(expression));
        eval_params.insert("returnByValue".to_string(), Value::Bool(true));
        eval_params.insert("awaitPromise".to_string(), Value::Bool(true));
        eval_params.insert("sensitive".to_string(), Value::Bool(true));
        eval_params.insert("guardTtlSeconds".to_string(), Value::from(ttl));
        validate_chrome_eval_frame_size(&eval_params)?;
        let mut lock = self.try_begin_guarded_op(
            "A guarded extraction or browser request is already in progress",
        )?;

        if let Err(err) = self.admit_secret_target(tab_id).await {
            drop(lock);
            return Err(err);
        }
        lock.quarantine_on_drop = true;

        let attempt: Result<Value, String> = async {
            let runtime_res = self
                .request_from_chrome("evaluateOnPage", &eval_params, true)
                .await?;
            let payload = runtime_res
                .get("result")
                .and_then(|r| r.get("value"))
                .or_else(|| runtime_res.get("value"))
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    "Guarded extraction returned an invalid response; no handle was created"
                        .to_string()
                })?;

            if payload.get("beforeSecret").and_then(Value::as_bool) == Some(true) {
                return Err(
                    "Guarded extraction failed before a secret was captured; no handle was created"
                        .to_string(),
                );
            }
            let secret = payload
                .get("secret")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    "Guarded extraction did not return a non-empty string; no handle was created"
                        .to_string()
                })?;

            // Register before validating remaining page metadata so subsequent errors/events are redacted.
            {
                let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                g.guards.register(secret, params.get("ttlSeconds"))?;
            }

            let guard_obj = payload.get("guard").and_then(Value::as_object);
            let nonce_ok = guard_obj
                .and_then(|o| o.get("guardNonce"))
                .and_then(Value::as_str)
                .is_some_and(|got| constant_time_equal(got.as_bytes(), guard_nonce.as_bytes()));
            let guarded = guard_obj
                .and_then(|o| o.get("guarded"))
                .and_then(Value::as_bool)
                == Some(true);
            let residual = guard_obj
                .and_then(|o| o.get("residual"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            if !nonce_ok || !guarded || residual != 0 {
                return Err(
                    "Post-extraction page guard could not verify reachable DOM/AX masking; no handle was created"
                        .to_string(),
                );
            }
            let masked = guard_obj
                .and_then(|o| o.get("masked"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(json!({ "value": secret, "masked": masked }))
        }
        .await;

        let out = match attempt {
            Ok(v) => Ok(v),
            Err(_) => {
                let mut rm_params = Map::new();
                rm_params.insert("tabId".to_string(), Value::from(tab_id));
                rm_params.insert("sensitive".to_string(), Value::Bool(true));
                rm_params.insert(
                    "reason".to_string(),
                    Value::String("guardedExtractionFailure".to_string()),
                );
                if self
                    .request_from_chrome("removeTab", &rm_params, true)
                    .await
                    .is_ok()
                {
                    Err("Guarded extraction failed; the source tab was closed and no handle was created".to_string())
                } else {
                    {
                        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                        g.browser_output_quarantined = true;
                        g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
                    }
                    Err("Guarded extraction failed and the source tab could not be closed; browser output is quarantined until the tab is closed manually".to_string())
                }
            }
        };

        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            g.sensitive_extraction_in_progress = false;
            g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
        }
        lock.disarm();
        self.notify_leader_guard_state();
        out
    }

    async fn inject_secret_guarded(
        self: &Arc<Self>,
        params: &Map<String, Value>,
    ) -> Result<Value, String> {
        {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            if g.browser_output_quarantined {
                return Err("Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host".to_string());
            }
        }
        let tab_id = extract_positive_int(params.get("tabId"))
            .ok_or_else(|| "Guarded injection requires a valid tabId".to_string())?;
        let selector = params
            .get("selector")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Guarded injection requires a non-empty selector".to_string())?;
        let value = params
            .get("value")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Guarded injection requires a non-empty string value".to_string())?;
        if value.len() > MAX_SENSITIVE_VALUE_BYTES {
            return Err("Guarded injection value exceeds the maximum size".to_string());
        }
        let ttl = validate_guard_ttl(params.get("ttlSeconds"))?;
        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            g.guards.remove_expired(now);
            if !g.guards.contains_value(value) {
                g.guards.assert_capacity()?;
            }
        }
        let expression = build_guarded_injection_expression(selector, value)?;
        let mut eval_params = Map::new();
        eval_params.insert("tabId".to_string(), Value::from(tab_id));
        eval_params.insert("expression".to_string(), Value::String(expression));
        eval_params.insert("returnByValue".to_string(), Value::Bool(true));
        eval_params.insert("awaitPromise".to_string(), Value::Bool(true));
        eval_params.insert("sensitive".to_string(), Value::Bool(true));
        eval_params.insert("guardTtlSeconds".to_string(), Value::from(ttl));
        validate_chrome_eval_frame_size(&eval_params)?;
        let mut lock = self.try_begin_guarded_op(
            "A guarded secret operation or browser request is already in progress",
        )?;

        if let Err(err) = self.admit_secret_target(tab_id).await {
            drop(lock);
            return Err(err);
        }
        lock.quarantine_on_drop = true;

        let attempt: Result<Value, String> = async {
            {
                let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                g.guards.register(value, params.get("ttlSeconds"))?;
            }

            let runtime_res = self
                .request_from_chrome("evaluateOnPage", &eval_params, true)
                .await?;
            let payload = runtime_res
                .get("result")
                .and_then(|r| r.get("value"))
                .or_else(|| runtime_res.get("value"))
                .and_then(Value::as_object);
            if payload
                .and_then(|p| p.get("injected"))
                .and_then(Value::as_bool)
                != Some(true)
            {
                return Err("Guarded injection could not verify the target value".to_string());
            }
            Ok(json!({ "injected": true }))
        }
        .await;

        let out = match attempt {
            Ok(v) => Ok(v),
            Err(_) => {
                let mut rm_params = Map::new();
                rm_params.insert("tabId".to_string(), Value::from(tab_id));
                rm_params.insert("sensitive".to_string(), Value::Bool(true));
                rm_params.insert(
                    "reason".to_string(),
                    Value::String("guardedInjectionFailure".to_string()),
                );
                if self
                    .request_from_chrome("removeTab", &rm_params, true)
                    .await
                    .is_ok()
                {
                    Err("Guarded injection failed; the target tab was closed".to_string())
                } else {
                    {
                        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                        g.browser_output_quarantined = true;
                        g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
                    }
                    Err("Guarded injection failed and the target tab could not be closed; browser output is quarantined until restart".to_string())
                }
            }
        };

        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            g.sensitive_extraction_in_progress = false;
            g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
        }
        lock.disarm();
        self.notify_leader_guard_state();
        out
    }

    fn liveness_snapshot(&self) -> Value {
        let now = now_ms();
        let (chrome_connected, last_chrome_message_at, peer_locked, peer_quarantined) = {
            let mesh_guard = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let id = &mesh_guard.identity;
            let p_locked = mesh_guard
                .peers
                .values()
                .any(|p| p.sensitive_extraction_in_progress);
            let p_quarantined = mesh_guard
                .peers
                .values()
                .any(|p| p.browser_output_quarantined);
            (
                id.chrome_connected,
                id.last_chrome_message_at,
                p_locked,
                p_quarantined,
            )
        };
        let pending_count = self
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let (local_locked, local_quarantined) = {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.sensitive_extraction_in_progress,
                g.browser_output_quarantined,
            )
        };
        // Keep hostPing strictly scalar-only (per-profile details live in hostStatus).
        json!({
            "pong": true,
            "pid": std::process::id(),
            "startedAt": self.started_at_ms,
            "uptimeMs": now.saturating_sub(self.started_at_ms),
            "chromeConnected": chrome_connected,
            "lastChromeMessageAt": last_chrome_message_at,
            "pendingRequests": pending_count,
            "sensitiveExtractionInProgress": local_locked,
            "browserOutputQuarantined": local_quarantined,
            "anySensitiveExtractionInProgress": local_locked || peer_locked,
            "anyBrowserOutputQuarantined": local_quarantined || peer_quarantined,
        })
    }

    fn host_topology_snapshot(&self) -> Value {
        let (local_locked, local_quarantined) = {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.sensitive_extraction_in_progress,
                g.browser_output_quarantined,
            )
        };
        // One mesh lock for identity, role and peers: a consistent snapshot.
        let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
        let profile_id = mesh.identity.profile_id.clone();
        let extension_id = mesh.identity.extension_id.clone();
        let mut any_locked = local_locked;
        let mut any_quarantined = local_quarantined;
        let mut profiles = vec![json!({
            "profileId": profile_id,
            "role": if mesh.role == HostRole::Peer { "peer" } else { "leader" },
            "pid": std::process::id(),
            "extensionId": extension_id,
            "startedAt": self.started_at_ms,
            "sensitiveExtractionInProgress": local_locked,
            "browserOutputQuarantined": local_quarantined,
        })];
        for peer in mesh.peers.values() {
            any_locked |= peer.sensitive_extraction_in_progress;
            any_quarantined |= peer.browser_output_quarantined;
            profiles.push(json!({
                "profileId": peer.profile_id,
                "role": "peer",
                "pid": peer.pid,
                "extensionId": peer.extension_id,
                "startedAt": peer.started_at,
                "sensitiveExtractionInProgress": peer.sensitive_extraction_in_progress,
                "browserOutputQuarantined": peer.browser_output_quarantined,
            }));
        }
        json!({
            "role": mesh.role.as_str(),
            "profileId": profile_id,
            "extensionId": extension_id,
            "peerCount": mesh.peers.len(),
            "sensitiveExtractionInProgress": local_locked,
            "browserOutputQuarantined": local_quarantined,
            "anySensitiveExtractionInProgress": any_locked,
            "anyBrowserOutputQuarantined": any_quarantined,
            "profiles": profiles,
        })
    }

    fn get_all_targets(&self) -> Vec<TargetRef> {
        let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
        let local_id = mesh.identity.profile_id.clone();
        let mut targets = Vec::with_capacity(1 + mesh.peers.len());
        targets.push(TargetRef::Local {
            profile_id: local_id,
        });
        for peer in mesh.peers.values() {
            targets.push(TargetRef::Peer {
                conn_id: peer.conn_id,
                profile_id: peer.profile_id.clone(),
                writer: peer.writer.clone(),
            });
        }
        targets
    }

    fn resolve_explicit_target(&self, profile_id_val: Option<&Value>) -> Result<TargetRef, String> {
        let Some(pid) = profile_id_val
            .and_then(Value::as_str)
            .filter(|s| is_valid_profile_id(s))
        else {
            return Err("Invalid profileId".to_string());
        };
        self.get_all_targets()
            .into_iter()
            .find(|t| t.profile_id() == pid)
            .ok_or_else(|| format!("Unknown Chrome profileId: {pid}"))
    }

    async fn handle_local_ipc_action(
        self: &Arc<Self>,
        action: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, String> {
        if action == "hostPing" {
            return Ok(self.liveness_snapshot());
        }
        if action == "hostStatus" {
            return Ok(self.sanitize_sensitive_output(self.host_topology_snapshot()));
        }
        if action == "extractSecretGuarded" {
            return self.extract_secret_guarded(params).await;
        }
        if action == "injectSecretGuarded" {
            return self.inject_secret_guarded(params).await;
        }
        if action == "sendCommand" {
            if let Some(method) = params.get("method").and_then(Value::as_str).map(str::trim) {
                if is_disallowed_top_level_cdp_method(method) {
                    return Err(format!(
                        "CDP method \"{method}\" is disallowed on top-level sendCommand"
                    ));
                }
            }
        }
        let track_page_op = !is_metadata_only_action(action);
        let (entry_epoch, mut ordinary_guard) = {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            if g.browser_output_quarantined {
                return Err("Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host".to_string());
            }
            if g.sensitive_extraction_in_progress {
                return Err("Browser output is locked during guarded extraction".to_string());
            }
            if track_page_op {
                g.in_flight_ordinary_ops += 1;
            }
            (
                g.output_lock_epoch,
                OrdinaryOpGuard {
                    inner: Arc::clone(self),
                    armed: track_page_op,
                },
            )
        };
        let cleaned = strip_internal_sensitive_params(params);
        let chrome_res = self.request_from_chrome(action, &cleaned, false).await;
        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
        ordinary_guard.finish(&mut g);
        if g.browser_output_quarantined {
            return Err("Browser output is quarantined after an indeterminate guarded extraction; close the source tab manually before restarting the native host".to_string());
        }
        if g.sensitive_extraction_in_progress {
            return Err("Browser output is locked during guarded extraction".to_string());
        }
        if g.output_lock_epoch != entry_epoch {
            return Err(
                "Browser output is locked because a guarded action ran during this request"
                    .to_string(),
            );
        }
        match chrome_res {
            Ok(result) => Ok(g.guards.sanitize_value(result)),
            Err(err) => Err(g.guards.sanitize_str(&err)),
        }
    }

    async fn forward_to_peer(
        &self,
        conn_id: u64,
        profile_id: &str,
        writer: &ConnectionWriter,
        action: &str,
        params: &Map<String, Value>,
        timeout_override_ms: Option<u64>,
    ) -> Result<Value, String> {
        struct PeerPendingGuard<'a> {
            mesh: &'a Mutex<MeshState>,
            conn_id: u64,
            request_id: u64,
            armed: bool,
        }
        impl Drop for PeerPendingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut m = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(peer) = m.peers.get_mut(&self.conn_id) {
                        peer.pending.remove(&self.request_id);
                    }
                }
            }
        }

        let base_timeout = peer_forward_timeout_ms(action, params);
        let timeout_ms = timeout_override_ms
            .map(|ov| ov.min(base_timeout).max(1))
            .unwrap_or(base_timeout);
        let request_id = self.peer_request_id_counter.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let Some(peer) = mesh.peers.get_mut(&conn_id) else {
                return Err(format!("Peer profile {profile_id} is not connected"));
            };
            peer.pending.insert(request_id, tx);
        }
        let mut peer_guard = PeerPendingGuard {
            mesh: &self.mesh,
            conn_id,
            request_id,
            armed: true,
        };

        if !writer.send(json!({
            "type": "peerRequest",
            "requestId": request_id,
            "action": action,
            "params": Value::Object(params.clone()),
        })) {
            return Err(format!(
                "Peer profile {profile_id} is not connected or its output queue is full"
            ));
        }

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(res)) => {
                peer_guard.armed = false;
                res
            }
            Ok(Err(_)) => {
                peer_guard.armed = false;
                Err(format!("Peer profile {profile_id} disconnected"))
            }
            Err(_) => Err(format!(
                "Peer profile {profile_id} timed out after {timeout_ms}ms"
            )),
        }
    }

    async fn invoke_on_target(
        self: &Arc<Self>,
        target: &TargetRef,
        action: &str,
        params: &Map<String, Value>,
        timeout_override_ms: Option<u64>,
    ) -> Result<Value, String> {
        let clean = strip_profile_routing_param(params);
        match target {
            TargetRef::Local { .. } => self.handle_local_ipc_action(action, &clean).await,
            TargetRef::Peer {
                conn_id,
                profile_id,
                writer,
            } => {
                let _guard_slot = match action {
                    "extractSecretGuarded" => {
                        let _ = validate_guard_ttl(clean.get("ttlSeconds"))?;
                        let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                        if g.guards.active_count() + g.reserved_guard_slots >= MAX_SENSITIVE_GUARDS
                        {
                            return Err("Sensitive output guard capacity reached".to_string());
                        }
                        g.reserved_guard_slots += 1;
                        Some(ReservedGuardSlot {
                            inner: Arc::clone(self),
                        })
                    }
                    "injectSecretGuarded" => {
                        if let Some(val) = clean
                            .get("value")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty() && s.len() <= MAX_SENSITIVE_VALUE_BYTES)
                        {
                            let _ = validate_guard_ttl(clean.get("ttlSeconds"))?;
                            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                            let active = g.guards.active_count();
                            if !g.guards.contains_value(val) {
                                if active + g.reserved_guard_slots >= MAX_SENSITIVE_GUARDS {
                                    return Err(
                                        "Sensitive output guard capacity reached".to_string()
                                    );
                                }
                                g.reserved_guard_slots += 1;
                                Some(ReservedGuardSlot {
                                    inner: Arc::clone(self),
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let res = self
                    .forward_to_peer(
                        *conn_id,
                        profile_id,
                        writer,
                        action,
                        &clean,
                        timeout_override_ms,
                    )
                    .await?;
                if action == "extractSecretGuarded" {
                    if let Some(val) = res
                        .get("value")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let reg_res = {
                            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                            g.guards.register(val, clean.get("ttlSeconds"))
                        };
                        if let Err(err) = reg_res {
                            {
                                let mut g =
                                    self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                                g.browser_output_quarantined = true;
                                g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
                            }
                            if let Some(tab_id) = extract_positive_int(clean.get("tabId")) {
                                let mut rm = Map::new();
                                rm.insert("tabId".to_string(), Value::from(tab_id));
                                rm.insert(
                                    "reason".to_string(),
                                    Value::String("leaderGuardCapacityFailure".to_string()),
                                );
                                let _ = self
                                    .forward_to_peer(
                                        *conn_id,
                                        profile_id,
                                        writer,
                                        RECOVERY_REMOVE_TAB,
                                        &rm,
                                        None,
                                    )
                                    .await;
                            }
                            return Err(format!(
                                "Leader guard registry failed after peer extraction; output quarantined: {err}"
                            ));
                        }
                    }
                } else if action == "injectSecretGuarded" {
                    if let Some(val) = clean
                        .get("value")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && s.len() <= MAX_SENSITIVE_VALUE_BYTES)
                    {
                        let reg_res = {
                            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                            g.guards.register(val, clean.get("ttlSeconds"))
                        };
                        if let Err(err) = reg_res {
                            {
                                let mut g =
                                    self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                                g.browser_output_quarantined = true;
                                g.output_lock_epoch = g.output_lock_epoch.wrapping_add(1);
                            }
                            if let Some(tab_id) = extract_positive_int(clean.get("tabId")) {
                                let mut rm = Map::new();
                                rm.insert("tabId".to_string(), Value::from(tab_id));
                                rm.insert(
                                    "reason".to_string(),
                                    Value::String("leaderGuardCapacityFailure".to_string()),
                                );
                                let _ = self
                                    .forward_to_peer(
                                        *conn_id,
                                        profile_id,
                                        writer,
                                        RECOVERY_REMOVE_TAB,
                                        &rm,
                                        None,
                                    )
                                    .await;
                            }
                            return Err(format!(
                                "Leader guard registry failed after peer injection; output quarantined: {err}"
                            ));
                        }
                    }
                }
                Ok(res)
            }
        }
    }

    /// A routing probe's two clocks: what the profile's host waits for Chrome, and
    /// what the leader waits for the answer. A peer starts its clock only once the
    /// request arrives, so it gets less, and its definitive answer still lands in time.
    fn probe_waits(&self, target: &TargetRef, budget_ms: u64) -> (u64, u64) {
        let answer_ms = budget_ms.max(50);
        let chrome_ms = match target {
            TargetRef::Peer { .. } => answer_ms.saturating_sub(PEER_FORWARD_MARGIN_MS).max(50),
            TargetRef::Local { .. } => answer_ms,
        };
        (chrome_ms, answer_ms)
    }

    async fn probe_profile_summary(
        self: &Arc<Self>,
        target: &TargetRef,
        probe_timeout_ms: u64,
    ) -> Map<String, Value> {
        let mut fallback = match target {
            TargetRef::Local { profile_id } => {
                let (extension_id, role) = {
                    let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                    let role = if mesh.role == HostRole::Peer {
                        "peer"
                    } else {
                        "leader"
                    };
                    (mesh.identity.extension_id.clone(), role)
                };
                json!({
                    "profileId": profile_id,
                    "role": role,
                    "pid": std::process::id(),
                    "extensionId": extension_id,
                })
            }
            TargetRef::Peer { profile_id, .. } => {
                let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                let peer_info = mesh.peers.values().find(|p| p.profile_id == *profile_id);
                json!({
                    "profileId": profile_id,
                    "role": "peer",
                    "pid": peer_info.map_or(0, |p| p.pid),
                    "extensionId": peer_info.and_then(|p| p.extension_id.clone()),
                })
            }
        };
        let fallback_map = fallback.as_object_mut().expect("fallback must be object");

        let started = std::time::Instant::now();
        let (first_chrome_ms, first_answer_ms) = self.probe_waits(target, probe_timeout_ms);
        let mut probe_params = Map::new();
        probe_params.insert("timeoutMs".to_string(), Value::from(first_chrome_ms));

        match self
            .invoke_on_target(
                target,
                "getProfileSummary",
                &probe_params,
                Some(first_answer_ms),
            )
            .await
        {
            Ok(Value::Object(summary)) => {
                let mut merged = fallback_map.clone();
                for (k, v) in summary {
                    merged.insert(k, v);
                }
                merged.insert(
                    "profileId".to_string(),
                    Value::String(target.profile_id().to_string()),
                );
                merged.insert("responsive".to_string(), Value::Bool(true));
                return merged;
            }
            Ok(_) => {}
            Err(msg) if !is_unknown_action_error(&msg) => {
                fallback_map.insert("responsive".to_string(), Value::Bool(false));
                fallback_map.insert("error".to_string(), Value::String(msg));
                return fallback_map.clone();
            }
            Err(_) => {}
        }

        let elapsed = started.elapsed().as_millis() as u64;
        let (rest_chrome_ms, rest_answer_ms) =
            self.probe_waits(target, probe_timeout_ms.saturating_sub(elapsed));
        let mut qt_params = Map::new();
        qt_params.insert("timeoutMs".to_string(), Value::from(rest_chrome_ms));
        match self
            .invoke_on_target(target, "queryTabs", &qt_params, Some(rest_answer_ms))
            .await
        {
            Ok(tabs_val) => {
                let list = tabs_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
                let mut window_ids = HashSet::new();
                let mut has_focused = false;
                for tab in list {
                    if let Some(obj) = tab.as_object() {
                        if let Some(wid) = obj.get("windowId").and_then(Value::as_i64) {
                            window_ids.insert(wid);
                        }
                        if obj.get("active").and_then(Value::as_bool) == Some(true) {
                            has_focused = true;
                        }
                    }
                }
                fallback_map.insert("windowCount".to_string(), Value::from(window_ids.len()));
                fallback_map.insert("hasFocusedWindow".to_string(), Value::Bool(has_focused));
                fallback_map.insert("tabCount".to_string(), Value::from(list.len()));
                fallback_map.insert("responsive".to_string(), Value::Bool(true));
                fallback_map.clone()
            }
            Err(msg) => {
                fallback_map.insert("responsive".to_string(), Value::Bool(false));
                fallback_map.insert("error".to_string(), Value::String(msg));
                fallback_map.clone()
            }
        }
    }

    async fn probe_has_tab_plain(
        self: &Arc<Self>,
        target: &TargetRef,
        tab_id: u64,
        probe_timeout_ms: u64,
    ) -> TabProbeOutcome {
        let started = std::time::Instant::now();
        let (first_chrome_ms, first_answer_ms) = self.probe_waits(target, probe_timeout_ms);
        let mut p = Map::new();
        p.insert("tabId".to_string(), Value::from(tab_id));
        p.insert("timeoutMs".to_string(), Value::from(first_chrome_ms));

        match self
            .invoke_on_target(target, "hasTab", &p, Some(first_answer_ms))
            .await
        {
            Ok(Value::Object(obj)) => {
                if let Some(exists) = obj.get("exists").and_then(Value::as_bool) {
                    return TabProbeOutcome {
                        exists,
                        indeterminate: false,
                        reason: None,
                    };
                }
            }
            Ok(_) => {}
            Err(msg) if !is_unknown_action_error(&msg) => {
                return TabProbeOutcome {
                    exists: false,
                    indeterminate: true,
                    reason: Some(msg),
                };
            }
            Err(_) => {}
        }

        let (rest_chrome_ms, rest_answer_ms) = self.probe_waits(
            target,
            probe_timeout_ms.saturating_sub(started.elapsed().as_millis() as u64),
        );
        let mut qt = Map::new();
        qt.insert("timeoutMs".to_string(), Value::from(rest_chrome_ms));
        match self
            .invoke_on_target(target, "queryTabs", &qt, Some(rest_answer_ms))
            .await
        {
            Ok(Value::Array(tabs)) => {
                let exists = tabs.iter().any(|tab| {
                    tab.as_object().is_some_and(|o| {
                        extract_positive_int(o.get("id")) == Some(tab_id)
                            || extract_positive_int(o.get("tabId")) == Some(tab_id)
                    })
                });
                TabProbeOutcome {
                    exists,
                    indeterminate: false,
                    reason: None,
                }
            }
            Ok(_) => TabProbeOutcome {
                exists: false,
                indeterminate: false,
                reason: None,
            },
            Err(msg) => TabProbeOutcome {
                exists: false,
                indeterminate: true,
                reason: Some(msg),
            },
        }
    }

    /// This host's own answer to "is this tab yours?" for a guarded action. A
    /// protected tab anywhere in the profile makes the extension refuse `hasTab`,
    /// so a refusal by the output lock is followed by metadata-only target
    /// admission, which answers while other protected tabs coexist and refuses
    /// while a guarded action runs. Admission reserves nothing and reads no page data.
    async fn probe_guarded_tab_local(
        self: &Arc<Self>,
        tab_id: u64,
        timeout_ms: u64,
    ) -> TabProbeOutcome {
        {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            if g.browser_output_quarantined {
                return TabProbeOutcome {
                    exists: false,
                    indeterminate: true,
                    reason: Some("browser output is quarantined".to_string()),
                };
            }
            if g.sensitive_extraction_in_progress {
                return TabProbeOutcome {
                    exists: false,
                    indeterminate: true,
                    reason: Some("a guarded action is in progress".to_string()),
                };
            }
        }
        let local_pid = {
            let mesh_guard = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let id = &mesh_guard.identity;
            id.profile_id.clone()
        };
        let started = std::time::Instant::now();
        let plain = self
            .probe_has_tab_plain(
                &TargetRef::Local {
                    profile_id: local_pid,
                },
                tab_id,
                timeout_ms,
            )
            .await;
        if !plain.indeterminate
            || !plain
                .reason
                .as_deref()
                .is_some_and(|r| r.starts_with(OUTPUT_LOCK_PREFIX))
        {
            return plain;
        }
        let remaining_ms = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let still_clear = {
            let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            !g.sensitive_extraction_in_progress && !g.browser_output_quarantined
        };
        if remaining_ms >= 1 && still_clear {
            let mut pf = Map::new();
            pf.insert("targetTabId".to_string(), Value::from(tab_id));
            pf.insert("sensitive".to_string(), Value::Bool(true));
            pf.insert(
                "timeoutMs".to_string(),
                Value::from(remaining_ms.min(crate::chrome_wait::MAX_CHROME_WAIT_MS)),
            );
            if let Ok(Value::Object(obj)) = self
                .request_from_chrome("preflightSecretTarget", &pf, true)
                .await
            {
                if obj.get("tabId").and_then(crate::chrome_wait::json_safe_u64) == Some(tab_id) {
                    return TabProbeOutcome {
                        exists: true,
                        indeterminate: false,
                        reason: None,
                    };
                }
            }
        }
        TabProbeOutcome {
            exists: false,
            indeterminate: true,
            reason: Some("locked by a protected tab; ownership unverified".to_string()),
        }
    }

    async fn probe_has_tab(
        self: &Arc<Self>,
        target: &TargetRef,
        tab_id: u64,
        probe_timeout_ms: u64,
        guarded: bool,
    ) -> TabProbeOutcome {
        if !guarded {
            return self
                .probe_has_tab_plain(target, tab_id, probe_timeout_ms)
                .await;
        }
        let started = std::time::Instant::now();
        let (chrome_ms, answer_ms) = self.probe_waits(target, probe_timeout_ms);
        match target {
            TargetRef::Local { .. } => self.probe_guarded_tab_local(tab_id, chrome_ms).await,
            TargetRef::Peer {
                conn_id,
                profile_id,
                writer,
            } => {
                let mut params = Map::new();
                params.insert("tabId".to_string(), Value::from(tab_id));
                params.insert("timeoutMs".to_string(), Value::from(chrome_ms));
                match self
                    .forward_to_peer(
                        *conn_id,
                        profile_id,
                        writer,
                        GUARDED_OWNERSHIP_PROBE,
                        &params,
                        Some(answer_ms),
                    )
                    .await
                {
                    Ok(val) => parse_tab_probe(&val).unwrap_or_else(|| TabProbeOutcome {
                        exists: false,
                        indeterminate: true,
                        reason: Some("invalid ownership answer".to_string()),
                    }),
                    Err(msg) if !is_unknown_action_error(&msg) => TabProbeOutcome {
                        exists: false,
                        indeterminate: true,
                        reason: Some(msg),
                    },
                    Err(_) => {
                        // A peer host from before this probe existed: ask it the plain question.
                        let rem = answer_ms.saturating_sub(started.elapsed().as_millis() as u64);
                        self.probe_has_tab_plain(target, tab_id, rem).await
                    }
                }
            }
        }
    }

    async fn resolve_unique_tab_target(
        self: &Arc<Self>,
        targets: Vec<TargetRef>,
        tab_id: u64,
        probe_timeout_ms: u64,
        is_guarded: bool,
    ) -> Result<TargetRef, String> {
        // An ordinary action needs one owner and only a short chance for a collision
        // to show; a guarded action waits for every profile to answer.
        let futures: Vec<_> = targets
            .iter()
            .cloned()
            .map(|t| {
                let this = Arc::clone(self);
                async move {
                    this.probe_has_tab(&t, tab_id, probe_timeout_ms, is_guarded)
                        .await
                }
            })
            .collect();
        let answers = settle_routing_probes(
            futures,
            if is_guarded {
                None::<fn(&TabProbeOutcome) -> bool>
            } else {
                Some(|p: &TabProbeOutcome| p.exists)
            },
            ROUTING_COLLISION_GRACE_MS,
        )
        .await;

        let mut matches = Vec::new();
        let mut indeterminate = Vec::new();
        for (target, maybe_probe) in targets.into_iter().zip(answers) {
            let probe = maybe_probe.unwrap_or_else(|| TabProbeOutcome {
                exists: false,
                indeterminate: true,
                reason: Some(format!(
                    "no answer within {ROUTING_COLLISION_GRACE_MS}ms after another profile claimed the tab"
                )),
            });
            if probe.exists {
                matches.push(target);
            } else if probe.indeterminate {
                indeterminate.push((target, probe.reason));
            }
        }

        if matches.len() > 1 {
            let ids: Vec<&str> = matches.iter().map(|t| t.profile_id()).collect();
            return Err(format!(
                "Tab {tab_id} exists in multiple Chrome profiles ({}); pass profileId explicitly",
                ids.join(", ")
            ));
        }
        if matches.len() == 1 {
            if is_guarded && !indeterminate.is_empty() {
                let desc: Vec<String> = indeterminate
                    .iter()
                    .map(|(t, r)| {
                        format!(
                            "{} ({})",
                            t.profile_id(),
                            r.as_deref().unwrap_or("unavailable")
                        )
                    })
                    .collect();
                return Err(format!(
                    "Cannot verify unique tabId {tab_id} while profile(s) {} are locked, quarantined, or unresponsive; pass profileId explicitly",
                    desc.join(", ")
                ));
            }
            return Ok(matches.into_iter().next().unwrap());
        }
        if is_guarded {
            let unanswered = if indeterminate.is_empty() {
                String::new()
            } else {
                let desc: Vec<String> = indeterminate
                    .iter()
                    .map(|(t, r)| {
                        format!(
                            "{} ({})",
                            t.profile_id(),
                            r.as_deref().unwrap_or("unavailable")
                        )
                    })
                    .collect();
                format!(" (unverified: {})", desc.join(", "))
            };
            return Err(format!(
                "Guarded target routing failed: tab {tab_id} was not found in any connected Chrome profile that answered{unanswered}; pass profileId explicitly; no secret operation started"
            ));
        }
        if !indeterminate.is_empty() {
            let desc: Vec<String> = indeterminate
                .iter()
                .map(|(t, r)| {
                    format!(
                        "{} ({})",
                        t.profile_id(),
                        r.as_deref().unwrap_or("unavailable")
                    )
                })
                .collect();
            return Err(format!(
                "Tab {tab_id} was not found and could not be checked on {}",
                desc.join(", ")
            ));
        }
        Err(format!("No tab with id: {tab_id}"))
    }

    async fn route_tab_action(
        self: &Arc<Self>,
        action: &str,
        params: &Map<String, Value>,
        tab_id: i64,
    ) -> Result<Value, String> {
        if tab_id <= 0 {
            return self
                .handle_local_ipc_action(action, &strip_profile_routing_param(params))
                .await;
        }
        let is_guarded = action == "extractSecretGuarded" || action == "injectSecretGuarded";
        let target = self
            .resolve_unique_tab_target(
                self.get_all_targets(),
                tab_id as u64,
                ROUTING_PROBE_WAIT_MS,
                is_guarded,
            )
            .await?;
        // Do not shorten forward_to_peer below peer_forward_timeout_ms due to routing timer jitter.
        self.invoke_on_target(&target, action, params, None).await
    }

    /// Which profile should open a new tab or window. The profile that has the
    /// requested window wins; otherwise the best-placed responsive profile (focused
    /// window, then any window, then any tab). Stops early only on a focused
    /// profile, so a fast but windowless profile never beats a slow focused one.
    /// Window and summary probes run together inside one routing deadline.
    async fn choose_create_target(
        self: &Arc<Self>,
        targets: Vec<TargetRef>,
        action: &str,
        params: &Map<String, Value>,
        routing_deadline: std::time::Instant,
    ) -> Result<TargetRef, String> {
        let budget_ms = || -> u64 {
            routing_deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .max(50) as u64
        };
        let summary_budget_ms = budget_ms();
        let summary_futs: Vec<_> = targets
            .iter()
            .cloned()
            .map(|t| {
                let this = Arc::clone(self);
                async move { this.probe_profile_summary(&t, summary_budget_ms).await }
            })
            .collect();
        let summaries_handle = tokio::spawn(settle_routing_probes(
            summary_futs,
            Some(|summary: &Map<String, Value>| {
                summary.get("responsive").and_then(Value::as_bool) == Some(true)
                    && create_target_score(summary) == 3
            }),
            ROUTING_COLLISION_GRACE_MS,
        ));

        if action == "createTab" {
            if let Some(wid) = params
                .get("windowId")
                .and_then(crate::chrome_wait::json_safe_u64)
            {
                let window_budget_ms = budget_ms();
                let wid_futs: Vec<_> = targets
                    .iter()
                    .cloned()
                    .map(|t| {
                        let this = Arc::clone(self);
                        async move {
                            let started = std::time::Instant::now();
                            let (first_chrome_ms, first_answer_ms) =
                                this.probe_waits(&t, window_budget_ms);
                            let mut wp = Map::new();
                            wp.insert("windowId".to_string(), Value::from(wid));
                            wp.insert("timeoutMs".to_string(), Value::from(first_chrome_ms));
                            match this
                                .invoke_on_target(&t, "hasWindow", &wp, Some(first_answer_ms))
                                .await
                            {
                                Ok(Value::Object(obj)) => {
                                    if let Some(exists) = obj.get("exists").and_then(Value::as_bool)
                                    {
                                        return TabProbeOutcome {
                                            exists,
                                            indeterminate: false,
                                            reason: None,
                                        };
                                    }
                                }
                                Ok(_) => {}
                                Err(msg) if !is_unknown_action_error(&msg) => {
                                    return TabProbeOutcome {
                                        exists: false,
                                        indeterminate: true,
                                        reason: Some(msg),
                                    };
                                }
                                Err(_) => {}
                            }
                            let (rest_chrome_ms, rest_answer_ms) = this.probe_waits(
                                &t,
                                window_budget_ms
                                    .saturating_sub(started.elapsed().as_millis() as u64),
                            );
                            let mut qp = Map::new();
                            qp.insert("queryInfo".to_string(), json!({ "windowId": wid }));
                            qp.insert("timeoutMs".to_string(), Value::from(rest_chrome_ms));
                            match this
                                .invoke_on_target(&t, "queryTabs", &qp, Some(rest_answer_ms))
                                .await
                            {
                                Ok(Value::Array(arr)) => TabProbeOutcome {
                                    exists: !arr.is_empty(),
                                    indeterminate: false,
                                    reason: None,
                                },
                                Ok(_) => TabProbeOutcome {
                                    exists: false,
                                    indeterminate: true,
                                    reason: Some("invalid queryTabs response".to_string()),
                                },
                                Err(msg) => TabProbeOutcome {
                                    exists: false,
                                    indeterminate: true,
                                    reason: Some(msg),
                                },
                            }
                        }
                    })
                    .collect();
                let outcomes = settle_routing_probes(
                    wid_futs,
                    Some(|o: &TabProbeOutcome| o.exists),
                    ROUTING_COLLISION_GRACE_MS,
                )
                .await;
                let mut window_matches: Vec<&TargetRef> = Vec::new();
                let mut indeterminate: Vec<(&TargetRef, String)> = Vec::new();
                for (t, maybe_outcome) in targets.iter().zip(outcomes) {
                    match maybe_outcome {
                        Some(o) if o.exists => window_matches.push(t),
                        Some(o) if o.indeterminate => indeterminate
                            .push((t, o.reason.unwrap_or_else(|| "unavailable".to_string()))),
                        _ => {}
                    }
                }
                if window_matches.len() == 1 {
                    summaries_handle.abort();
                    return Ok(window_matches[0].clone());
                }
                if window_matches.len() > 1 {
                    summaries_handle.abort();
                    let ids: Vec<&str> = window_matches.iter().map(|t| t.profile_id()).collect();
                    return Err(format!(
                        "Window {wid} exists in multiple Chrome profiles ({}); pass profileId explicitly",
                        ids.join(", ")
                    ));
                }
                if !indeterminate.is_empty() {
                    summaries_handle.abort();
                    let desc: Vec<String> = indeterminate
                        .iter()
                        .map(|(t, r)| format!("{} ({r})", t.profile_id()))
                        .collect();
                    return Err(format!(
                        "Cannot verify windowId {wid} while profile(s) {} are unavailable, locked, or quarantined; pass profileId explicitly",
                        desc.join(", ")
                    ));
                }
            }
        }

        let answers = summaries_handle
            .await
            .map_err(|e| format!("Profile summary routing failed: {e}"))?;
        let mut responsive: Vec<(usize, TargetRef, u8)> = targets
            .into_iter()
            .zip(answers)
            .enumerate()
            .filter_map(|(idx, (t, maybe_summary))| {
                let s = maybe_summary?;
                (s.get("responsive").and_then(Value::as_bool) == Some(true))
                    .then(|| (idx, t, create_target_score(&s)))
            })
            .collect();

        if responsive.is_empty() {
            return Err("No responsive Chrome profile is available".to_string());
        }
        responsive.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        Ok(responsive.into_iter().next().unwrap().1)
    }

    async fn route_create_action(
        self: &Arc<Self>,
        action: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let routing_deadline = started + Duration::from_millis(ROUTING_PROBE_WAIT_MS);
        let chosen = self
            .choose_create_target(self.get_all_targets(), action, params, routing_deadline)
            .await?;
        let res = self.invoke_on_target(&chosen, action, params, None).await?;
        Ok(annotate_tab_result(action, res, chosen.profile_id()))
    }

    async fn route_batch_action(
        self: &Arc<Self>,
        params: &Map<String, Value>,
    ) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let items = batch_items_of("batch", params)?;
        if items.is_empty() {
            return Err("Batch actions array must not be empty".to_string());
        }
        if items.len() > MAX_BATCH_ACTIONS {
            return Err(format!(
                "Batch exceeds maximum of {MAX_BATCH_ACTIONS} actions"
            ));
        }
        chrome_wait_ms("batch", params)?;
        let overall = routed_request_budget_ms("batch", params);
        let mode = if params.get("mode").and_then(Value::as_str) == Some("sequential") {
            "sequential"
        } else {
            "parallel"
        };
        let stop_on_error = params.get("stopOnError").and_then(Value::as_bool) != Some(false);
        let default_target = if params.contains_key("profileId") {
            Some(self.resolve_explicit_target(params.get("profileId"))?)
        } else {
            None
        };

        struct NormalizedItem {
            action: String,
            params: Map<String, Value>,
        }

        let mut normalized = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                return Err(format!("Batch item {idx} is missing action"));
            };
            let Some(item_action) = obj.get("action").and_then(Value::as_str) else {
                return Err(format!("Batch item {idx} is missing action"));
            };
            if item_action == "batch" {
                return Err(format!("Batch item {idx} cannot be a nested batch"));
            }
            if obj.contains_key("actions") || obj.contains_key("commands") {
                return Err("Only a batch can carry actions or commands".to_string());
            }
            if !is_allowed_batch_action(item_action) {
                return Err(format!(
                    "Batch item {idx} specifies disallowed action \"{item_action}\""
                ));
            }
            if item_action == "sendCommand" {
                let method_ok = obj
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(is_allowed_batch_cdp_method);
                if !method_ok {
                    let m = obj
                        .get("method")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("<{}>", json_typeof(obj.get("method"))));
                    return Err(format!(
                        "Batch item {idx} sends CDP method \"{m}\", which batches do not allow"
                    ));
                }
            }
            let mut item_params = obj.clone();
            item_params.remove("action");
            if item_params.contains_key("profileId") {
                let item_target = self.resolve_explicit_target(item_params.get("profileId"))?;
                if let Some(def) = default_target.as_ref() {
                    if item_target.profile_id() != def.profile_id() {
                        return Err(format!(
                            "Batch item {idx} targets profile {}, conflicting with top-level profileId {}",
                            item_target.profile_id(),
                            def.profile_id()
                        ));
                    }
                }
            }
            normalized.push(NormalizedItem {
                action: item_action.to_string(),
                params: item_params,
            });
        }

        let build_clean_batch = |list: &[NormalizedItem]| -> Map<String, Value> {
            let clean_items: Vec<Value> = list
                .iter()
                .map(|it| {
                    let mut m =
                        strip_internal_sensitive_params(&strip_profile_routing_param(&it.params));
                    m.insert("action".to_string(), Value::String(it.action.clone()));
                    Value::Object(m)
                })
                .collect();
            let mut clean_batch =
                strip_internal_sensitive_params(&strip_profile_routing_param(params));
            clean_batch.insert("actions".to_string(), Value::Array(clean_items));
            clean_batch.remove("commands");
            clean_batch
        };

        if let Some(def) = default_target.as_ref() {
            let clean_batch = build_clean_batch(&normalized);
            let res = self
                .invoke_on_target(def, "batch", &clean_batch, None)
                .await?;
            return Ok(annotate_batch_result(res, def.profile_id()));
        }

        let (peer_count, local_profile_id) = {
            let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            (mesh.peers.len(), mesh.identity.profile_id.clone())
        };
        if peer_count == 0 {
            let clean_batch = build_clean_batch(&normalized);
            let res = self.handle_local_ipc_action("batch", &clean_batch).await?;
            return Ok(annotate_batch_result(res, &local_profile_id));
        }

        let targets = self.get_all_targets();
        let mut unique_tabs = HashSet::new();
        for item in &normalized {
            if item.params.contains_key("profileId") || is_broadcast_action(&item.action) {
                continue;
            }
            if let Some(tid) = extract_tab_id(&item.params) {
                if tid > 0 {
                    unique_tabs.insert(tid as u64);
                }
            }
        }

        // Every item that needs routing is routed here, in one phase with one
        // deadline, so the batch never starts a second routing phase the client's
        // wait does not cover.
        let routing_deadline = started + Duration::from_millis(ROUTING_PROBE_WAIT_MS);
        let tab_futs = futures_util::future::join_all(unique_tabs.into_iter().map(|tid| {
            let this = Arc::clone(self);
            let targets_clone = targets.clone();
            async move {
                let res = this
                    .resolve_unique_tab_target(targets_clone, tid, ROUTING_PROBE_WAIT_MS, false)
                    .await;
                (tid, res)
            }
        }));
        let create_futs = futures_util::future::join_all(normalized.iter().enumerate().filter_map(
            |(idx, item)| {
                if item.params.contains_key("profileId")
                    || (item.action != "createTab" && item.action != "createWindow")
                {
                    return None;
                }
                let this = Arc::clone(self);
                let targets_clone = targets.clone();
                let act = item.action.clone();
                let iparams = item.params.clone();
                Some(async move {
                    let res = this
                        .choose_create_target(targets_clone, &act, &iparams, routing_deadline)
                        .await;
                    (idx, res)
                })
            },
        ));
        let (resolved_list, resolved_creates) =
            futures_util::future::join(tab_futs, create_futs).await;
        let tab_cache: HashMap<u64, Result<TargetRef, String>> =
            resolved_list.into_iter().collect();
        let create_cache: HashMap<usize, Result<TargetRef, String>> =
            resolved_creates.into_iter().collect();

        let mut resolved_profiles = HashSet::new();
        let mut has_cross_or_broadcast = false;
        let mut item_targets: Vec<Option<TargetRef>> = Vec::with_capacity(normalized.len());
        let mut first_target_sample: Option<TargetRef> = None;

        for (idx, item) in normalized.iter().enumerate() {
            if item.params.contains_key("profileId") {
                let t = self.resolve_explicit_target(item.params.get("profileId"))?;
                resolved_profiles.insert(t.profile_id().to_string());
                if first_target_sample.is_none() {
                    first_target_sample = Some(t.clone());
                }
                item_targets.push(Some(t));
                continue;
            }
            if let Some(created) = create_cache.get(&idx) {
                if let Ok(t) = created {
                    resolved_profiles.insert(t.profile_id().to_string());
                    if first_target_sample.is_none() {
                        first_target_sample = Some(t.clone());
                    }
                    item_targets.push(Some(t.clone()));
                } else {
                    has_cross_or_broadcast = true;
                    item_targets.push(None);
                }
                continue;
            }
            if !is_broadcast_action(&item.action) {
                if let Some(tid) = extract_tab_id(&item.params).filter(|&id| id > 0) {
                    if let Some(Ok(t)) = tab_cache.get(&(tid as u64)) {
                        resolved_profiles.insert(t.profile_id().to_string());
                        if first_target_sample.is_none() {
                            first_target_sample = Some(t.clone());
                        }
                        item_targets.push(Some(t.clone()));
                        continue;
                    }
                }
            }
            has_cross_or_broadcast = true;
            item_targets.push(None);
        }

        if !has_cross_or_broadcast && resolved_profiles.len() == 1 {
            if let Some(single) = first_target_sample {
                let clean_batch = build_clean_batch(&normalized);
                let res = self
                    .invoke_on_target(&single, "batch", &clean_batch, None)
                    .await?;
                return Ok(annotate_batch_result(res, single.profile_id()));
            }
        }

        if mode == "sequential" {
            let mut results = Vec::new();
            let mut all_ok = true;
            for (idx, item) in normalized.iter().enumerate() {
                let rem = overall.saturating_sub(started.elapsed().as_millis() as u64);
                let admit =
                    |forwarded: bool| admit_batch_item(&item.action, &item.params, rem, forwarded);
                let outcome = match &item_targets[idx] {
                    Some(pre) => match admit(matches!(pre, TargetRef::Peer { .. })) {
                        Err(not_started) => Err(not_started),
                        Ok(()) => self
                            .invoke_on_target(pre, &item.action, &item.params, Some(rem.max(1)))
                            .await
                            .map(|r| annotate_tab_result(&item.action, r, pre.profile_id())),
                    },
                    None => {
                        let cached_err = create_cache
                            .get(&idx)
                            .and_then(|res| res.as_ref().err())
                            .or_else(|| {
                                (!is_broadcast_action(&item.action))
                                    .then(|| extract_tab_id(&item.params))
                                    .flatten()
                                    .filter(|&id| id > 0)
                                    .and_then(|tid| tab_cache.get(&(tid as u64)))
                                    .and_then(|res| res.as_ref().err())
                            });
                        if let Some(msg) = cached_err {
                            Err(msg.clone())
                        } else {
                            match admit(true) {
                                Ok(()) => self.route_ipc_action(&item.action, &item.params).await,
                                Err(not_started) => Err(not_started),
                            }
                        }
                    }
                };
                match outcome {
                    Ok(res) => results.push(json!({
                        "index": idx,
                        "action": item.action,
                        "success": true,
                        "result": res,
                    })),
                    Err(err) => {
                        all_ok = false;
                        results.push(json!({
                            "index": idx,
                            "action": item.action,
                            "success": false,
                            "error": err,
                        }));
                        if stop_on_error {
                            break;
                        }
                    }
                }
            }
            return Ok(json!({ "mode": mode, "results": results, "success": all_ok }));
        }

        let item_futs =
            normalized
                .into_iter()
                .zip(item_targets)
                .enumerate()
                .map(|(idx, (item, pre))| {
                    let this = Arc::clone(self);
                    let create_err = create_cache
                        .get(&idx)
                        .and_then(|res| res.as_ref().err())
                        .cloned();
                    let tab_err = (!is_broadcast_action(&item.action))
                        .then(|| extract_tab_id(&item.params))
                        .flatten()
                        .filter(|&id| id > 0)
                        .and_then(|tid| tab_cache.get(&(tid as u64)))
                        .and_then(|res| res.as_ref().err())
                        .cloned();
                    async move {
                        // Parallel items start together, after routing: each starts
                        // only if its longest wait fits what routing left of the budget.
                        let rem = overall.saturating_sub(started.elapsed().as_millis() as u64);
                        let outcome = match pre {
                            Some(target) => {
                                match admit_batch_item(
                                    &item.action,
                                    &item.params,
                                    rem,
                                    matches!(target, TargetRef::Peer { .. }),
                                ) {
                                    Err(not_started) => Err(not_started),
                                    Ok(()) => this
                                        .invoke_on_target(
                                            &target,
                                            &item.action,
                                            &item.params,
                                            Some(rem.max(1)),
                                        )
                                        .await
                                        .map(|r| {
                                            annotate_tab_result(
                                                &item.action,
                                                r,
                                                target.profile_id(),
                                            )
                                        }),
                                }
                            }
                            None => {
                                if let Some(err) = create_err.or(tab_err) {
                                    Err(err)
                                } else {
                                    match admit_batch_item(&item.action, &item.params, rem, true) {
                                        Ok(()) => {
                                            this.route_ipc_action(&item.action, &item.params).await
                                        }
                                        Err(not_started) => Err(not_started),
                                    }
                                }
                            }
                        };
                        match outcome {
                            Ok(res) => json!({
                                "index": idx,
                                "action": item.action,
                                "success": true,
                                "result": res,
                            }),
                            Err(err) => json!({
                                "index": idx,
                                "action": item.action,
                                "success": false,
                                "error": err,
                            }),
                        }
                    }
                });
        let results = futures_util::future::join_all(item_futs).await;
        let all_ok = results
            .iter()
            .all(|entry| entry.get("success").and_then(Value::as_bool) == Some(true));
        Ok(json!({ "mode": mode, "results": results, "success": all_ok }))
    }

    fn route_ipc_action<'a>(
        self: &'a Arc<Self>,
        action: &'a str,
        params: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            if action == GUARDED_OWNERSHIP_PROBE || action == RECOVERY_REMOVE_TAB {
                // Leader-to-peer only: these bypass the ordinary output lock.
                return Err(format!("Unknown action: {action}"));
            }
            if action == "hostPing" {
                return Ok(self.liveness_snapshot());
            }
            if action == "hostStatus" {
                return Ok(self.sanitize_sensitive_output(self.host_topology_snapshot()));
            }
            if action != "batch"
                && (params.contains_key("actions") || params.contains_key("commands"))
            {
                return Err("Only a batch can carry actions or commands".to_string());
            }
            if action == "batch" {
                return self.route_batch_action(params).await;
            }
            if action == "sendCommand" {
                if let Some(method) = params.get("method").and_then(Value::as_str).map(str::trim) {
                    if is_disallowed_top_level_cdp_method(method) {
                        return Err(format!(
                            "CDP method \"{method}\" is disallowed on top-level sendCommand"
                        ));
                    }
                }
            }
            if params.contains_key("profileId") {
                let target = self.resolve_explicit_target(params.get("profileId"))?;
                let res = self.invoke_on_target(&target, action, params, None).await?;
                return Ok(annotate_tab_result(action, res, target.profile_id()));
            }
            if action == "listProfiles" {
                let targets = self.get_all_targets();
                let profiles = futures_util::future::join_all(targets.iter().map(|t| {
                    let this = Arc::clone(self);
                    async move {
                        Value::Object(this.probe_profile_summary(t, PROFILE_PROBE_WAIT_MS).await)
                    }
                }))
                .await;
                return Ok(json!({ "profiles": profiles }));
            }

            let (peer_count, local_profile_id) = {
                let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                (mesh.peers.len(), mesh.identity.profile_id.clone())
            };
            if peer_count == 0 {
                let res = self
                    .handle_local_ipc_action(action, &strip_profile_routing_param(params))
                    .await?;
                return Ok(annotate_tab_result(action, res, &local_profile_id));
            }

            if action == "queryTabs" {
                let targets = self.get_all_targets();
                let results = futures_util::future::join_all(targets.iter().map(|t| {
                    let this = Arc::clone(self);
                    async move {
                        (
                            t.profile_id().to_string(),
                            this.invoke_on_target(t, "queryTabs", params, None).await,
                        )
                    }
                }))
                .await;
                let mut merged = Vec::new();
                let mut fulfilled = 0usize;
                let mut first_err: Option<String> = None;
                let mut lock_or_quarantine_err: Option<String> = None;
                for (pid, outcome) in results {
                    match outcome {
                        Ok(val) => {
                            fulfilled += 1;
                            if let Value::Array(arr) = annotate_tab_result("queryTabs", val, &pid) {
                                merged.extend(arr);
                            }
                        }
                        Err(err) => {
                            if is_output_lock_or_quarantine_error(&err) {
                                let is_quar = err.starts_with(OUTPUT_QUARANTINED_PREFIX);
                                if lock_or_quarantine_err.is_none() || is_quar {
                                    lock_or_quarantine_err = Some(err.clone());
                                }
                            }
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
                if let Some(err) = lock_or_quarantine_err {
                    return Err(err);
                }
                if fulfilled == 0 {
                    if let Some(err) = first_err {
                        return Err(err);
                    }
                }
                return Ok(Value::Array(merged));
            }

            if action == "createTab" || action == "createWindow" {
                return self.route_create_action(action, params).await;
            }

            if action == "cleanupManagedTabs" {
                let targets = self.get_all_targets();
                let settled = futures_util::future::join_all(targets.iter().map(|t| {
                    let this = Arc::clone(self);
                    async move {
                        (
                            t.profile_id().to_string(),
                            this.invoke_on_target(t, "cleanupManagedTabs", params, None)
                                .await,
                        )
                    }
                }))
                .await;
                let mut group_count = 0u64;
                let mut tab_count = 0u64;
                let mut closed_tabs = Vec::new();
                let mut released_tabs = Vec::new();
                let mut by_profile = Map::new();
                let mut errors = Map::new();
                let mut fulfilled = 0usize;
                let mut failed = 0usize;
                let mut first_err = None;
                let mut lock_or_quarantine_err: Option<String> = None;
                for (pid, res) in settled {
                    match res {
                        Ok(val) => {
                            fulfilled += 1;
                            if let Some(obj) = val.as_object() {
                                group_count +=
                                    obj.get("groupCount").and_then(Value::as_u64).unwrap_or(0);
                                tab_count +=
                                    obj.get("tabCount").and_then(Value::as_u64).unwrap_or(0);
                                if let Some(arr) = obj.get("closedTabs").and_then(Value::as_array) {
                                    closed_tabs.extend(arr.iter().cloned());
                                }
                                if let Some(arr) = obj.get("releasedTabs").and_then(Value::as_array)
                                {
                                    released_tabs.extend(arr.iter().cloned());
                                }
                            }
                            by_profile.insert(pid, val);
                        }
                        Err(err) => {
                            failed += 1;
                            if is_output_lock_or_quarantine_error(&err) {
                                let is_quar = err.starts_with(OUTPUT_QUARANTINED_PREFIX);
                                if lock_or_quarantine_err.is_none() || is_quar {
                                    lock_or_quarantine_err = Some(err.clone());
                                }
                            }
                            if first_err.is_none() {
                                first_err = Some(err.clone());
                            }
                            errors.insert(pid.clone(), Value::String(err.clone()));
                            by_profile.insert(pid, json!({ "success": false, "error": err }));
                        }
                    }
                }
                if let Some(err) = lock_or_quarantine_err {
                    return Err(err);
                }
                if fulfilled == 0 {
                    if let Some(err) = first_err {
                        return Err(err);
                    }
                }
                let mut out = json!({
                    "success": failed == 0,
                    "groupCount": group_count,
                    "tabCount": tab_count,
                    "closedTabs": closed_tabs,
                    "releasedTabs": released_tabs,
                    "byProfile": Value::Object(by_profile),
                });
                if failed > 0 {
                    out.as_object_mut()
                        .unwrap()
                        .insert("errors".to_string(), Value::Object(errors));
                }
                return Ok(out);
            }

            if action == "setOverlayHidden" {
                let targets = self.get_all_targets();
                let settled = futures_util::future::join_all(targets.iter().map(|t| {
                    let this = Arc::clone(self);
                    async move {
                        (
                            t.profile_id().to_string(),
                            this.invoke_on_target(t, "setOverlayHidden", params, None)
                                .await,
                        )
                    }
                }))
                .await;
                let mut first_ok: Option<Map<String, Value>> = None;
                let mut errors = Map::new();
                let mut fulfilled = 0usize;
                let mut first_err = None;
                let mut lock_or_quarantine_err: Option<String> = None;
                for (pid, res) in settled {
                    match res {
                        Ok(val) => {
                            fulfilled += 1;
                            if first_ok.is_none() {
                                if let Value::Object(m) = val {
                                    first_ok = Some(m);
                                }
                            }
                        }
                        Err(err) => {
                            if is_output_lock_or_quarantine_error(&err) {
                                let is_quar = err.starts_with(OUTPUT_QUARANTINED_PREFIX);
                                if lock_or_quarantine_err.is_none() || is_quar {
                                    lock_or_quarantine_err = Some(err.clone());
                                }
                            }
                            if first_err.is_none() {
                                first_err = Some(err.clone());
                            }
                            errors.insert(pid, Value::String(err));
                        }
                    }
                }
                if let Some(err) = lock_or_quarantine_err {
                    return Err(err);
                }
                if fulfilled == 0 {
                    return Err(
                        first_err.unwrap_or_else(|| "Failed to set overlay state".to_string())
                    );
                }
                let mut out = first_ok.unwrap_or_default();
                let err_empty = errors.is_empty();
                out.insert("success".to_string(), Value::Bool(err_empty));
                if !err_empty {
                    out.insert("errors".to_string(), Value::Object(errors));
                }
                return Ok(Value::Object(out));
            }

            if action == "getOverlayState" {
                let targets = self.get_all_targets();
                let settled = futures_util::future::join_all(targets.iter().map(|t| {
                    let this = Arc::clone(self);
                    async move {
                        (
                            t.profile_id().to_string(),
                            this.invoke_on_target(t, "getOverlayState", params, None)
                                .await,
                        )
                    }
                }))
                .await;
                let mut fulfilled = 0usize;
                let mut failed = 0usize;
                let mut first_ok: Option<Map<String, Value>> = None;
                let mut merged_tab_ids = Vec::new();
                let mut profiles = Vec::new();
                let mut lock_or_quarantine_err: Option<String> = None;
                for (pid, res) in settled {
                    match res {
                        Ok(val) => {
                            fulfilled += 1;
                            let rec = val.as_object().cloned().unwrap_or_default();
                            if let Some(arr) = rec.get("controlledTabIds").and_then(Value::as_array)
                            {
                                for tid in arr {
                                    if tid.is_number() {
                                        merged_tab_ids.push(tid.clone());
                                    }
                                }
                            }
                            if first_ok.is_none() {
                                first_ok = Some(rec.clone());
                            }
                            let mut entry = rec;
                            entry.insert("profileId".to_string(), Value::String(pid));
                            profiles.push(Value::Object(entry));
                        }
                        Err(err) => {
                            failed += 1;
                            if is_output_lock_or_quarantine_error(&err) {
                                let is_quar = err.starts_with(OUTPUT_QUARANTINED_PREFIX);
                                if lock_or_quarantine_err.is_none() || is_quar {
                                    lock_or_quarantine_err = Some(err.clone());
                                }
                            }
                            profiles
                                .push(json!({ "profileId": pid, "success": false, "error": err }));
                        }
                    }
                }
                if let Some(err) = lock_or_quarantine_err {
                    return Err(err);
                }
                if fulfilled == 0 {
                    let msg = profiles
                        .first()
                        .and_then(|p| p.get("error"))
                        .and_then(Value::as_str)
                        .unwrap_or("Failed to read overlay state");
                    return Err(msg.to_string());
                }
                let ok_map = first_ok.unwrap_or_default();
                return Ok(json!({
                    "success": failed == 0,
                    "overlayHidden": ok_map.get("overlayHidden").and_then(Value::as_bool) == Some(true),
                    "controlledTabId": ok_map.get("controlledTabId").cloned().unwrap_or(Value::Null),
                    "controlledTabIds": merged_tab_ids,
                    "profiles": profiles,
                }));
            }

            if let Some(tid) = extract_tab_id(params) {
                return self.route_tab_action(action, params, tid).await;
            }
            if is_tab_targeted_action(action) {
                return self.route_tab_action(action, params, -1).await;
            }
            self.handle_local_ipc_action(action, &strip_profile_routing_param(params))
                .await
        })
    }

    fn close_peer(&self, conn_id: u64, reason: &str) {
        let removed = {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            mesh.peers.remove(&conn_id)
        };
        if let Some(peer) = removed {
            finish_closed_peer(peer, reason);
        }
    }

    fn accept_peer_registration(
        &self,
        writer: &ConnectionWriter,
        req: &Map<String, Value>,
        abort_tx: Option<oneshot::Sender<()>>,
        auth_mode: PeerAuthMode<'_>,
    ) -> Option<u64> {
        if let PeerAuthMode::Strict {
            server_vk,
            transcript_hash,
        } = auth_mode
        {
            let sig_ok = req
                .get("peerAuthSignature")
                .and_then(|v| HybridSignature::from_value(v).ok())
                .is_some_and(|sig| {
                    server_vk
                        .verify(PEER_REGISTER_DOMAIN, transcript_hash, &sig)
                        .is_ok()
                });
            if !sig_ok {
                writer.send(json!({
                    "type": "peerRejected",
                    "success": false,
                    "error": "Unauthorized peer registration: missing or invalid peerAuthSignature",
                }));
                return None;
            }
        }

        let Some(requested_pid) = req
            .get("profileId")
            .and_then(Value::as_str)
            .filter(|s| is_valid_profile_id(s))
        else {
            writer.send(json!({
                "type": "peerRejected",
                "success": false,
                "error": "Invalid peer profileId",
            }));
            return None;
        };

        let pid = req
            .get("pid")
            .and_then(Value::as_u64)
            .filter(|&p| p > 0)
            .unwrap_or(0);
        let extension_id = req
            .get("extensionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let started_at = finite_number_or_default(req.get("startedAt"), now_ms() as f64) as u64;
        let initial_locked = req
            .get("sensitiveExtractionInProgress")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let initial_quarantined = req
            .get("browserOutputQuarantined")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Compare with the leader's identity, enforce role/closed/MAX_PEERS, find
        // replaced peers and insert in one critical section so a concurrent `hello`
        // or close cannot slip between the check and the insert.
        let registered: Result<(u64, String, Vec<PeerConnection>), &'static str> = {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            if mesh.role != HostRole::Leader || self.closed.load(Ordering::Acquire) {
                Err("Leader is not accepting peer registrations")
            } else {
                let leader_pid = mesh.identity.profile_id.clone();
                if requested_pid == leader_pid {
                    Err("Peer profileId conflicts with leader profileId")
                } else {
                    let replaced_ids: Vec<u64> = mesh
                        .peers
                        .values()
                        .filter(|p| p.profile_id == requested_pid)
                        .map(|p| p.conn_id)
                        .collect();
                    if mesh.peers.len().saturating_sub(replaced_ids.len()) >= MAX_PEERS {
                        Err("Maximum peer limit (32) reached")
                    } else {
                        // Removed before the new one is inserted: never two connections
                        // for one profile in the mesh, even for an instant.
                        let replaced = remove_peers(&mut mesh, replaced_ids);
                        let cid = mesh.peer_conn_seq;
                        mesh.peer_conn_seq += 1;
                        mesh.peers.insert(
                            cid,
                            PeerConnection {
                                conn_id: cid,
                                profile_id: requested_pid.to_string(),
                                pid,
                                extension_id,
                                started_at,
                                sensitive_extraction_in_progress: initial_locked,
                                browser_output_quarantined: initial_quarantined,
                                writer: writer.clone(),
                                abort_tx,
                                pending: HashMap::new(),
                            },
                        );
                        Ok((cid, leader_pid, replaced))
                    }
                }
            }
        };
        let (conn_id, leader_pid, replaced) = match registered {
            Ok(v) => v,
            Err(err_msg) => {
                writer.send(json!({
                    "type": "peerRejected",
                    "success": false,
                    "error": err_msg,
                }));
                return None;
            }
        };
        for peer in replaced {
            finish_closed_peer(
                peer,
                &format!("Peer {requested_pid} replaced by a newer connection"),
            );
        }

        writer.send(json!({
            "type": "peerRegistered",
            "profileId": requested_pid,
            "leaderProfileId": leader_pid,
        }));
        Some(conn_id)
    }

    /// Handles control frames on a registered peer connection. Returns `true` if
    /// the connection should close immediately (self-rejected or already evicted).
    fn handle_peer_control_frame(&self, conn_id: u64, frame: &Map<String, Value>) -> bool {
        let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
        if ftype == "peerUpdate" {
            let new_pid = frame
                .get("profileId")
                .and_then(Value::as_str)
                .filter(|s| is_valid_profile_id(s))
                .map(|s| s.to_string());
            let new_ext = frame
                .get("extensionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let new_locked = frame
                .get("sensitiveExtractionInProgress")
                .and_then(Value::as_bool);
            let new_quarantined = frame
                .get("browserOutputQuarantined")
                .and_then(Value::as_bool);
            // Verify membership first, then check against the leader, drop duplicates,
            // and update in one critical section so a stale/evicted connection can never
            // kick a replacement peer.
            let (evicted, rejected, replaced) = {
                let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                if !mesh.peers.contains_key(&conn_id) {
                    (true, None, Vec::new())
                } else {
                    match new_pid.as_deref() {
                        Some(pid) if pid == mesh.identity.profile_id => {
                            let writer = mesh.peers.get(&conn_id).map(|p| p.writer.clone());
                            let this_peer = mesh.peers.remove(&conn_id);
                            (false, Some((writer, this_peer)), Vec::new())
                        }
                        Some(pid) => {
                            let dup_ids: Vec<u64> = mesh
                                .peers
                                .values()
                                .filter(|p| p.conn_id != conn_id && p.profile_id == pid)
                                .map(|p| p.conn_id)
                                .collect();
                            let replaced = remove_peers(&mut mesh, dup_ids);
                            if let Some(peer) = mesh.peers.get_mut(&conn_id) {
                                peer.profile_id = pid.to_string();
                                if let Some(ref ext) = new_ext {
                                    peer.extension_id = Some(ext.clone());
                                }
                                if let Some(v) = new_locked {
                                    peer.sensitive_extraction_in_progress = v;
                                }
                                if let Some(v) = new_quarantined {
                                    peer.browser_output_quarantined = v;
                                }
                            }
                            (false, None, replaced)
                        }
                        None => {
                            if let Some(peer) = mesh.peers.get_mut(&conn_id) {
                                if let Some(ref ext) = new_ext {
                                    peer.extension_id = Some(ext.clone());
                                }
                                if let Some(v) = new_locked {
                                    peer.sensitive_extraction_in_progress = v;
                                }
                                if let Some(v) = new_quarantined {
                                    peer.browser_output_quarantined = v;
                                }
                            }
                            (false, None, Vec::new())
                        }
                    }
                }
            };
            if evicted {
                return true;
            }
            let pid = new_pid.unwrap_or_default();
            let mut should_close = false;
            if let Some((writer, this_peer)) = rejected {
                should_close = true;
                if let Some(w) = writer {
                    w.send(json!({
                        "type": "peerRejected",
                        "success": false,
                        "error": "Peer profileId conflicts with leader profileId",
                    }));
                }
                if let Some(peer) = this_peer {
                    finish_closed_peer(
                        peer,
                        &format!("Peer {pid} conflicts with leader profileId"),
                    );
                }
            }
            for peer in replaced {
                finish_closed_peer(peer, &format!("Peer {pid} replaced by updated connection"));
            }
            return should_close;
        }

        if ftype == "peerResponse" {
            let Some(request_id) = frame.get("requestId").and_then(Value::as_u64) else {
                return false;
            };
            let tx = {
                let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                mesh.peers
                    .get_mut(&conn_id)
                    .and_then(|p| p.pending.remove(&request_id))
            };
            if let Some(tx) = tx {
                if frame.get("success").and_then(Value::as_bool) == Some(true) {
                    let res = frame.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(res));
                } else {
                    let msg = frame
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("Peer request failed")
                        .to_string();
                    let _ = tx.send(Err(msg));
                }
            }
        }
        false
    }

    async fn handle_external_ipc_request(
        self: &Arc<Self>,
        writer: &ConnectionWriter,
        req: Map<String, Value>,
    ) {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let action = req
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut params = req;
        params.remove("action");
        params.remove("id");

        if action.is_empty() {
            writer.send(json!({
                "id": id,
                "success": false,
                "error": "IPC request requires a non-empty string action",
            }));
            return;
        }

        match self.route_ipc_action(&action, &params).await {
            Ok(result) => {
                let outgoing = if action == "extractSecretGuarded" {
                    result
                } else {
                    self.sanitize_sensitive_output(result)
                };
                writer.send(json!({
                    "id": id,
                    "success": true,
                    "result": outgoing,
                }));
            }
            Err(err) => {
                let sanitized = self.sanitize_sensitive_error(&err);
                writer.send(json!({
                    "id": id,
                    "success": false,
                    "error": sanitized,
                }));
            }
        }
    }

    async fn execute_peer_request(
        self: &Arc<Self>,
        writer: &ConnectionWriter,
        request_id: Value,
        action: Option<&str>,
        params: &Map<String, Value>,
    ) {
        let Some(act) = action.map(str::trim).filter(|s| !s.is_empty()) else {
            writer.send(json!({
                "type": "peerResponse",
                "requestId": request_id,
                "success": false,
                "error": "Peer request requires a non-empty string action",
            }));
            return;
        };
        if act == GUARDED_OWNERSHIP_PROBE {
            let result = match extract_positive_int(params.get("tabId")) {
                Some(tab_id) => {
                    let timeout_ms = params
                        .get("timeoutMs")
                        .and_then(crate::chrome_wait::json_safe_u64)
                        .filter(|&v| v > 0)
                        .map(|v| v.min(ROUTING_PROBE_WAIT_MS))
                        .unwrap_or(ROUTING_PROBE_WAIT_MS);
                    self.probe_guarded_tab_local(tab_id, timeout_ms).await
                }
                None => TabProbeOutcome {
                    exists: false,
                    indeterminate: true,
                    reason: Some("invalid tabId".to_string()),
                },
            };
            let mut obj = Map::new();
            obj.insert("exists".to_string(), Value::Bool(result.exists));
            if result.indeterminate {
                obj.insert("indeterminate".to_string(), Value::Bool(true));
            }
            if let Some(reason) = result.reason {
                obj.insert("reason".to_string(), Value::String(reason));
            }
            writer.send(json!({
                "type": "peerResponse",
                "requestId": request_id,
                "success": true,
                "result": self.sanitize_sensitive_output(Value::Object(obj)),
            }));
            return;
        }
        if act == RECOVERY_REMOVE_TAB {
            let Some(tab_id) = extract_positive_int(params.get("tabId")) else {
                writer.send(json!({
                    "type": "peerResponse",
                    "requestId": request_id,
                    "success": false,
                    "error": "Recovery removeTab requires a valid tabId",
                }));
                return;
            };
            let mut rm = Map::new();
            rm.insert("tabId".to_string(), Value::from(tab_id));
            rm.insert("sensitive".to_string(), Value::Bool(true));
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("leaderGuardCapacityFailure");
            rm.insert("reason".to_string(), Value::String(reason.to_string()));
            match self.request_from_chrome("removeTab", &rm, true).await {
                Ok(result) => writer.send(json!({
                    "type": "peerResponse",
                    "requestId": request_id,
                    "success": true,
                    "result": result,
                })),
                Err(err) => writer.send(json!({
                    "type": "peerResponse",
                    "requestId": request_id,
                    "success": false,
                    "error": self.sanitize_sensitive_error(&err),
                })),
            };
            return;
        }
        match self.handle_local_ipc_action(act, params).await {
            Ok(result) => {
                writer.send(json!({
                    "type": "peerResponse",
                    "requestId": request_id,
                    "success": true,
                    "result": result,
                }));
            }
            Err(err) => {
                let sanitized = self.sanitize_sensitive_error(&err);
                writer.send(json!({
                    "type": "peerResponse",
                    "requestId": request_id,
                    "success": false,
                    "error": sanitized,
                }));
            }
        }
    }

    fn schedule_leader_reelection(self: &Arc<Self>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let delay_ms = {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            if mesh.reconnect_scheduled || mesh.peer_rejection_halted {
                return;
            }
            mesh.role = HostRole::Starting;
            mesh.reconnect_scheduled = true;
            let base = PEER_RECONNECT_BASE_MS
                .saturating_mul(1u64 << mesh.reconnect_attempt.min(8))
                .min(PEER_RECONNECT_MAX_MS);
            mesh.reconnect_attempt = (mesh.reconnect_attempt + 1).min(8);
            let jitter = random_bytes::<1>()
                .map(|b| (b[0] as u64) % 100)
                .unwrap_or(17);
            base + jitter
        };

        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let halted = {
                let mut mesh = this.mesh.lock().unwrap_or_else(|e| e.into_inner());
                mesh.reconnect_scheduled = false;
                mesh.peer_rejection_halted
            };
            if halted || this.closed.load(Ordering::Acquire) {
                return;
            }
            if this.setup_ipc_or_join_leader(true).await.is_err()
                && !this.closed.load(Ordering::Acquire)
            {
                this.schedule_leader_reelection();
            }
        });
    }

    fn setup_ipc_or_join_leader<'a>(
        self: &'a Arc<Self>,
        retry_on_gone_leader: bool,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if self.closed.load(Ordering::Acquire) {
                return Err("Native Host IPC startup was cancelled before binding".to_string());
            }
            let has_srv_cfg = {
                self.pqc_server_cfg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
            };
            if !has_srv_cfg {
                let pqc_dir = self.pqc_dir.clone();
                let auto = self.auto_provision_pqc;
                let cfg = tokio::task::spawn_blocking(move || {
                    load_pqc_server_config(pqc_dir.as_deref(), auto)
                })
                .await
                .map_err(|e| format!("Failed loading PQC server config: {e}"))?
                .map_err(|e| e.to_string())?;
                *self
                    .pqc_server_cfg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(cfg);
            }

            ensure_socket_dir(&self.socket_path)?;
            let mode = prepare_socket_path(&self.socket_path).await?;
            if self.closed.load(Ordering::Acquire) {
                return Err("Native Host IPC startup was cancelled before binding".to_string());
            }

            if mode == SocketMode::Join {
                match self.join_leader().await {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        if retry_on_gone_leader
                            && !self.closed.load(Ordering::Acquire)
                            && (err.contains("Connection refused")
                                || err.contains("No such file")
                                || err.contains("ENOENT")
                                || err.contains("ECONNREFUSED")
                                || err.contains("closed peer registration")
                                || err.contains("Connection reset")
                                || err.contains("Broken pipe"))
                        {
                            return self.setup_ipc_or_join_leader(false).await;
                        }
                        return Err(err);
                    }
                }
            }

            match self.bind_leader_ipc_server().await {
                Ok(()) => Ok(()),
                Err(BindError::AddrInUse(orig)) if !self.closed.load(Ordering::Acquire) => {
                    match self.join_leader().await {
                        Ok(()) => Ok(()),
                        Err(err) => {
                            if retry_on_gone_leader
                                && !self.closed.load(Ordering::Acquire)
                                && (err.contains("Connection refused")
                                    || err.contains("No such file")
                                    || err.contains("ENOENT")
                                    || err.contains("ECONNREFUSED")
                                    || err.contains("closed peer registration")
                                    || err.contains("Connection reset")
                                    || err.contains("Broken pipe"))
                            {
                                return self.setup_ipc_or_join_leader(false).await;
                            }
                            Err(format!("{orig}; join retry failed: {err}"))
                        }
                    }
                }
                Err(BindError::Other(msg)) | Err(BindError::AddrInUse(msg)) => Err(msg),
            }
        })
    }

    async fn join_leader(self: &Arc<Self>) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("Native Host IPC startup was cancelled before joining leader".to_string());
        }
        let pqc_dir = self.pqc_dir.clone();
        let client_cfg: PqcClientConfig =
            tokio::task::spawn_blocking(move || load_pqc_client_config(pqc_dir.as_deref()))
                .await
                .map_err(|e| format!("Failed loading PQC client config: {e}"))?
                .map_err(|e| e.to_string())?;

        let socket_path = self.socket_path.clone();
        #[cfg(unix)]
        crate::ipc_client::check_unix_socket_security(&socket_path).map_err(|e| e.to_string())?;
        let handshake_res = tokio::time::timeout(Duration::from_millis(HOST_LOCAL_WAIT_MS), async {
            let stream = connect_ipc_stream(&socket_path)
                .await
                .map_err(|e| format!("Native Host socket is already active ({e}): {}", socket_path.display()))?;
            let (mut reader_half, mut writer_half) = tokio::io::split(stream);
            let mut line_reader = IncrementalLineReader::new(MAX_IPC_HANDSHAKE_LINE_BYTES);

            let (init_locked, init_quarantined) = {
                let g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    g.sensitive_extraction_in_progress,
                    g.browser_output_quarantined,
                )
            };
            let (sent_pid, sent_ext) = {
                let mesh_guard = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                let id = &mesh_guard.identity;
                (id.profile_id.clone(), id.extension_id.clone())
            };
            let mut reg_payload = json!({
                "action": "__registerPeer",
                "profileId": sent_pid,
                "pid": std::process::id(),
                "extensionId": sent_ext,
                "startedAt": self.started_at_ms,
                "sensitiveExtractionInProgress": init_locked,
                "browserOutputQuarantined": init_quarantined,
            });

            let split_crypto = if client_cfg.policy == IpcTransportPolicy::CompatibilityLocalUnix {
                let mut reg_bytes = serde_json::to_vec(&reg_payload).map_err(|e| e.to_string())?;
                reg_bytes.push(b'\n');
                writer_half
                    .write_all(&reg_bytes)
                    .await
                    .map_err(|e| format!("Native Host socket is already active ({e}): {}", socket_path.display()))?;
                writer_half.flush().await.ok();
                None
            } else {
                let peer_auth_kp = {
                    let guard = self
                        .pqc_server_cfg
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.as_ref().and_then(|c| c.server_auth_kp.clone())
                }
                .ok_or_else(|| {
                    "Cnsa2Strict peer registration requires server-auth-key.json".to_string()
                })?;

                let mut sess = PqcIpcClientSession::new(client_cfg, None).map_err(|e| {
                    format!(
                        "Native Host socket is already active ({e}): {}",
                        socket_path.display()
                    )
                })?;
                let hello = sess.start_handshake().map_err(|e| {
                    format!(
                        "Native Host socket is already active ({e}): {}",
                        socket_path.display()
                    )
                })?;
                let mut hello_bytes = serde_json::to_vec(&hello).map_err(|e| e.to_string())?;
                hello_bytes.push(b'\n');
                writer_half
                    .write_all(&hello_bytes)
                    .await
                    .map_err(|e| format!("Native Host socket is already active ({e}): {}", socket_path.display()))?;
                writer_half.flush().await.ok();

                let Some(sh_line) = line_reader.read_next_line(&mut reader_half).await.map_err(|e| e.to_string())? else {
                    return Err(format!(
                        "Native Host socket is already active and closed peer registration: {}",
                        socket_path.display()
                    ));
                };
                let sh_val: Value = serde_json::from_slice(&sh_line).map_err(|_| {
                    format!(
                        "Native Host socket is already active and returned invalid registration JSON: {}",
                        socket_path.display()
                    )
                })?;
                if !sh_val.is_object() {
                    return Err(format!(
                        "Native Host socket is already active and returned invalid registration JSON: {}",
                        socket_path.display()
                    ));
                }

                let (mut sess, finish) = tokio::task::spawn_blocking(move || {
                    let finish = sess.process_server_hello(&sh_val)?;
                    Ok::<_, crate::error::PqcError>((sess, finish))
                })
                .await
                .map_err(|e| format!("Peer handshake join error: {e}"))?
                .map_err(|e| {
                    format!(
                        "Native Host socket is already active ({e}): {}",
                        socket_path.display()
                    )
                })?;

                let transcript_hash = sess
                    .transcript_hash()
                    .ok_or_else(|| "Missing PQC session transcript hash".to_string())?;
                let peer_sig = peer_auth_kp
                    .sign(PEER_REGISTER_DOMAIN, transcript_hash)
                    .map_err(|e| format!("Failed signing peer registration: {e}"))?;
                reg_payload["peerAuthSignature"] =
                    serde_json::to_value(&peer_sig).map_err(|e| e.to_string())?;

                let mut finish_bytes = serde_json::to_vec(&finish).map_err(|e| e.to_string())?;
                finish_bytes.push(b'\n');
                let reg_line = sess.encrypt_outgoing_frame_line(&reg_payload).map_err(|e| e.to_string())?;
                writer_half
                    .write_all(&finish_bytes)
                    .await
                    .map_err(|e| format!("Native Host socket is already active ({e}): {}", socket_path.display()))?;
                writer_half
                    .write_all(&reg_line)
                    .await
                    .map_err(|e| format!("Native Host socket is already active ({e}): {}", socket_path.display()))?;
                writer_half.flush().await.ok();
                Some(sess.into_split_authenticated().map_err(|e| e.to_string())?)
            };

            let Some(reg_line) = line_reader.read_next_line(&mut reader_half).await.map_err(|e| e.to_string())? else {
                return Err(format!(
                    "Native Host socket is already active and closed peer registration: {}",
                    socket_path.display()
                ));
            };
            let raw_reg: Value = serde_json::from_slice(&reg_line).map_err(|_| {
                format!(
                    "Native Host socket is already active and returned invalid registration JSON: {}",
                    socket_path.display()
                )
            })?;
            let (mut rx_crypto, tx_crypto) = match split_crypto {
                Some((r, w)) => (Some(r), Some(w)),
                None => (None, None),
            };
            let reg_msg = match rx_crypto.as_mut() {
                Some(rx) => Value::Object(rx.decrypt_incoming_frame(&raw_reg).map_err(|e| {
                    format!(
                        "Native Host socket is already active ({e}): {}",
                        socket_path.display()
                    )
                })?),
                None => raw_reg,
            };
            let reg_type = reg_msg.get("type").and_then(Value::as_str);
            if reg_type != Some("peerRegistered") {
                let err_msg = reg_msg
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unexpected registration response");
                if reg_type == Some("peerRejected") && is_permanent_peer_rejection(err_msg) {
                    eprintln!(
                        "Peer registration permanently rejected by leader ({err_msg}); halting automatic re-election until profileId changes"
                    );
                    let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                    mesh.peer_rejection_halted = true;
                }
                return Err(format!(
                    "Native Host socket is already active ({err_msg}): {}",
                    socket_path.display()
                ));
            }
            Ok((reader_half, writer_half, line_reader, rx_crypto, tx_crypto, sent_pid, sent_ext))
        })
        .await
        .map_err(|_| {
            format!(
                "Native Host socket is already active and did not answer peer registration: {}",
                self.socket_path.display()
            )
        })??;

        let (
            mut reader_half,
            writer_half,
            mut line_reader,
            mut rx_crypto,
            tx_crypto,
            sent_pid,
            sent_ext,
        ) = handshake_res;
        if rx_crypto.is_some() {
            line_reader.set_max_bytes(MAX_IPC_RESPONSE_LINE_BYTES);
        } else {
            line_reader.set_max_bytes(MAX_IPC_LINE_BYTES);
        }

        if self.closed.load(Ordering::Acquire) {
            return Err(
                "Native Host IPC startup was cancelled during peer registration".to_string(),
            );
        }

        let (abort_tx, mut abort_rx) = oneshot::channel();
        let (conn_writer, writer_rx, writer_signal) =
            ConnectionWriter::channel(IPC_WRITER_QUEUE_CAPACITY);

        {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                return Err(
                    "Native Host IPC startup was cancelled during peer registration".to_string(),
                );
            }
            mesh.role = HostRole::Peer;
            mesh.leader_writer = Some(conn_writer.clone());
            mesh.leader_abort_tx = Some(abort_tx);
            mesh.reconnect_attempt = 0;
            mesh.peer_rejection_halted = false;
        }
        let writer_handle = spawn_ipc_writer_task(writer_half, writer_rx, tx_crypto, writer_signal);

        let (cur_pid, cur_ext) = {
            let mesh_guard = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let id = &mesh_guard.identity;
            (id.profile_id.clone(), id.extension_id.clone())
        };
        if cur_pid != sent_pid || cur_ext != sent_ext {
            conn_writer.send(json!({
                "type": "peerUpdate",
                "profileId": cur_pid,
                "extensionId": cur_ext,
            }));
        }

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut halt_reelection = false;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut abort_rx => break,
                    _ = conn_writer.wait_backpressured() => break,
                    read_res = line_reader.read_next_line(&mut reader_half) => {
                        match read_res {
                            Ok(Some(line)) => {
                                if line.iter().all(|b| b.is_ascii_whitespace()) {
                                    continue;
                                }
                                let msg_map = match rx_crypto.as_mut() {
                                    Some(rx) => match rx.decrypt_incoming_frame_bytes(&line) {
                                        Ok(m) => m,
                                        Err(err) => {
                                            eprintln!("Peer frame decryption error: {err}");
                                            break;
                                        }
                                    },
                                    None => match serde_json::from_slice::<Value>(&line) {
                                        Ok(Value::Object(m)) => m,
                                        _ => continue,
                                    },
                                };
                                match msg_map.get("type").and_then(Value::as_str) {
                                    Some("peerRejected") => {
                                        let err_msg = msg_map
                                            .get("error")
                                            .and_then(Value::as_str)
                                            .unwrap_or("peer rejected by leader");
                                        if is_permanent_peer_rejection(err_msg) {
                                            eprintln!(
                                                "Peer permanently rejected by leader ({err_msg}); halting automatic re-election until profileId changes"
                                            );
                                            halt_reelection = true;
                                        }
                                        break;
                                    }
                                    Some("peerRequest") => {
                                        let req_id = msg_map.get("requestId").cloned().unwrap_or(Value::Null);
                                        let action = msg_map.get("action").and_then(Value::as_str).map(str::to_string);
                                        let params = msg_map
                                            .get("params")
                                            .and_then(Value::as_object)
                                            .cloned()
                                            .unwrap_or_default();
                                        let peer_this = Arc::clone(&this);
                                        let w = conn_writer.clone();
                                        tokio::spawn(async move {
                                            peer_this.execute_peer_request(&w, req_id, action.as_deref(), &params).await;
                                        });
                                    }
                                    _ => {}
                                }
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            writer_handle.abort();
            {
                let mut mesh = this.mesh.lock().unwrap_or_else(|e| e.into_inner());
                mesh.leader_writer = None;
                mesh.leader_abort_tx = None;
                if halt_reelection {
                    mesh.role = HostRole::Starting;
                    mesh.peer_rejection_halted = true;
                }
            }
            if !halt_reelection && !this.closed.load(Ordering::Acquire) {
                this.schedule_leader_reelection();
            }
        });

        Ok(())
    }

    async fn bind_leader_ipc_server(self: &Arc<Self>) -> Result<(), BindError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(BindError::Other(
                "Native Host IPC startup was cancelled before binding".to_string(),
            ));
        }
        let srv_cfg = {
            let guard = self
                .pqc_server_cfg
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        .ok_or_else(|| BindError::Other("Missing PQC server config".to_string()))?;

        #[cfg(unix)]
        {
            let listener = tokio::net::UnixListener::bind(&self.socket_path).map_err(|e| {
                if e.kind() == ErrorKind::AddrInUse {
                    BindError::AddrInUse(format!("Native Host IPC listener failed: {e}"))
                } else {
                    BindError::Other(format!("Native Host IPC listener failed: {e}"))
                }
            })?;

            fs_set_socket_permissions(&self.socket_path).map_err(BindError::Other)?;
            let identity = inspect_socket_identity(&self.socket_path).map_err(BindError::Other)?;

            if self.closed.load(Ordering::Acquire) {
                drop(listener);
                remove_socket_if_owned(&self.socket_path, Some(identity));
                return Err(BindError::Other(
                    "Native Host IPC startup was cancelled after binding".to_string(),
                ));
            }

            if let Err(err) = self.write_pid_file() {
                drop(listener);
                remove_socket_if_owned(&self.socket_path, Some(identity));
                return Err(BindError::Other(format!(
                    "Native Host PID file write failed: {err}"
                )));
            }

            let this = Arc::clone(self);
            let accept_task = tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, _)) => {
                            let Ok(permit) = this.ipc_conn_semaphore.clone().try_acquire_owned()
                            else {
                                drop(stream);
                                continue;
                            };
                            let client_this = Arc::clone(&this);
                            let cfg = srv_cfg.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                client_this.serve_ipc_connection(stream, cfg).await;
                            });
                        }
                        Err(err) => {
                            if this.closed.load(Ordering::Acquire) {
                                break;
                            }
                            eprintln!("Native Host IPC accept error: {err}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            });

            let cancelled = {
                let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                if self.closed.load(Ordering::Acquire) {
                    accept_task.abort();
                    true
                } else {
                    mesh.socket_identity = Some(identity);
                    mesh.role = HostRole::Leader;
                    mesh.reconnect_attempt = 0;
                    mesh.accept_task = Some(accept_task);
                    false
                }
            };
            if cancelled {
                remove_socket_if_owned(&self.socket_path, Some(identity));
                self.remove_pid_file();
                return Err(BindError::Other(
                    "Native Host IPC startup was cancelled after binding".to_string(),
                ));
            }
            eprintln!(
                "Native Host IPC listening on {}",
                self.socket_path.display()
            );
            Ok(())
        }

        #[cfg(windows)]
        {
            let pipe_path = self.socket_path.clone();
            let first_server = windows_pipe::bind_first_instance(&pipe_path)?;
            if self.closed.load(Ordering::Acquire) {
                return Err(BindError::Other(
                    "Native Host IPC startup was cancelled after binding".to_string(),
                ));
            }
            if let Err(err) = self.write_pid_file() {
                return Err(BindError::Other(format!(
                    "Native Host PID file write failed: {err}"
                )));
            }
            let this = Arc::clone(self);
            let accept_task = tokio::spawn(async move {
                windows_pipe::accept_loop(this, pipe_path, first_server, srv_cfg).await;
            });
            let cancelled = {
                let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                if self.closed.load(Ordering::Acquire) {
                    accept_task.abort();
                    true
                } else {
                    mesh.role = HostRole::Leader;
                    mesh.reconnect_attempt = 0;
                    mesh.accept_task = Some(accept_task);
                    false
                }
            };
            if cancelled {
                self.remove_pid_file();
                return Err(BindError::Other(
                    "Native Host IPC startup was cancelled after binding".to_string(),
                ));
            }
            eprintln!(
                "Native Host IPC listening on {}",
                self.socket_path.display()
            );
            Ok(())
        }
    }

    pub(crate) async fn serve_ipc_connection<S>(
        self: Arc<Self>,
        stream: S,
        srv_cfg: PqcServerConfig,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader_half, mut writer_half) = tokio::io::split(stream);
        let is_strict = srv_cfg.policy != IpcTransportPolicy::CompatibilityLocalUnix;
        let mut line_reader = IncrementalLineReader::new(if is_strict {
            MAX_IPC_HANDSHAKE_LINE_BYTES
        } else {
            MAX_IPC_LINE_BYTES
        });
        let server_auth_vk = srv_cfg.server_auth_kp.as_ref().map(|kp| kp.verifying_key());
        let (rx_crypto, tx_crypto): (Option<PqcFrameReader>, Option<PqcFrameWriter>) = if !is_strict
        {
            (None, None)
        } else {
            let mut sess = PqcIpcServerSession::new(
                srv_cfg
                    .server_auth_kp
                    .expect("server_auth_kp required in strict mode"),
                srv_cfg.floor,
                srv_cfg.pinned_client_vks,
                srv_cfg.policy_manifest,
            );
            tokio::time::timeout(Duration::from_millis(HOST_LOCAL_WAIT_MS), async {
                loop {
                    let line = match line_reader.read_next_line(&mut reader_half).await {
                        Ok(Some(l)) => l,
                        Ok(None) | Err(_) => return None,
                    };
                    if line.iter().all(|b| b.is_ascii_whitespace()) {
                        continue;
                    }
                    let Ok(parsed) = serde_json::from_slice::<Value>(&line) else {
                        let _ = write_plain_json_line(
                            &mut writer_half,
                            &json!({ "success": false, "error": "Invalid IPC JSON payload" }),
                        )
                        .await;
                        return None;
                    };
                    if !parsed.is_object() {
                        let _ = write_plain_json_line(
                            &mut writer_half,
                            &json!({ "success": false, "error": "Invalid IPC JSON payload" }),
                        )
                        .await;
                        return None;
                    }

                    let step = tokio::task::spawn_blocking(move || {
                        let reply = sess.handle_handshake_object(&parsed);
                        (sess, reply)
                    })
                    .await;
                    let Ok((returned_sess, reply_res)) = step else {
                        return None;
                    };
                    sess = returned_sess;

                    match reply_res {
                        Ok(Some(reply_val)) => {
                            if write_plain_json_line(&mut writer_half, &reply_val)
                                .await
                                .is_err()
                            {
                                return None;
                            }
                        }
                        Ok(None) => {
                            if sess.is_authenticated() {
                                return sess
                                    .into_split_authenticated()
                                    .ok()
                                    .map(|(r, w)| (Some(r), Some(w)));
                            }
                        }
                        Err(err) => {
                            let _ = write_plain_json_line(
                                &mut writer_half,
                                &json!({ "success": false, "error": err.to_string() }),
                            )
                            .await;
                            return None;
                        }
                    }
                }
            })
            .await
            .ok()
            .flatten()
            .unwrap_or((None, None))
        };
        if is_strict {
            if rx_crypto.is_none() || tx_crypto.is_none() {
                return;
            }
            line_reader.set_max_bytes(MAX_IPC_RESPONSE_LINE_BYTES);
        }

        let (writer, rx, writer_signal) = ConnectionWriter::channel(IPC_WRITER_QUEUE_CAPACITY);
        let (abort_tx, mut abort_rx) = oneshot::channel::<()>();
        let mut abort_tx_opt = Some(abort_tx);
        let writer_handle = spawn_ipc_writer_task(writer_half, rx, tx_crypto, writer_signal);

        let mut rx_crypto = rx_crypto;
        let mut peer_conn_id: Option<u64> = None;
        let mut has_handled_ordinary_request = false;
        let mut compat_first_line_pending = !is_strict;

        loop {
            if writer.is_backpressured() {
                break;
            }
            let line = if compat_first_line_pending {
                tokio::select! {
                    biased;
                    _ = &mut abort_rx => break,
                    _ = writer.wait_backpressured() => break,
                    read_res = tokio::time::timeout(
                        Duration::from_millis(HOST_LOCAL_WAIT_MS),
                        line_reader.read_next_line(&mut reader_half),
                    ) => {
                        match read_res {
                            Ok(Ok(Some(l))) => l,
                            _ => break,
                        }
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = &mut abort_rx => break,
                    _ = writer.wait_backpressured() => break,
                    read_res = line_reader.read_next_line(&mut reader_half) => {
                        match read_res {
                            Ok(Some(l)) => l,
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            };
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if compat_first_line_pending {
                compat_first_line_pending = false;
            }
            let msg_map = match rx_crypto.as_mut() {
                Some(rx) => match rx.decrypt_incoming_frame_bytes(&line) {
                    Ok(m) => m,
                    Err(_) => break,
                },
                None => match serde_json::from_slice::<Value>(&line) {
                    Ok(Value::Object(m)) => m,
                    _ => {
                        has_handled_ordinary_request = true;
                        writer
                            .send(json!({ "success": false, "error": "Invalid IPC JSON payload" }));
                        continue;
                    }
                },
            };

            if let Some(cid) = peer_conn_id {
                if self.handle_peer_control_frame(cid, &msg_map) {
                    break;
                }
                continue;
            }

            if msg_map.get("action").and_then(Value::as_str) == Some("__registerPeer") {
                if has_handled_ordinary_request {
                    writer.send(json!({
                        "type": "peerRejected",
                        "success": false,
                        "error": "__registerPeer is only allowed as the first request on a connection",
                    }));
                    break;
                }
                let auth_mode = if is_strict {
                    let (Some(vk), Some(rx)) = (server_auth_vk.as_ref(), rx_crypto.as_ref()) else {
                        break;
                    };
                    PeerAuthMode::Strict {
                        server_vk: vk,
                        transcript_hash: rx.transcript_hash(),
                    }
                } else {
                    PeerAuthMode::Compat
                };
                peer_conn_id = self.accept_peer_registration(
                    &writer,
                    &msg_map,
                    abort_tx_opt.take(),
                    auth_mode,
                );
                if peer_conn_id.is_none() {
                    break;
                }
                continue;
            }

            has_handled_ordinary_request = true;
            let req_this = Arc::clone(&self);
            let w = writer.clone();
            tokio::spawn(async move {
                req_this.handle_external_ipc_request(&w, msg_map).await;
            });
        }

        if writer.is_backpressured() {
            writer_handle.abort();
        }
        if let Some(cid) = peer_conn_id {
            let pid_name = {
                let mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                mesh.peers
                    .get(&cid)
                    .map(|p| p.profile_id.clone())
                    .unwrap_or_else(|| "unknown".to_string())
            };
            self.close_peer(cid, &format!("Peer profile {pid_name} disconnected"));
        }
        drop(writer);
    }

    fn write_pid_file(&self) -> Result<(), String> {
        let pid_path = pid_file_path_for_socket(&self.socket_path);
        match std::fs::remove_file(&pid_path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        use std::io::Write;
        let mut file = opts.open(&pid_path).map_err(|e| e.to_string())?;
        writeln!(file, "{}", std::process::id()).map_err(|e| e.to_string())?;
        let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
        mesh.pid_file_written = true;
        Ok(())
    }

    fn remove_pid_file(&self) {
        let should_remove = {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            let prev = mesh.pid_file_written;
            mesh.pid_file_written = false;
            prev
        };
        if !should_remove {
            return;
        }
        let pid_path = pid_file_path_for_socket(&self.socket_path);
        if let Ok(raw) = std::fs::read_to_string(&pid_path) {
            if raw.trim().parse::<u32>().ok() == Some(std::process::id()) {
                let _ = std::fs::remove_file(&pid_path);
            }
        }
    }

    fn close(&self) {
        let _close_guard = self.close_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut pending = self
                .pending_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, entry) in pending.drain() {
                let _ = entry
                    .tx
                    .send(Err("Native Messaging host is closing".to_string()));
            }
        }
        {
            let mut tx_slot = self.chrome_out_tx.lock().unwrap_or_else(|e| e.into_inner());
            *tx_slot = None;
        }
        {
            let mut g = self.guard_state.lock().unwrap_or_else(|e| e.into_inner());
            g.guards.clear();
        }
        let (peer_ids, socket_identity) = {
            let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
            mesh.role = HostRole::Closed;
            if let Some(abort_tx) = mesh.leader_abort_tx.take() {
                let _ = abort_tx.send(());
            }
            mesh.leader_writer = None;
            if let Some(handle) = mesh.accept_task.take() {
                handle.abort();
            }
            let pids: Vec<u64> = mesh.peers.keys().copied().collect();
            (pids, mesh.socket_identity.take())
        };
        for cid in peer_ids {
            self.close_peer(cid, "Native Messaging leader is closing");
        }
        {
            let mut cfg = self
                .pqc_server_cfg
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *cfg = None;
        }
        remove_socket_if_owned(&self.socket_path, socket_identity);
        self.remove_pid_file();
        self.cleanup_finished.store(true, Ordering::Release);
        self.close_notify.notify_waiters();
    }
}

enum BindError {
    AddrInUse(String),
    Other(String),
}

#[derive(PartialEq, Eq)]
enum SocketMode {
    Bind,
    Join,
}

#[derive(Clone)]
struct TabProbeOutcome {
    exists: bool,
    indeterminate: bool,
    reason: Option<String>,
}

/// Fails a peer's pending requests and drops its connection. Callers remove the
/// peer from `mesh` first, inside the critical section that decided to close it,
/// and call this after releasing the lock.
fn finish_closed_peer(mut peer: PeerConnection, reason: &str) {
    for (_, tx) in peer.pending.drain() {
        let _ = tx.send(Err(reason.to_string()));
    }
    if let Some(abort_tx) = peer.abort_tx.take() {
        let _ = abort_tx.send(());
    }
}

/// Removes the peers with these connection ids from the mesh while its lock is held.
fn remove_peers(mesh: &mut MeshState, conn_ids: Vec<u64>) -> Vec<PeerConnection> {
    conn_ids
        .into_iter()
        .filter_map(|cid| mesh.peers.remove(&cid))
        .collect()
}

/// Admits one item of a batch split across profiles only if its longest wait still
/// fits what is left of the batch's budget. An item that does not fit is reported,
/// never started and then abandoned while Chrome may still be running it.
fn admit_batch_item(
    action: &str,
    params: &Map<String, Value>,
    remaining_ms: u64,
    forwarded: bool,
) -> Result<(), String> {
    if fits_remaining_budget(action, params, remaining_ms, forwarded) {
        return Ok(());
    }
    let needed = longest_wait_ms(action, params, forwarded).unwrap_or_default();
    Err(format!(
        "Not started: this item may need {needed} ms but only {remaining_ms} ms of the batch's time budget is left; send it in a new request, or raise the batch's requestTimeoutMs if one is set"
    ))
}

/// A peer's answer to the guarded ownership probe. `None` for anything that is not
/// a well-formed answer, including one that both claims the tab and says it cannot
/// tell: such a peer is not trusted to own the tab.
fn parse_tab_probe(value: &Value) -> Option<TabProbeOutcome> {
    let obj = value.as_object()?;
    let exists = obj.get("exists").and_then(Value::as_bool)?;
    let indeterminate = match obj.get("indeterminate") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    if exists && indeterminate {
        return None;
    }
    let reason = match obj.get("reason") {
        None => None,
        Some(v) => Some(v.as_str()?.to_string()),
    };
    Some(TabProbeOutcome {
        exists,
        indeterminate,
        reason,
    })
}

fn validate_chrome_eval_frame_size(eval_params: &Map<String, Value>) -> Result<(), String> {
    let mut probe = eval_params.clone();
    probe.insert("id".to_string(), Value::from(u64::MAX));
    probe.insert(
        "action".to_string(),
        Value::String("evaluateOnPage".to_string()),
    );
    probe.insert(
        "requestTimeoutMs".to_string(),
        Value::from(crate::chrome_wait::MAX_CHROME_WAIT_MS),
    );
    probe.insert(
        "timeoutMs".to_string(),
        Value::from(crate::chrome_wait::MAX_CHROME_WAIT_MS),
    );
    let body =
        Zeroizing::new(serde_json::to_vec(&Value::Object(probe)).map_err(|e| e.to_string())?);
    if body.len() > MAX_HOST_TO_EXTENSION_BYTES {
        return Err(format!(
            "Native Messaging payload exceeds {MAX_HOST_TO_EXTENSION_BYTES}-byte host-to-extension limit"
        ));
    }
    Ok(())
}

fn spawn_ipc_writer_task<W>(
    mut writer_half: W,
    mut rx: mpsc::Receiver<Value>,
    mut tx_crypto: Option<PqcFrameWriter>,
    backpressure: WriterBackpressure,
) -> tokio::task::JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut backpressured = false;
        loop {
            let payload = tokio::select! {
                biased;
                _ = backpressure.wait() => {
                    backpressured = true;
                    break;
                }
                item = rx.recv() => match item {
                    Some(p) => p,
                    None => break,
                },
            };
            let bytes = match tx_crypto.as_mut() {
                Some(tx) => match tx.encrypt_outgoing_frame_line(&payload) {
                    Ok(line) => Zeroizing::new(line),
                    Err(_) => break,
                },
                None => match serde_json::to_vec(&payload) {
                    Ok(mut v) => {
                        v.push(b'\n');
                        Zeroizing::new(v)
                    }
                    Err(_) => break,
                },
            };
            let write_ok = tokio::select! {
                biased;
                _ = backpressure.wait() => {
                    backpressured = true;
                    break;
                }
                res = writer_half.write_all(&bytes) => res.is_ok(),
            };
            if !write_ok {
                break;
            }
            let flush_ok = tokio::select! {
                biased;
                _ = backpressure.wait() => {
                    backpressured = true;
                    break;
                }
                res = writer_half.flush() => res.is_ok(),
            };
            if !flush_ok {
                break;
            }
        }
        // Skip graceful shutdown on backpressure so the socket FD and crypto keys drop at once.
        if !backpressured {
            let _ = writer_half.shutdown().await;
        }
    })
}

async fn write_plain_json_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    val: &Value,
) -> Result<(), std::io::Error> {
    let mut bytes = serde_json::to_vec(val)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[cfg(unix)]
async fn connect_ipc_stream(socket_path: &Path) -> Result<tokio::net::UnixStream, std::io::Error> {
    tokio::net::UnixStream::connect(socket_path).await
}

#[cfg(windows)]
async fn connect_ipc_stream(
    socket_path: &Path,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, std::io::Error> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(socket_path)
}

pub fn ensure_socket_dir(socket_path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let Some(dir) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Ok(());
        };
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir).map_err(|e| e.to_string())?;
        let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Native Host socket directory must be a real directory: {}",
                dir.display()
            ));
        }
        if meta.uid() != crate::pqc::store::current_uid() {
            return Err(format!(
                "Native Host socket directory is not owned by the current user: {}",
                dir.display()
            ));
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = socket_path;
    Ok(())
}

/// Removes a stale IPC socket only if it is owned by the current user.
pub fn cleanup_stale_socket(socket_path: &Path) {
    #[cfg(unix)]
    {
        match std::fs::symlink_metadata(socket_path) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_socket() || ft.is_file() {
                    let cur = crate::pqc::store::current_uid();
                    if meta.uid() != cur {
                        eprintln!(
                            "Socket at {} is not owned by the current user",
                            socket_path.display()
                        );
                        return;
                    }
                    let _ = std::fs::remove_file(socket_path);
                }
            }
            Err(err) if err.kind() != ErrorKind::NotFound => {
                eprintln!(
                    "Error cleaning up stale socket {}: {err}",
                    socket_path.display()
                );
            }
            Err(_) => {}
        }
    }
    #[cfg(not(unix))]
    let _ = socket_path;
}

#[cfg(unix)]
fn fs_set_socket_permissions(socket_path: &Path) -> Result<(), String> {
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("Native Host IPC permission setup failed: {e}"))
}

#[cfg(unix)]
fn inspect_socket_identity(socket_path: &Path) -> Result<SocketIdentity, String> {
    let meta = std::fs::symlink_metadata(socket_path)
        .map_err(|e| format!("Native Host IPC permission setup failed: {e}"))?;
    if !meta.file_type().is_socket() {
        return Err(
            "Native Host IPC permission setup failed: Native Host IPC path is not a socket"
                .to_string(),
        );
    }
    Ok(SocketIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn remove_socket_if_owned(socket_path: &Path, identity: Option<SocketIdentity>) {
    #[cfg(unix)]
    {
        let Some(id) = identity else {
            return;
        };
        if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
            let ft = meta.file_type();
            if ft.is_symlink() || (!ft.is_socket() && !ft.is_file()) {
                return;
            }
            if meta.dev() != id.dev || meta.ino() != id.ino {
                return;
            }
            let _ = std::fs::remove_file(socket_path);
        }
    }
    #[cfg(not(unix))]
    let _ = (socket_path, identity);
}

async fn prepare_socket_path(socket_path: &Path) -> Result<SocketMode, String> {
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        Ok(SocketMode::Bind)
    }
    #[cfg(unix)]
    {
        let initial = match std::fs::symlink_metadata(socket_path) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(SocketMode::Bind),
            Err(err) => return Err(err.to_string()),
        };
        if initial.file_type().is_symlink() || !initial.file_type().is_socket() {
            return Err(format!(
                "Refusing to replace unexpected Native Host socket path: {}",
                socket_path.display()
            ));
        }
        if initial.uid() != crate::pqc::store::current_uid() {
            return Err(format!(
                "Native Host socket is not owned by the current user: {}",
                socket_path.display()
            ));
        }

        match tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::UnixStream::connect(socket_path),
        )
        .await
        {
            Ok(Ok(_stream)) => Ok(SocketMode::Join),
            Ok(Err(err))
                if err.kind() == ErrorKind::ConnectionRefused
                    || err.kind() == ErrorKind::NotFound =>
            {
                match std::fs::symlink_metadata(socket_path) {
                    Ok(cur) => {
                        if cur.dev() != initial.dev() || cur.ino() != initial.ino() {
                            return Err(format!(
                                "Native Host socket changed during stale-path validation: {}",
                                socket_path.display()
                            ));
                        }
                        if let Err(unlk) = std::fs::remove_file(socket_path) {
                            if unlk.kind() != ErrorKind::NotFound {
                                return Err(unlk.to_string());
                            }
                        }
                    }
                    Err(st) if st.kind() == ErrorKind::NotFound => {}
                    Err(st) => return Err(st.to_string()),
                }
                Ok(SocketMode::Bind)
            }
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!(
                "Native Host socket state is indeterminate: {}",
                socket_path.display()
            )),
        }
    }
}

#[cfg(windows)]
mod windows_pipe {
    use super::*;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    pub fn bind_first_instance(pipe_path: &Path) -> Result<NamedPipeServer, BindError> {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create(pipe_path)
            .map_err(|e| {
                if e.raw_os_error() == Some(5) || e.kind() == ErrorKind::PermissionDenied {
                    BindError::AddrInUse(format!("Native Host IPC listener failed: {e}"))
                } else {
                    BindError::Other(format!("Native Host IPC listener failed: {e}"))
                }
            })
    }

    pub async fn accept_loop(
        host: Arc<HostInner>,
        pipe_path: PathBuf,
        mut current: NamedPipeServer,
        srv_cfg: PqcServerConfig,
    ) {
        loop {
            if current.connect().await.is_err() {
                break;
            }
            let connected = current;
            if let Ok(permit) = host.ipc_conn_semaphore.clone().try_acquire_owned() {
                let host_conn = Arc::clone(&host);
                let cfg_conn = srv_cfg.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    host_conn.serve_ipc_connection(connected, cfg_conn).await;
                });
            } else {
                drop(connected);
            }
            current = match ServerOptions::new().create(&pipe_path) {
                Ok(next) => next,
                Err(_) => break,
            };
        }
    }
}

pub(crate) fn is_valid_profile_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

pub fn extract_extension_id_from_argv(argv: &[String]) -> Option<String> {
    for arg in argv {
        if let Some(rest) = arg.strip_prefix("chrome-extension://") {
            let trimmed = rest.trim_end_matches('/');
            if trimmed.len() == 32
                && trimmed
                    .bytes()
                    .all(|b| matches!(b.to_ascii_lowercase(), b'a'..=b'p'))
            {
                return Some(trimmed.to_ascii_lowercase());
            }
        }
    }
    None
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_unknown_action_error(msg: &str) -> bool {
    msg.to_ascii_lowercase().contains("unknown action")
}

fn extract_positive_int(val: Option<&Value>) -> Option<u64> {
    val.and_then(crate::chrome_wait::json_safe_u64)
        .filter(|&n| n > 0)
}

fn extract_tab_id(params: &Map<String, Value>) -> Option<i64> {
    let raw = params.get("tabId").or_else(|| params.get("targetTabId"))?;
    match crate::chrome_wait::json_safe_u64(raw) {
        Some(n) if n > 0 && n <= i64::MAX as u64 => Some(n as i64),
        _ => Some(-1),
    }
}

fn strip_profile_routing_param(params: &Map<String, Value>) -> Map<String, Value> {
    if !params.contains_key("profileId") {
        return params.clone();
    }
    let mut cleaned = params.clone();
    cleaned.remove("profileId");
    cleaned
}

fn annotate_tab_result(action: &str, result: Value, profile_id: &str) -> Value {
    if action == "queryTabs" {
        if let Value::Array(arr) = result {
            return Value::Array(
                arr.into_iter()
                    .map(|item| match item {
                        Value::Object(mut obj) => {
                            obj.entry("profileId".to_string())
                                .or_insert_with(|| Value::String(profile_id.to_string()));
                            Value::Object(obj)
                        }
                        other => other,
                    })
                    .collect(),
            );
        }
        return result;
    }

    if action == "createTab" || action == "createWindow" {
        if let Value::Object(mut obj) = result {
            if let Some(Value::Array(tabs)) = obj.get("tabs").cloned() {
                obj.entry("profileId".to_string())
                    .or_insert_with(|| Value::String(profile_id.to_string()));
                let mapped: Vec<Value> = tabs
                    .into_iter()
                    .map(|tab| match tab {
                        Value::Object(mut t) => {
                            t.entry("profileId".to_string())
                                .or_insert_with(|| Value::String(profile_id.to_string()));
                            Value::Object(t)
                        }
                        other => other,
                    })
                    .collect();
                obj.insert("tabs".to_string(), Value::Array(mapped));
                return Value::Object(obj);
            }
            let has_id = obj.get("id").is_some_and(Value::is_number)
                || obj.get("tabId").is_some_and(Value::is_number);
            if has_id {
                obj.entry("profileId".to_string())
                    .or_insert_with(|| Value::String(profile_id.to_string()));
                return Value::Object(obj);
            }
            return Value::Object(obj);
        }
    }
    result
}

fn annotate_batch_result(batch_result: Value, profile_id: &str) -> Value {
    let Value::Object(mut obj) = batch_result else {
        return batch_result;
    };
    if let Some(Value::Array(results)) = obj.get_mut("results") {
        for entry in results.iter_mut() {
            if let Some(entry_obj) = entry.as_object_mut() {
                let act = entry_obj
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(res) = entry_obj.remove("result") {
                    entry_obj.insert(
                        "result".to_string(),
                        annotate_tab_result(&act, res, profile_id),
                    );
                }
            }
        }
    }
    Value::Object(obj)
}

fn batch_items_of<'a>(action: &str, params: &'a Map<String, Value>) -> Result<&'a [Value], String> {
    let has_actions = params.contains_key("actions");
    let has_commands = params.contains_key("commands");
    if action != "batch" {
        if has_actions || has_commands {
            return Err("Only a batch can carry actions or commands".to_string());
        }
        return Ok(&[]);
    }
    if !has_actions && !has_commands {
        return Err("Batch payload must include an actions array".to_string());
    }
    if has_actions && has_commands {
        return Err("Batch payload must use either actions or commands, not both".to_string());
    }
    let items_val = if has_actions {
        params.get("actions")
    } else {
        params.get("commands")
    };
    items_val
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| "Batch payload must include an actions array".to_string())
}

fn json_typeof(val: Option<&Value>) -> &'static str {
    match val {
        None => "undefined",
        Some(Value::Null) => "object",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "object",
        Some(Value::Object(_)) => "object",
    }
}

/// Runs the native host until stdin closes or `SIGINT`/`SIGTERM` is received.
pub async fn run_native_host_cli(argv: &[String]) -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();

        let handle = start_native_host(None, None, argv);
        let ready_res = tokio::select! {
            res = handle.ready() => Some(res),
            _ = handle.wait_until_closed() => None,
            _ = async {
                if let Some(ref mut s) = sigint { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {
                handle.close();
                return 0;
            }
            _ = async {
                if let Some(ref mut s) = sigterm { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {
                handle.close();
                return 0;
            }
        };
        match ready_res {
            Some(Err(err)) => {
                eprintln!("Native Messaging host startup failed: {err}");
                handle.close();
                return 1;
            }
            None => {
                handle.close();
                return 0;
            }
            Some(Ok(())) => {}
        }

        tokio::select! {
            _ = handle.wait_until_closed() => {}
            _ = async {
                if let Some(ref mut s) = sigint { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {
                handle.close();
            }
            _ = async {
                if let Some(ref mut s) = sigterm { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {
                handle.close();
            }
        }
    }

    #[cfg(not(unix))]
    {
        let handle = start_native_host(None, None, argv);
        let ready_res = tokio::select! {
            res = handle.ready() => Some(res),
            _ = handle.wait_until_closed() => None,
            _ = tokio::signal::ctrl_c() => {
                handle.close();
                return 0;
            }
        };
        match ready_res {
            Some(Err(err)) => {
                eprintln!("Native Messaging host startup failed: {err}");
                handle.close();
                return 1;
            }
            None => {
                handle.close();
                return 0;
            }
            Some(Ok(())) => {}
        }

        tokio::select! {
            _ = handle.wait_until_closed() => {}
            _ = tokio::signal::ctrl_c() => {
                handle.close();
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_frame(r: &mut tokio::io::DuplexStream) -> Option<Value> {
        let mut len_buf = [0u8; 4];
        r.read_exact(&mut len_buf).await.ok()?;
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await.ok()?;
        serde_json::from_slice(&body).ok()
    }

    async fn write_frame(w: &mut tokio::io::DuplexStream, msg: &Value) {
        let body = serde_json::to_vec(msg).unwrap();
        let len = (body.len() as u32).to_le_bytes();
        w.write_all(&len).await.unwrap();
        w.write_all(&body).await.unwrap();
        w.flush().await.unwrap();
    }

    #[tokio::test]
    async fn extraction_lock_guard_quarantines_only_when_dropped_after_admission() {
        let tmp = tempfile::TempDir::new().unwrap();
        let sock = tmp.path().join("drop-guard.sock");
        let empty_pqc = tmp.path().join("no-pqc");

        // Case 1: dropped during admission (before evaluateOnPage) -> lock cleared, NOT quarantined.
        {
            let (host_in, _chrome_in_tx) = tokio::io::duplex(64 * 1024);
            let (mut chrome_out_rx, host_out) = tokio::io::duplex(64 * 1024);
            let handle = start_native_host_with_stdio(
                Some(sock.clone()),
                Some(empty_pqc.clone()),
                &[],
                host_in,
                host_out,
            );
            let inner = Arc::clone(&handle.inner);
            let (seen_tx, seen_rx) = oneshot::channel();
            let reader = tokio::spawn(async move {
                if let Some(msg) = read_frame(&mut chrome_out_rx).await {
                    assert_eq!(msg["action"], "preflightSecretTarget");
                    let _ = seen_tx.send(());
                }
            });
            let params: Map<String, Value> = serde_json::from_value(json!({
                "tabId": 10,
                "selector": "#s"
            }))
            .unwrap();
            let task = tokio::spawn(async move { inner.extract_secret_guarded(&params).await });
            seen_rx.await.unwrap();
            task.abort();
            let _ = task.await;
            let snap = handle.liveness_snapshot();
            assert_eq!(snap["sensitiveExtractionInProgress"], json!(false));
            assert_eq!(snap["browserOutputQuarantined"], json!(false));
            reader.abort();
            handle.close();
        }

        // Case 2: dropped after admission (during evaluateOnPage) -> lock cleared AND quarantined.
        {
            let (host_in, mut chrome_in_tx) = tokio::io::duplex(64 * 1024);
            let (mut chrome_out_rx, host_out) = tokio::io::duplex(64 * 1024);
            let handle =
                start_native_host_with_stdio(Some(sock), Some(empty_pqc), &[], host_in, host_out);
            let inner = Arc::clone(&handle.inner);
            let (eval_tx, eval_rx) = oneshot::channel();
            let reader = tokio::spawn(async move {
                let mut eval_tx = Some(eval_tx);
                while let Some(msg) = read_frame(&mut chrome_out_rx).await {
                    match msg["action"].as_str().unwrap_or("") {
                        "preflightSecretTarget" => {
                            write_frame(
                                &mut chrome_in_tx,
                                &json!({ "id": msg["id"], "result": { "tabId": msg["targetTabId"] } }),
                            )
                            .await;
                        }
                        "evaluateOnPage" => {
                            if let Some(tx) = eval_tx.take() {
                                let _ = tx.send(());
                            }
                        }
                        _ => {}
                    }
                }
            });
            let params: Map<String, Value> = serde_json::from_value(json!({
                "tabId": 10,
                "selector": "#s"
            }))
            .unwrap();
            let task = tokio::spawn(async move { inner.extract_secret_guarded(&params).await });
            eval_rx.await.unwrap();
            task.abort();
            let _ = task.await;
            let snap = handle.liveness_snapshot();
            assert_eq!(snap["sensitiveExtractionInProgress"], json!(false));
            assert_eq!(snap["browserOutputQuarantined"], json!(true));
            reader.abort();
            handle.close();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn join_leader_refuses_insecure_unix_socket_before_connecting() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let sock = tmp.path().join("loose-leader.sock");
        let _listener = tokio::net::UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o644)).unwrap();

        let empty_pqc = tmp.path().join("no-pqc");
        let (host_in, _chrome_in_tx) = tokio::io::duplex(4096);
        let (_chrome_out_rx, host_out) = tokio::io::duplex(4096);
        let handle = start_native_host_with_stdio(
            Some(sock.clone()),
            Some(empty_pqc),
            &[],
            host_in,
            host_out,
        );
        let err = handle.inner.join_leader().await.unwrap_err();
        assert!(
            err.contains("insecure permissions") || err.contains("refused IPC socket"),
            "join_leader must refuse loose-mode socket before connecting, got: {err}"
        );
        handle.close();
    }
}
