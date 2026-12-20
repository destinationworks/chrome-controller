//! Hardened loopback HTTP + WebSocket relay server (fallback when Native Messaging IPC is unavailable).

use crate::chrome_wait::{
    chrome_wait_ms, chrome_work_ms, DEFAULT_CHROME_WAIT_MS, MAX_CHROME_WAIT_MS,
};
use crate::constants::{
    is_allowed_batch_action, is_allowed_batch_cdp_method, is_disallowed_top_level_cdp_method,
};
use crate::discovery::{
    current_iso8601_utc, generate_relay_api_key, normalize_instance_name, remove_discovery,
    validate_relay_api_key, write_discovery, DiscoveryInfo,
};
use crate::paths::default_discovery_dir;
use crate::pqc::primitives::constant_time_equal;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;
pub const DEFAULT_TIMEOUT_MS: u64 = DEFAULT_CHROME_WAIT_MS;
pub const DEFAULT_MAX_BATCH_ACTIONS: usize = 50;
const MAX_CONFIGURED_BODY_BYTES: usize = 100 * 1024 * 1024;
const MAX_REQUEST_TIMEOUT_MS: u64 = MAX_CHROME_WAIT_MS;
const MAX_CONFIGURED_BATCH_ACTIONS: usize = 1000;
const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Relay server configuration mirroring env vars & programmatic options.
#[derive(Debug, Clone)]
pub struct RelayServerConfig {
    pub ws_port: u16,
    pub http_port: u16,
    pub api_key: Option<String>,
    pub max_body_bytes: Option<usize>,
    pub default_timeout_ms: Option<u64>,
    pub max_batch_actions: Option<usize>,
    pub instance: Option<String>,
    pub write_discovery_file: bool,
}

impl Default for RelayServerConfig {
    fn default() -> Self {
        Self {
            ws_port: 0,
            http_port: 0,
            api_key: None,
            max_body_bytes: None,
            default_timeout_ms: None,
            max_batch_actions: None,
            instance: None,
            write_discovery_file: true,
        }
    }
}

struct PendingRequest {
    conn_id: u64,
    tx: oneshot::Sender<Result<Value, String>>,
}

struct RelayState {
    http_port: u16,
    ws_port: u16,
    api_key: String,
    instance: String,
    started_at: Instant,
    max_body_bytes: usize,
    default_timeout_ms: u64,
    max_batch_actions: usize,
    active_ws: Mutex<Option<ActiveExtensionConn>>,
    ws_conn_seq: AtomicU64,
    pending_requests: Mutex<HashMap<u64, PendingRequest>>,
    request_id_counter: AtomicU64,
    published_discovery: Mutex<Option<DiscoveryInfo>>,
    closed: AtomicBool,
    shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone)]
struct ActiveExtensionConn {
    conn_id: u64,
    tx: mpsc::UnboundedSender<WsMessage>,
}

/// Handle to a running HTTP + WebSocket relay server.
pub struct RelayServerHandle {
    pub http_port: u16,
    pub ws_port: u16,
    pub api_key: String,
    pub instance: String,
    state: Arc<RelayState>,
    http_task: Mutex<Option<JoinHandle<()>>>,
    ws_task: Mutex<Option<JoinHandle<()>>>,
}

impl RelayServerHandle {
    pub fn is_extension_ready(&self) -> bool {
        self.state
            .active_ws
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn close(&self) {
        if self.state.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.state.shutdown_tx.send(true);
        let disc = {
            self.state
                .published_discovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };
        if let Some(d) = disc {
            remove_discovery(&self.state.instance, Some(&d));
        }
        {
            let mut active = self
                .state
                .active_ws
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(conn) = active.take() {
                let _ = conn.tx.send(WsMessage::Close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "Server closed".into(),
                })));
            }
        }
        {
            let mut pending = self
                .state
                .pending_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (_, req) in pending.drain() {
                let _ = req.tx.send(Err("Server closed".to_string()));
            }
        }
        if let Some(h) = self
            .http_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
        if let Some(h) = self
            .ws_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
    }
}

