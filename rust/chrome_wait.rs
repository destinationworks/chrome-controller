//! Timeout budget for one browser request, shared by the native host (which
//! waits on Chrome) and its IPC clients (which wait on the host).
//!
//! Five clocks run for every request and stay strictly ordered:
//!
//!   extension's own work < host's wait for Chrome < peer forward < routed request budget < IPC client wait
//!
//! Every caller and host derives its timeouts from this module so ordering holds
//! by construction rather than by keeping constants synchronized manually.

use serde_json::{Map, Number, Value};

/// The host's wait for one ordinary Chrome round trip, and the slack added on
/// top of an action's own working time.
pub const DEFAULT_CHROME_WAIT_MS: u64 = 15_000;

/// The longest wait for Chrome the host accepts. The relay uses the same cap.
pub const MAX_CHROME_WAIT_MS: u64 = 120_000;

/// How much longer an IPC client waits than the host's own deadline.
pub const IPC_CLIENT_MARGIN_MS: u64 = 2_000;

/// How much longer a leader host waits for a peer host than that peer's own
/// Chrome deadline. Strictly less than [`IPC_CLIENT_MARGIN_MS`] so
/// `chromeWaitMs < peerForwardTimeoutMs < ipcClientTimeoutMs` holds by construction.
pub const PEER_FORWARD_MARGIN_MS: u64 = 1_000;

/// Short bounded wait used only for `listProfiles`, which queries profile metadata
/// and routes nothing.
pub const PROFILE_PROBE_WAIT_MS: u64 = 3_000;

/// Wait used when a leader host probes connected profiles (`hasTab`) before routing
/// a request. Must never be capped below one ordinary Chrome round trip because a busy
/// Chrome profile takes up to [`DEFAULT_CHROME_WAIT_MS`] to answer a probe.
pub const ROUTING_PROBE_WAIT_MS: u64 = DEFAULT_CHROME_WAIT_MS;

/// Grace window added for multi-profile routing collision handling before failing or
/// re-resolving a routed tab claim.
pub const ROUTING_COLLISION_GRACE_MS: u64 = 800;

/// Client wait for an answer the host gives by itself without Chrome (`hostPing`).
pub const HOST_LOCAL_WAIT_MS: u64 = 3_000;

/// Host wait for Chrome during a health check.
pub const HEALTH_CHROME_WAIT_MS: u64 = 8_000;

/// Per-unit allowances measured against live Chrome.
pub const FRAME_CAPTURE_ALLOWANCE_MS: f64 = 1_000.0;
pub const KEYSTROKE_ALLOWANCE_MS: f64 = 300.0;
pub const BATCH_ITEM_ALLOWANCE_MS: f64 = 1_000.0;

/// Video recording limits shared with `Chrome Extension/background.js`.
pub const MAX_VIDEO_FPS: f64 = 30.0;
pub const MAX_VIDEO_DURATION_S: f64 = 60.0;
pub const MAX_VIDEO_FRAMES: f64 = 300.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    Worst,
    Least,
}

fn is_guarded_action(action: &str) -> bool {
    matches!(action, "extractSecretGuarded" | "injectSecretGuarded")
}

fn is_host_local_action(action: &str) -> bool {
    matches!(action, "hostPing" | "hostStatus")
}

fn work_ms_clamp(ms: f64) -> f64 {
    if ms.is_nan() {
        0.0
    } else {
        ms.max(0.0)
    }
}

fn clamp_f64(value: f64, min: f64, max: f64) -> f64 {
    if value.is_nan() {
        f64::NAN
    } else {
        value.max(min).min(max)
    }
}

/// JavaScript `Math.round` semantics for finite/infinite floats.
fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    (x + 0.5).floor()
}

/// Parses a non-negative integer string in base 2, 8, or 16 matching JS `Number()` semantics.
fn parse_js_radix_digits(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let mut acc = 0.0_f64;
    for b in digits.bytes() {
        let Some(d) = (b as char).to_digit(radix) else {
            return f64::NAN;
        };
        acc = acc * (radix as f64) + (d as f64);
    }
    acc
}