impl Drop for RelayServerHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_env_u64(name: &str, default: u64, label: &str, min: u64, max: u64) -> Result<u64, String> {
    let val = match non_empty_env(name) {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("{label} must be an integer from {min} to {max}"))?,
        None => default,
    };
    if val < min || val > max {
        return Err(format!("{label} must be an integer from {min} to {max}"));
    }
    Ok(val)
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn is_loopback_hostname(hostname: &str) -> bool {
    matches!(
        hostname.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]" | "::1"
    )
}

pub fn has_allowed_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    let Ok(u) = Url::parse(&format!("http://{h}")) else {
        return false;
    };
    u.username().is_empty()
        && u.password().is_none()
        && u.path() == "/"
        && u.query().is_none()
        && u.fragment().is_none()
        && u.host_str().is_some_and(is_loopback_hostname)
}

pub fn has_allowed_origin(origin: Option<&str>) -> bool {
    let Some(orig) = origin else {
        return true;
    };
    let Ok(parsed) = Url::parse(orig) else {
        return false;
    };
    if parsed.scheme() == "chrome-extension" {
        return parsed
            .host_str()
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p')));
    }
    (parsed.scheme() == "http" || parsed.scheme() == "https")
        && parsed.host_str().is_some_and(is_loopback_hostname)
}

fn secure_string_equal(provided: Option<&str>, expected: &str) -> bool {
    provided.is_some_and(|p| constant_time_equal(p.as_bytes(), expected.as_bytes()))
}

fn bounded_usize(val: usize, label: &str, min: usize, max: usize) -> Result<usize, String> {
    if val < min || val > max {
        return Err(format!("{label} must be an integer from {min} to {max}"));
    }
    Ok(val)
}

fn bounded_u64(val: u64, label: &str, min: u64, max: u64) -> Result<u64, String> {
    if val < min || val > max {
        return Err(format!("{label} must be an integer from {min} to {max}"));
    }
    Ok(val)
}

/// Binds and starts the HTTP + WebSocket relay server on `127.0.0.1`.
pub async fn start_relay_server(config: RelayServerConfig) -> Result<RelayServerHandle, String> {
    let raw_key = config
        .api_key
        .or_else(|| non_empty_env("API_KEY"))
        .map(Ok)
        .unwrap_or_else(generate_relay_api_key)?;
    let api_key = validate_relay_api_key(&raw_key)?;

    let max_body_bytes = bounded_usize(
        match config.max_body_bytes {
            Some(v) => v,
            None => parse_env_u64(
                "MAX_BODY_BYTES",
                DEFAULT_MAX_BODY_BYTES as u64,
                "Maximum request body size",
                1,
                MAX_CONFIGURED_BODY_BYTES as u64,
            )? as usize,
        },
        "Maximum request body size",
        1,
        MAX_CONFIGURED_BODY_BYTES,
    )?;

    let default_timeout_ms = bounded_u64(
        match config.default_timeout_ms {
            Some(v) => v,
            None => parse_env_u64(
                "REQUEST_TIMEOUT_MS",
                DEFAULT_TIMEOUT_MS,
                "Default request timeout",
                1,
                MAX_REQUEST_TIMEOUT_MS,
            )?,
        },
        "Default request timeout",
        1,
        MAX_REQUEST_TIMEOUT_MS,
    )?;

    let max_batch_actions = bounded_usize(
        match config.max_batch_actions {
            Some(v) => v,
            None => parse_env_u64(
                "MAX_BATCH_ACTIONS",
                DEFAULT_MAX_BATCH_ACTIONS as u64,
                "Maximum batch action count",
                1,
                MAX_CONFIGURED_BATCH_ACTIONS as u64,
            )? as usize,
        },
        "Maximum batch action count",
        1,
        MAX_CONFIGURED_BATCH_ACTIONS,
    )?;

    let instance_raw = config
        .instance
        .or_else(|| non_empty_env("CHROME_CONTROLLER_INSTANCE"))
        .unwrap_or_else(|| "default".to_string());
    let instance = normalize_instance_name(&instance_raw)?;

    let ws_port_hint = config.ws_port;
    let http_port_hint = config.http_port;

    let ws_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], ws_port_hint)))
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("Chrome Controller WebSocket port {ws_port_hint} is already in use")
            } else {
                format!("Chrome Controller WebSocket listener failed ({})", e.kind())
            }
        })?;
    let actual_ws_port = ws_listener.local_addr().map_err(|e| e.to_string())?.port();

    let http_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], http_port_hint)))
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("Chrome Controller HTTP port {http_port_hint} is already in use")
            } else {
                format!("Chrome Controller HTTP listener failed ({})", e.kind())
            }
        })?;
    let actual_http_port = http_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();

    let published = if config.write_discovery_file {
        let info = DiscoveryInfo {
            http_port: actual_http_port,
            ws_port: actual_ws_port,
            api_key: api_key.clone(),
            pid: std::process::id(),
            started_at: current_iso8601_utc(),
        };
        if let Err(err) = write_discovery(&instance, info.clone()) {
            return Err(format!(
                "Chrome Controller discovery publication failed ({err})"
            ));
        }
        Some(info)
    } else {
        None
    };

    let (shutdown_tx, _) = watch::channel(false);
    let state = Arc::new(RelayState {
        http_port: actual_http_port,
        ws_port: actual_ws_port,
        api_key: api_key.clone(),
        instance: instance.clone(),
        started_at: Instant::now(),
        max_body_bytes,
        default_timeout_ms,
        max_batch_actions,
        active_ws: Mutex::new(None),
        ws_conn_seq: AtomicU64::new(1),
        pending_requests: Mutex::new(HashMap::new()),
        request_id_counter: AtomicU64::new(1),
        published_discovery: Mutex::new(published),
        closed: AtomicBool::new(false),
        shutdown_tx,
    });

    println!("[{instance}] HTTP API  -> http://127.0.0.1:{actual_http_port}");
    println!("[{instance}] WebSocket -> ws://127.0.0.1:{actual_ws_port}");
    println!("[{instance}] Health    -> curl http://127.0.0.1:{actual_http_port}/health");
    if config.write_discovery_file {
        println!(
            "[{instance}] Discovery -> {}/{instance}.json",
            default_discovery_dir().display()
        );
    }

    let ws_state = Arc::clone(&state);
    let ws_task = tokio::spawn(async move {
        let mut shutdown_rx = ws_state.shutdown_tx.subscribe();
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = ws_listener.accept() => {
                    let Ok((stream, peer_addr)) = accept_res else {
                        break;
                    };
                    if ws_state.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let st = Arc::clone(&ws_state);
                    let mut conn_shutdown = ws_state.shutdown_tx.subscribe();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = async {
                                while !*conn_shutdown.borrow() {
                                    if conn_shutdown.changed().await.is_err() {
                                        break;
                                    }
                                }
                            } => {}
                            _ = handle_ws_connection(st, stream, peer_addr) => {}
                        }
                    });
                }
            }
        }
    });

    let http_state = Arc::clone(&state);
    let http_task = tokio::spawn(async move {
        let mut shutdown_rx = http_state.shutdown_tx.subscribe();
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = http_listener.accept() => {
                    let Ok((stream, peer_addr)) = accept_res else {
                        break;
                    };
                    if http_state.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let st = Arc::clone(&http_state);
                    let mut conn_shutdown = http_state.shutdown_tx.subscribe();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req| {
                            let s = Arc::clone(&st);
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    handle_http_request(s, req, peer_addr).await,
                                )
                            }
                        });
                        let conn = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(HTTP_HEADER_READ_TIMEOUT)
                            .serve_connection(io, svc);
                        tokio::select! {
                            _ = async {
                                while !*conn_shutdown.borrow() {
                                    if conn_shutdown.changed().await.is_err() {
                                        break;
                                    }
                                }
                            } => {}
                            _ = conn => {}
                        }
                    });
                }
            }
        }
    });

    Ok(RelayServerHandle {
        http_port: actual_http_port,
        ws_port: actual_ws_port,
        api_key,
        instance,
        state,
        http_task: Mutex::new(Some(http_task)),
        ws_task: Mutex::new(Some(ws_task)),
    })
}