/// JavaScript `Number(val)` coercion.
fn js_to_number(val: Option<&Value>) -> f64 {
    match val {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0.0
            } else if trimmed == "Infinity" || trimmed == "+Infinity" {
                f64::INFINITY
            } else if trimmed == "-Infinity" {
                f64::NEG_INFINITY
            } else if let Some(rest) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                parse_js_radix_digits(rest, 16)
            } else if let Some(rest) = trimmed
                .strip_prefix("0b")
                .or_else(|| trimmed.strip_prefix("0B"))
            {
                parse_js_radix_digits(rest, 2)
            } else if let Some(rest) = trimmed
                .strip_prefix("0o")
                .or_else(|| trimmed.strip_prefix("0O"))
            {
                parse_js_radix_digits(rest, 8)
            } else if trimmed.eq_ignore_ascii_case("inf")
                || trimmed.eq_ignore_ascii_case("+inf")
                || trimmed.eq_ignore_ascii_case("-inf")
                || trimmed.eq_ignore_ascii_case("infinity")
                || trimmed.eq_ignore_ascii_case("+infinity")
                || trimmed.eq_ignore_ascii_case("-infinity")
                || trimmed.eq_ignore_ascii_case("nan")
                || trimmed.eq_ignore_ascii_case("+nan")
                || trimmed.eq_ignore_ascii_case("-nan")
            {
                f64::NAN
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Array(arr)) => match arr.len() {
            0 => 0.0,
            1 => js_to_number(arr.first()),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

fn is_js_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn js_to_string(val: Option<&Value>) -> String {
    match val {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(_)) => String::new(),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn number_after_truthy_default(val: Option<&Value>, default: f64) -> f64 {
    if is_js_truthy(val) {
        js_to_number(val)
    } else {
        default
    }
}

fn explicit_wait<'a>(action: &str, params: &'a Map<String, Value>) -> Option<&'a Value> {
    if let Some(v) = params.get("requestTimeoutMs") {
        if !v.is_null() {
            return Some(v);
        }
    }
    if action != "getConsoleLogs" {
        if let Some(v) = params.get("timeoutMs") {
            return Some(v);
        }
    }
    None
}

fn validate_capture_video_params(params: &Map<String, Value>) -> Result<(f64, f64, f64), String> {
    let fps = match params.get("fps") {
        None | Some(Value::Null) => 5.0,
        Some(v) => js_to_number(Some(v)),
    };
    let duration = match params.get("duration") {
        None | Some(Value::Null) => 3.0,
        Some(v) => js_to_number(Some(v)),
    };
    if !fps.is_finite() || fps <= 0.0 || fps > MAX_VIDEO_FPS {
        return Err(format!(
            "Invalid fps: must be a finite number in (0, {MAX_VIDEO_FPS}]"
        ));
    }
    if !duration.is_finite() || duration <= 0.0 || duration > MAX_VIDEO_DURATION_S {
        return Err(format!(
            "Invalid duration: must be a finite number in (0, {MAX_VIDEO_DURATION_S}]"
        ));
    }
    let frames = js_round(duration * fps);
    if !frames.is_finite() || frames < 1.0 || frames > MAX_VIDEO_FRAMES {
        return Err(format!(
            "Invalid captureVideo frame count {frames}: must be between 1 and {MAX_VIDEO_FRAMES}"
        ));
    }
    Ok((fps, duration, frames))
}

fn validate_get_console_logs_params(params: &Map<String, Value>) -> Result<f64, String> {
    let timeout = match params.get("timeoutMs") {
        None | Some(Value::Null) => 2000.0,
        Some(Value::String(s)) if s.trim().is_empty() => {
            return Err(format!(
                "Invalid timeoutMs: must be a finite number in [0, {MAX_CHROME_WAIT_MS}]"
            ));
        }
        Some(v) => js_to_number(Some(v)),
    };
    if !timeout.is_finite() || timeout < 0.0 || timeout > MAX_CHROME_WAIT_MS as f64 {
        return Err(format!(
            "Invalid timeoutMs: must be a finite number in [0, {MAX_CHROME_WAIT_MS}]"
        ));
    }
    Ok(timeout)
}

fn validate_action_params(action: &str, params: &Map<String, Value>) -> Result<(), String> {
    if action == "captureVideo" {
        let _ = validate_capture_video_params(params)?;
    } else if action == "getConsoleLogs" {
        let _ = validate_get_console_logs_params(params)?;
    } else if action == "batch" {
        let items = params
            .get("actions")
            .filter(|v| is_js_truthy(Some(*v)))
            .or_else(|| params.get("commands"))
            .and_then(Value::as_array);
        if let Some(items) = items {
            for item in items {
                if let Some(obj) = item.as_object() {
                    match obj.get("action").and_then(Value::as_str) {
                        Some("captureVideo") => {
                            let _ = validate_capture_video_params(obj)?;
                        }
                        Some("getConsoleLogs") => {
                            let _ = validate_get_console_logs_params(obj)?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

fn work_ms(action: &str, params: &Map<String, Value>, bound: Bound) -> f64 {
    let worst = bound == Bound::Worst;

    if action == "captureVideo" {
        let Ok((fps, _duration, frames)) = validate_capture_video_params(params) else {
            return 0.0;
        };
        if frames <= 0.0 {
            return 0.0;
        }
        let interval_ms = work_ms_clamp(js_round(1000.0 / fps));
        return if worst {
            frames * (interval_ms + FRAME_CAPTURE_ALLOWANCE_MS)
        } else {
            let least_interval_ms = interval_ms.max(1.0);
            work_ms_clamp((frames - 1.0) * least_interval_ms)
        };
    }

    if action == "getConsoleLogs" {
        let timeout = validate_get_console_logs_params(params).unwrap_or(0.0);
        return work_ms_clamp(timeout);
    }

    if action == "sendCommand" {
        let command = params.get("commandParams").and_then(Value::as_object);
        let method = params.get("method").and_then(Value::as_str);
        if method != Some("Input.insertText") {
            return 0.0;
        }
        let Some(cmd) = command else {
            return 0.0;
        };
        if cmd.get("animateTyping") != Some(&Value::Bool(true)) {
            return 0.0;
        }
        let text = if is_js_truthy(cmd.get("text")) {
            js_to_string(cmd.get("text"))
        } else {
            String::new()
        };
        let keystrokes = text.chars().count() as f64;
        let delay_raw = number_after_truthy_default(cmd.get("typingDelayMs"), 65.0);
        let delay_ms = work_ms_clamp(clamp_f64(delay_raw, 12.0, 240.0));
        if !worst {
            return keystrokes * delay_ms;
        }
        let raw_jitter = match cmd.get("typingJitterMs") {
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => 0.0,
            other => number_after_truthy_default(other, 24.0),
        };
        let jitter_ms = work_ms_clamp(clamp_f64(raw_jitter, 0.0, 80.0));
        let per_key_ms = delay_ms + jitter_ms + js_round(delay_ms * 0.65) + KEYSTROKE_ALLOWANCE_MS;
        return keystrokes * per_key_ms;
    }

    if action == "batch" {
        let items = params
            .get("actions")
            .filter(|v| is_js_truthy(Some(*v)))
            .or_else(|| params.get("commands"))
            .and_then(Value::as_array);
        let Some(items) = items else {
            return 0.0;
        };
        let mut item_ms = Vec::with_capacity(items.len());
        for item in items {
            let Some(obj) = item.as_object() else {
                item_ms.push(if worst { BATCH_ITEM_ALLOWANCE_MS } else { 0.0 });
                continue;
            };
            let Some(item_action) = obj.get("action").and_then(Value::as_str) else {
                item_ms.push(if worst { BATCH_ITEM_ALLOWANCE_MS } else { 0.0 });
                continue;
            };
            if item_action == "batch" {
                item_ms.push(if worst { BATCH_ITEM_ALLOWANCE_MS } else { 0.0 });
                continue;
            }
            let own_ms = work_ms(item_action, obj, bound);
            if !worst {
                item_ms.push(own_ms);
            } else {
                let wait_ms = match explicit_wait(item_action, obj) {
                    Some(Value::Number(n)) => {
                        let f = n.as_f64().unwrap_or(f64::NAN);
                        if f.is_finite() {
                            work_ms_clamp(f)
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                item_ms.push(BATCH_ITEM_ALLOWANCE_MS + own_ms.max(wait_ms));
            }
        }
        if !worst && params.get("mode").and_then(Value::as_str) != Some("sequential") {
            return item_ms.into_iter().fold(0.0_f64, f64::max);
        }
        return item_ms.into_iter().sum();
    }

    0.0
}

/// The most time the extension may spend on an action beyond one ordinary round trip.
pub fn chrome_work_ms(action: &str, params: &Map<String, Value>) -> f64 {
    work_ms(action, params, Bound::Worst)
}

fn format_least_ms(least_ms: f64) -> String {
    if least_ms.is_infinite() {
        "Infinity".to_string()
    } else if least_ms.fract() == 0.0 {
        format!("{:.0}", least_ms)
    } else {
        format!("{}", least_ms)
    }
}

pub fn json_safe_u64(val: &Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
            return Some(f as u64);
        }
    }
    None
}

/// Computes the host's wait for Chrome's answer to one request.
///
/// Uses the caller's explicit wait (`requestTimeoutMs`, or `timeoutMs` except on
/// `getConsoleLogs`), otherwise `DEFAULT_CHROME_WAIT_MS + chrome_work_ms`, capped at
/// [`MAX_CHROME_WAIT_MS`]. Fails closed for invalid explicit waits or actions whose
/// minimum required sleeps already meet or exceed [`MAX_CHROME_WAIT_MS`].
pub fn chrome_wait_ms(action: &str, params: &Map<String, Value>) -> Result<u64, String> {
    validate_action_params(action, params)?;
    let least_ms = work_ms(action, params, Bound::Least);
    if let Some(explicit) = explicit_wait(action, params) {
        let valid = json_safe_u64(explicit).filter(|&v| (1..=MAX_CHROME_WAIT_MS).contains(&v));
        let Some(explicit_ms) = valid else {
            return Err(format!(
                "Native Messaging request timeout must be an integer from 1 to {MAX_CHROME_WAIT_MS} milliseconds"
            ));
        };
        if least_ms >= MAX_CHROME_WAIT_MS as f64 {
            return Err(format!(
                "{action} needs at least {}ms of Chrome time, beyond the {MAX_CHROME_WAIT_MS}ms limit for one request; split it into shorter requests",
                format_least_ms(least_ms)
            ));
        }
        if (explicit_ms as f64) < least_ms {
            return Err(format!(
                "{action} needs at least {}ms of Chrome time, which exceeds the requested {explicit_ms}ms timeout",
                format_least_ms(least_ms)
            ));
        }
        return Ok(explicit_ms);
    }

    if least_ms >= MAX_CHROME_WAIT_MS as f64 {
        return Err(format!(
            "{action} needs at least {}ms of Chrome time, beyond the {MAX_CHROME_WAIT_MS}ms limit for one request; split it into shorter requests",
            format_least_ms(least_ms)
        ));
    }
    let total = (DEFAULT_CHROME_WAIT_MS as f64 + chrome_work_ms(action, params)).ceil();
    let bounded = total.min(MAX_CHROME_WAIT_MS as f64);
    Ok(bounded as u64)
}

/// The longest the host may spend on a request once it starts it: its own Chrome
/// wait on this host, or the forward wait when another host runs it. `None` for a
/// request whose wait is invalid, which the host refuses at once.
pub fn longest_wait_ms(action: &str, params: &Map<String, Value>, forwarded: bool) -> Option<u64> {
    let local = chrome_wait_ms(action, params).ok()?;
    Some(if forwarded {
        peer_forward_timeout_ms(action, params)
    } else {
        local
    })
}

/// Whether a request may still start with `remaining_ms` of its caller's budget
/// left: its [`longest_wait_ms`] must fit. A routed request that runs several
/// round trips under one budget (a batch split across profiles) checks each
/// before starting it, so it never abandons a page action that is still running
/// in Chrome and still answers inside the client's wait. A request with an
/// invalid wait fits, here or forwarded: the host that runs it refuses it at once.
pub fn fits_remaining_budget(
    action: &str,
    params: &Map<String, Value>,
    remaining_ms: u64,
    forwarded: bool,
) -> bool {
    longest_wait_ms(action, params, forwarded).is_none_or(|needed| needed <= remaining_ms)
}

/// Stamps `requestTimeoutMs` onto actions that have work of their own so the
/// HTTP relay budgets them identically to the native host.
pub fn with_chrome_wait(
    action: &str,
    params: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    validate_action_params(action, params)?;
    if explicit_wait(action, params).is_some() {
        let _ = chrome_wait_ms(action, params)?;
        return Ok(params.clone());
    }
    if action != "getConsoleLogs" && chrome_work_ms(action, params) == 0.0 {
        return Ok(params.clone());
    }
    let wait = chrome_wait_ms(action, params)?;
    let mut sent = params.clone();
    sent.insert(
        "requestTimeoutMs".to_string(),
        Value::Number(Number::from(wait)),
    );
    if action == "batch" {
        let key = if is_js_truthy(params.get("actions")) {
            "actions"
        } else {
            "commands"
        };
        if let Some(Value::Array(items)) = params.get(key) {
            let mut mapped = Vec::with_capacity(items.len());
            for item in items {
                if let Some(obj) = item.as_object() {
                    if let Some(item_action) = obj.get("action").and_then(Value::as_str) {
                        if item_action != "batch" {
                            let updated = with_chrome_wait(item_action, obj)?;
                            mapped.push(Value::Object(updated));
                            continue;
                        }
                    }
                }
                mapped.push(item.clone());
            }
            sent.insert(key.to_string(), Value::Array(mapped));
        }
    }
    Ok(sent)
}

fn host_deadline_ms_for_request(action: &str, params: &Map<String, Value>) -> u64 {
    if is_guarded_action(action) {
        return 3 * DEFAULT_CHROME_WAIT_MS;
    }
    chrome_wait_ms(action, params).unwrap_or(DEFAULT_CHROME_WAIT_MS)
}

/// How long a leader host waits for a peer host to execute a forwarded request:
/// strictly above the peer's Chrome deadline and strictly below [`routed_request_budget_ms`]
/// and [`ipc_client_timeout_ms`].
pub fn peer_forward_timeout_ms(action: &str, params: &Map<String, Value>) -> u64 {
    if is_host_local_action(action) {
        return HOST_LOCAL_WAIT_MS;
    }
    host_deadline_ms_for_request(action, params) + PEER_FORWARD_MARGIN_MS
}

/// How long a leader host budgets for routing one request across connected profiles:
/// the probe budget plus the peer forward wait, strictly below [`ipc_client_timeout_ms`].
pub fn routed_request_budget_ms(action: &str, params: &Map<String, Value>) -> u64 {
    if is_host_local_action(action) {
        return HOST_LOCAL_WAIT_MS;
    }
    ROUTING_PROBE_WAIT_MS + peer_forward_timeout_ms(action, params)
}

/// How long an IPC client waits for the host: the routing probe budget plus the host's
/// deadline plus delivery margin.
pub fn ipc_client_timeout_ms(action: &str, params: &Map<String, Value>) -> u64 {
    if is_host_local_action(action) {
        return HOST_LOCAL_WAIT_MS;
    }
    ROUTING_PROBE_WAIT_MS + host_deadline_ms_for_request(action, params) + IPC_CLIENT_MARGIN_MS
}