fn fail_pending_for_conn(state: &RelayState, conn_id: u64, message: &str) {
    let mut to_fail = Vec::new();
    {
        let mut pending = state
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let stale_ids: Vec<u64> = pending
            .iter()
            .filter_map(|(&id, req)| (req.conn_id == conn_id).then_some(id))
            .collect();
        for id in stale_ids {
            if let Some(req) = pending.remove(&id) {
                to_fail.push(req.tx);
            }
        }
    }
    for tx in to_fail {
        let _ = tx.send(Err(message.to_string()));
    }
}

async fn handle_ws_connection(state: Arc<RelayState>, stream: TcpStream, peer_addr: SocketAddr) {
    if state.closed.load(Ordering::Acquire) {
        return;
    }
    if !is_loopback_ip(peer_addr.ip()) {
        eprintln!("Rejected non-loopback WebSocket connection from {peer_addr}");
        return;
    }

    let reject_reason: Arc<Mutex<Option<&'static str>>> = Arc::new(Mutex::new(None));
    let reason_cb = Arc::clone(&reject_reason);
    let expected_key = state.api_key.clone();

    #[allow(clippy::result_large_err)]
    let ws_res = tokio_tungstenite::accept_hdr_async(
        stream,
        move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
              resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            let host = req.headers().get(HOST).and_then(|v| v.to_str().ok());
            let origin = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok());
            if !has_allowed_host(host) || !has_allowed_origin(origin) {
                *reason_cb.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some("Forbidden: Invalid Host or Origin");
                return Ok(resp);
            }
            let path_and_query = req
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/");
            let key_param = Url::parse(&format!("http://127.0.0.1{path_and_query}"))
                .ok()
                .and_then(|u| {
                    u.query_pairs()
                        .find(|(k, _)| k == "key")
                        .map(|(_, v)| v.into_owned())
                });
            let bearer = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(strip_bearer);
            let provided = key_param.as_deref().or(bearer);
            if !secure_string_equal(provided, &expected_key) {
                *reason_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some("Invalid API key");
            }
            Ok(resp)
        },
    )
    .await;

    let Ok(ws) = ws_res else {
        return;
    };

    let rejected_reason = *reject_reason.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(reason) = rejected_reason {
        eprintln!("Rejected WebSocket connection: {reason}");
        let (mut sink, _stream) = ws.split();
        let _ = sink
            .send(WsMessage::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: reason.into(),
            })))
            .await;
        return;
    }

    if state.closed.load(Ordering::Acquire) {
        return;
    }
    println!("Chrome extension connected!");
    let (mut sink, mut ws_stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<WsMessage>();
    let conn_id = state.ws_conn_seq.fetch_add(1, Ordering::Relaxed);

    let prev = {
        let mut active = state.active_ws.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed.load(Ordering::Acquire) {
            return;
        }
        active.replace(ActiveExtensionConn {
            conn_id,
            tx: tx.clone(),
        })
    };
    if let Some(old) = prev {
        fail_pending_for_conn(
            &state,
            old.conn_id,
            "Extension disconnected: replaced by a newer connection",
        );
        let _ = old.tx.send(WsMessage::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "Replaced by a newer extension connection".into(),
        })));
    }

    let write_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let is_close = matches!(msg, WsMessage::Close(_));
            if sink.send(msg).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
    });

    while let Some(item) = ws_stream.next().await {
        let Ok(msg) = item else {
            break;
        };
        let text = match msg {
            WsMessage::Text(t) => t.to_string(),
            WsMessage::Binary(b) => match String::from_utf8(b.to_vec()) {
                Ok(s) => s,
                Err(_) => {
                    eprintln!("Rejected invalid UTF-8 binary WebSocket frame from extension");
                    continue;
                }
            },
            WsMessage::Ping(p) => {
                let _ = tx.send(WsMessage::Pong(p));
                continue;
            }
            WsMessage::Close(_) => break,
            _ => continue,
        };

        let Ok(mut parsed) = serde_json::from_str::<Value>(&text) else {
            eprintln!("Error parsing response from extension");
            continue;
        };
        let Some(obj) = parsed.as_object_mut() else {
            continue;
        };
        if let Some(id) = obj.get("id").and_then(Value::as_u64) {
            let tx_waiter = {
                let mut pending = state
                    .pending_requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if pending.get(&id).is_some_and(|req| req.conn_id == conn_id) {
                    pending.remove(&id).map(|req| req.tx)
                } else {
                    None
                }
            };
            if let Some(waiter) = tx_waiter {
                if let Some(err) = obj.get("error").filter(|v| {
                    !v.is_null()
                        && **v != Value::Bool(false)
                        && !matches!(v, Value::String(s) if s.is_empty())
                }) {
                    let msg_str = err
                        .as_str()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| err.to_string());
                    let _ = waiter.send(Err(msg_str));
                } else {
                    let res = obj.remove("result").unwrap_or(Value::Null);
                    let _ = waiter.send(Ok(res));
                }
            }
        } else if obj.get("event").and_then(Value::as_str) != Some("ping") {
            println!("Received from extension: {}", Value::Object(obj.clone()));
        }
    }

    {
        let mut active = state.active_ws.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_ref().is_some_and(|c| c.conn_id == conn_id) {
            *active = None;
        }
    }
    fail_pending_for_conn(&state, conn_id, "Extension disconnected");
    write_task.abort();
}

async fn handle_http_request(
    state: Arc<RelayState>,
    req: Request<Incoming>,
    peer_addr: SocketAddr,
) -> Response<http_body_util::Full<Bytes>> {
    if state.closed.load(Ordering::Acquire) {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "success": false, "error": "Server closed" }),
        );
    }
    if !is_loopback_ip(peer_addr.ip()) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "success": false, "error": "Forbidden: Non-loopback connection rejected" }),
        );
    }

    let host = req.headers().get(HOST).and_then(|v| v.to_str().ok());
    let origin = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok());
    if !has_allowed_host(host) || !has_allowed_origin(origin) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "success": false, "error": "Forbidden: Invalid Host or Origin" }),
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET && path == "/health" {
        let ext_ready = state
            .active_ws
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let pending = state
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        return json_response(
            StatusCode::OK,
            &json!({
                "success": true,
                "extensionConnected": ext_ready,
                "pendingRequests": pending,
                "wsPort": state.ws_port,
                "httpPort": state.http_port,
                "instance": state.instance,
                "uptimeSeconds": state.started_at.elapsed().as_secs(),
            }),
        );
    }

    if method != Method::POST {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "success": false, "error": "Not found" }),
        );
    }

    let header_key = req.headers().get("x-api-key").and_then(|v| v.to_str().ok());
    let bearer = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(strip_bearer);
    if !secure_string_equal(header_key.or(bearer), &state.api_key) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "success": false, "error": "Unauthorized: Invalid or missing API key" }),
        );
    }

    let limited = Limited::new(req.into_body(), state.max_body_bytes);
    let body_bytes = match limited.collect().await {
        Ok(c) => c.to_bytes(),
        Err(err) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "success": false, "error": format!("Request body exceeds {} bytes", state.max_body_bytes) }),
                );
            }
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "success": false, "error": "Failed reading request body" }),
            );
        }
    };

    let command: Map<String, Value> = if body_bytes.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(Value::Object(m)) => m,
            Ok(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "success": false, "error": "Payload must be a JSON object" }),
                );
            }
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "success": false, "error": "Invalid JSON payload" }),
                );
            }
        }
    };

    if crate::tool_helpers::is_native_only_request("", &command) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "success": false, "error": "Guarded and host-local actions are never accepted over the HTTP relay" }),
        );
    }

    match batch_items_of(&command) {
        Err(msg) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "success": false, "error": msg }),
            );
        }
        Ok(Some(items)) => {
            let mode = if command.get("mode").and_then(Value::as_str) == Some("sequential") {
                "sequential"
            } else {
                "parallel"
            };
            let stop_on_error = command.get("stopOnError").and_then(Value::as_bool) != Some(false);
            match run_batch(&state, items, mode, stop_on_error).await {
                Ok(batch_res) => {
                    let ok = batch_res.get("success").and_then(Value::as_bool) == Some(true);
                    let status = if ok {
                        StatusCode::OK
                    } else {
                        StatusCode::MULTI_STATUS
                    };
                    return json_response(status, &batch_res);
                }
                Err(msg) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "success": false, "error": msg }),
                    );
                }
            }
        }
        Ok(None) => {}
    }

    let Some(action) = command
        .get("action")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "success": false, "error": "Missing action in payload" }),
        );
    };
    if crate::tool_helpers::is_native_only_request(action, &command) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "success": false, "error": "Guarded and host-local actions are never accepted over the HTTP relay" }),
        );
    }
    let mut params = command.clone();
    params.remove("action");
    let cleaned = crate::guarded::strip_internal_sensitive_params(&params);
    if action == "sendCommand" {
        let Some(method) = cleaned
            .get("method")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "success": false, "error": "sendCommand requires a non-empty string method" }),
            );
        };
        if is_disallowed_top_level_cdp_method(method) {
            return json_response(
                StatusCode::FORBIDDEN,
                &json!({ "success": false, "error": format!("CDP method \"{method}\" is blocked over the HTTP relay") }),
            );
        }
    }
    match send_to_extension(&state, action, &cleaned).await {
        Ok(result) => json_response(
            StatusCode::OK,
            &json!({ "success": true, "result": result }),
        ),
        Err(err) => {
            let status = if err.contains("No Chrome extension") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            };
            json_response(status, &json!({ "success": false, "error": err }))
        }
    }
}

async fn send_to_extension(
    state: &RelayState,
    action: &str,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let (conn_id, tx_ws) = {
        state
            .active_ws
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| (c.conn_id, c.tx.clone()))
    }
    .ok_or_else(|| "No Chrome extension is currently connected.".to_string())?;

    let has_explicit_wait = params.get("requestTimeoutMs").is_some_and(|v| !v.is_null())
        || (action != "getConsoleLogs" && params.contains_key("timeoutMs"));
    let timeout_ms = if has_explicit_wait
        || action == "getConsoleLogs"
        || action == "captureVideo"
        || action == "batch"
        || chrome_work_ms(action, params) > 0.0
    {
        chrome_wait_ms(action, params)?
    } else {
        state.default_timeout_ms
    };

    let id = state.request_id_counter.fetch_add(1, Ordering::Relaxed);
    let mut payload = params.clone();
    payload.insert("id".to_string(), Value::from(id));
    payload.insert("action".to_string(), Value::String(action.to_string()));
    let encoded = serde_json::to_string(&Value::Object(payload)).map_err(|e| e.to_string())?;

    let (wait_tx, wait_rx) = oneshot::channel();
    {
        state
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                PendingRequest {
                    conn_id,
                    tx: wait_tx,
                },
            );
    }

    if tx_ws.send(WsMessage::Text(encoded.into())).is_err() {
        state
            .pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        return Err("No Chrome extension is currently connected.".to_string());
    }

    match tokio::time::timeout(Duration::from_millis(timeout_ms), wait_rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err("Extension disconnected".to_string()),
        Err(_) => {
            state
                .pending_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            Err(format!("Request timed out after {timeout_ms} ms"))
        }
    }
}

async fn run_batch(
    state: &Arc<RelayState>,
    items: &[Value],
    mode: &str,
    stop_on_error: bool,
) -> Result<Value, String> {
    if items.is_empty() {
        return Err("Batch actions array cannot be empty".to_string());
    }
    if items.len() > state.max_batch_actions {
        return Err(format!(
            "Batch cannot contain more than {} actions",
            state.max_batch_actions
        ));
    }

    let mut normalized = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("Batch item {idx} must be an object"));
        };
        let Some(action) = obj.get("action").and_then(Value::as_str) else {
            return Err(format!("Batch item {idx} is missing action"));
        };
        if action.is_empty() {
            return Err(format!("Batch item {idx} is missing action"));
        }
        if action == "batch" || obj.contains_key("actions") || obj.contains_key("commands") {
            return Err(format!("Batch item {idx} cannot be a nested batch"));
        }
        if !is_allowed_batch_action(action) {
            return Err(format!(
                "Batch item {idx} specifies disallowed action \"{action}\""
            ));
        }
        if action == "sendCommand" {
            let method_ok = obj
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(is_allowed_batch_cdp_method);
            if !method_ok {
                let method = obj
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| "<invalid>".to_string());
                return Err(format!(
                    "Batch item {idx} sends CDP method \"{method}\", which batches do not allow"
                ));
            }
        }
        let mut params = crate::guarded::strip_internal_sensitive_params(obj);
        params.remove("action");
        normalized.push((action.to_string(), params));
    }

    if mode == "sequential" {
        let mut results = Vec::new();
        let mut all_ok = true;
        for (idx, (action, params)) in normalized.into_iter().enumerate() {
            match send_to_extension(state, &action, &params).await {
                Ok(res) => results.push(json!({
                    "index": idx,
                    "action": action,
                    "success": true,
                    "result": res,
                })),
                Err(err) => {
                    all_ok = false;
                    results.push(json!({
                        "index": idx,
                        "action": action,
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

    let results = futures_util::future::join_all(normalized.into_iter().enumerate().map(
        |(idx, (action, params))| {
            let st = Arc::clone(state);
            async move {
                match send_to_extension(&st, &action, &params).await {
                    Ok(res) => json!({
                        "index": idx,
                        "action": action,
                        "success": true,
                        "result": res,
                    }),
                    Err(err) => json!({
                        "index": idx,
                        "action": action,
                        "success": false,
                        "error": err,
                    }),
                }
            }
        },
    ))
    .await;
    let all_ok = results
        .iter()
        .all(|r| r.get("success").and_then(Value::as_bool) == Some(true));
    Ok(json!({ "mode": mode, "results": results, "success": all_ok }))
}

fn batch_items_of(command: &Map<String, Value>) -> Result<Option<&[Value]>, String> {
    let has_actions = command.contains_key("actions");
    let has_commands = command.contains_key("commands");
    if let Some(action) = command.get("action") {
        if action.as_str() != Some("batch") {
            if has_actions || has_commands {
                return Err("Only a batch can carry actions or commands".to_string());
            }
            return Ok(None);
        }
    }
    if !has_actions && !has_commands {
        if command.get("action").and_then(Value::as_str) == Some("batch") {
            return Err("Batch payload must include an actions array".to_string());
        }
        return Ok(None);
    }
    if has_actions && has_commands {
        return Err("Batch payload must use either actions or commands, not both".to_string());
    }
    let val = if has_actions {
        command.get("actions")
    } else {
        command.get("commands")
    };
    val.and_then(Value::as_array)
        .map(|v| Some(v.as_slice()))
        .ok_or_else(|| "Batch payload must include an actions array".to_string())
}

fn strip_bearer(header: &str) -> &str {
    if header.len() > 7
        && header[..6].eq_ignore_ascii_case("bearer")
        && header.as_bytes()[6].is_ascii_whitespace()
    {
        return header[6..].trim_start();
    }
    header
}

fn json_response(status: StatusCode, body: &Value) -> Response<http_body_util::Full<Bytes>> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(http_body_util::Full::new(Bytes::from(payload)))
        .expect("valid HTTP response")
}

/// Runs the standalone relay server CLI until `SIGINT` / `SIGTERM`.
pub async fn run_relay_server_cli() -> i32 {
    let http_port = match parse_env_u64("HTTP_PORT", 8898, "HTTP port", 1, 65535) {
        Ok(p) => p as u16,
        Err(err) => {
            eprintln!("Chrome Controller startup failed: {err}");
            return 1;
        }
    };
    let ws_port = match parse_env_u64("WS_PORT", 8899, "WebSocket port", 1, 65535) {
        Ok(p) => p as u16,
        Err(err) => {
            eprintln!("Chrome Controller startup failed: {err}");
            return 1;
        }
    };
    let handle = match start_relay_server(RelayServerConfig {
        ws_port,
        http_port,
        ..Default::default()
    })
    .await
    {
        Ok(h) => h,
        Err(err) => {
            eprintln!("Chrome Controller startup failed: {err}");
            return 1;
        }
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigint { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigterm { s.recv().await; }
                else { std::future::pending::<()>().await; }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    handle.close();
    0
}
