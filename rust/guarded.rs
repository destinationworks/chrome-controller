//! Guarded secret extraction/injection page script builders and in-memory
//! redaction guards.

use base64::Engine;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

pub const REDACTED_SECRET: &str = "[SECURE_CLIPBOARD_REDACTED]";
pub const MIN_DERIVED_SECRET_LENGTH: usize = 4;
pub const MAX_SENSITIVE_GUARDS: usize = 64;
pub const MAX_SENSITIVE_VALUE_BYTES: usize = 1024 * 1024;
pub const MAX_GUARD_TTL_SECONDS: u64 = 24 * 60 * 60;

const PAGE_GUARD_BODY: &str = r#"
  const bytes = new TextEncoder().encode(secret);
  const patterns = [secret];
  if (bytes.length >= 4) {
    let binary = '';
    for (let offset = 0; offset < bytes.length; offset += 0x8000) {
      binary += String.fromCharCode(...bytes.subarray(offset, offset + 0x8000));
    }
    const b64 = btoa(binary);
    const b64url = b64.replace(/\+/g, '-').replace(/\//g, '_');
    const hex = Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
    patterns.push(b64, b64.replace(/=+$/, ''), b64url, b64url.replace(/=+$/, ''),
      hex, hex.toUpperCase(), Array.from(secret).reverse().join(''));
  }
  const uniquePatterns = [...new Set(patterns)].filter(Boolean)
    .sort((a, b) => b.length - a.length || a.localeCompare(b));
  const preferredReplacement = '[SECURE_CLIPBOARD_REDACTED]';
  let replacement = preferredReplacement;
  if (uniquePatterns.some(pattern => replacement.includes(pattern))) {
    for (let codePoint = 0xe000; codePoint <= 0xf8ff; codePoint += 1) {
      const candidate = String.fromCodePoint(codePoint).repeat(3);
      if (!uniquePatterns.some(pattern => candidate.includes(pattern) || pattern.includes(candidate))) {
        replacement = candidate;
        break;
      }
    }
  }
  let masked = 0;
  const maskValue = value => {
    let output = String(value);
    for (const pattern of uniquePatterns) {
      if (output.includes(pattern)) output = output.split(pattern).join(replacement);
    }
    if (output !== String(value)) masked += 1;
    return output;
  };
  const containsSensitiveValue = value => uniquePatterns.some(pattern => String(value).includes(pattern));
  const pseudoMaskAttribute = 'data-secure-clipboard-pseudo-mask';
  const styledRoots = new WeakSet();
  const cssReplacement = replacement.replace(/\\/g, '\\\\').replace(/"/g, '\\"');
  const ensureGuardStyle = root => {
    if (!root || styledRoots.has(root)) return;
    const styleDocument = root.nodeType === Node.DOCUMENT_NODE ? root : root.ownerDocument;
    if (!styleDocument) return;
    const style = styleDocument.createElement('style');
    style.textContent =
      '[' + pseudoMaskAttribute + '~="before"]::before,' +
      '[' + pseudoMaskAttribute + '~="after"]::after {' +
      'content: "' + cssReplacement + '" !important;}';
    try {
      if (root.nodeType === Node.DOCUMENT_NODE) {
        (root.head || root.documentElement).appendChild(style);
      } else if (typeof root.appendChild === 'function') {
        root.appendChild(style);
      }
      styledRoots.add(root);
    } catch (_) {}
  };
  const observedRoots = new WeakSet();
  const guardedRealms = new WeakSet();
  const originalSetterSymbol = Symbol.for('secureClipboard.originalValueSetter');
  const valueGuardStateSymbol = Symbol.for('secureClipboard.valueGuardState');
  const attachShadowStateSymbol = Symbol.for('secureClipboard.attachShadowState');
  const guardExpiresAt = Date.now() + guardTtlSeconds * 1000;
  let observeRoot;
  const installValueGuard = prototype => {
    if (!prototype) return;
    const descriptor = Object.getOwnPropertyDescriptor(prototype, 'value');
    if (!descriptor || !descriptor.get || !descriptor.set) return;
    let state = prototype[valueGuardStateSymbol];
    if (!state || state.wrapper !== descriptor.set) {
      const baseSetter = state?.wrapper === descriptor.set ? state.baseSetter : descriptor.set;
      const originalSetter = state?.originalSetter || prototype[originalSetterSymbol] || descriptor.set;
      state = { baseSetter, originalSetter, entries: [] };
      state.wrapper = function(next) {
        const now = Date.now();
        state.entries = state.entries.filter(entry => entry.expiresAt > now);
        let guarded = next;
        for (const entry of state.entries) guarded = entry.mask(guarded);
        state.baseSetter.call(this, guarded);
      };
      if (!prototype[originalSetterSymbol]) {
        Object.defineProperty(prototype, originalSetterSymbol, {
          value: originalSetter,
          configurable: false,
          enumerable: false,
          writable: false,
        });
      }
      Object.defineProperty(prototype, valueGuardStateSymbol, {
        value: state,
        configurable: true,
        enumerable: false,
        writable: true,
      });
      Object.defineProperty(prototype, 'value', {
        ...descriptor,
        set: state.wrapper,
      });
    }
    state.entries = state.entries.filter(entry => entry.expiresAt > Date.now());
    state.entries.push({ mask: maskValue, expiresAt: guardExpiresAt });
  };
  const installRealmGuards = realm => {
    if (!realm || guardedRealms.has(realm)) return;
    guardedRealms.add(realm);
    installValueGuard(realm.HTMLInputElement && realm.HTMLInputElement.prototype);
    installValueGuard(realm.HTMLTextAreaElement && realm.HTMLTextAreaElement.prototype);
    const elementPrototype = realm.Element && realm.Element.prototype;
    const currentAttachShadow = elementPrototype && elementPrototype.attachShadow;
    if (elementPrototype && typeof currentAttachShadow === 'function') {
      let state = elementPrototype[attachShadowStateSymbol];
      if (!state || state.wrapper !== currentAttachShadow) {
        const originalAttachShadow = state?.wrapper === currentAttachShadow
          ? state.original
          : currentAttachShadow;
        state = { original: originalAttachShadow, observers: [] };
        state.wrapper = function(init) {
          const root = state.original.call(this, init);
          const now = Date.now();
          state.observers = state.observers.filter(entry => entry.expiresAt > now);
          for (const entry of state.observers) {
            try { entry.observe(root); } catch (_) {}
          }
          return root;
        };
        Object.defineProperty(elementPrototype, attachShadowStateSymbol, {
          value: state,
          configurable: true,
          enumerable: false,
          writable: true,
        });
        elementPrototype.attachShadow = state.wrapper;
      }
      state.observers = state.observers.filter(entry => entry.expiresAt > Date.now());
      state.observers.push({ observe: observeRoot, expiresAt: guardExpiresAt });
    }
  };
  const scrubNode = node => {
    if (!node) return;
    if (node.nodeType === Node.TEXT_NODE) {
      const next = maskValue(node.data || '');
      if (next !== node.data) node.data = next;
      return;
    }
    if (node.nodeType === Node.ELEMENT_NODE) {
      for (const attribute of Array.from(node.attributes || [])) {
        const next = maskValue(attribute.value);
        if (next !== attribute.value) node.setAttribute(attribute.name, next);
      }
      if (typeof node.value === 'string') {
        const next = maskValue(node.value);
        if (next !== node.value) node.value = next;
      }
      const pseudoMatches = [];
      for (const pseudo of ['::before', '::after']) {
        try {
          if (containsSensitiveValue(getComputedStyle(node, pseudo).content || '')) pseudoMatches.push(pseudo.slice(2));
        } catch (_) {}
      }
      if (pseudoMatches.length > 0) node.setAttribute(pseudoMaskAttribute, pseudoMatches.join(' '));
      if (node.shadowRoot) observeRoot(node.shadowRoot);
      if (node.tagName === 'IFRAME') {
        try { if (node.contentDocument) observeRoot(node.contentDocument); } catch (_) {}
        node.addEventListener('load', () => {
          try { if (node.contentDocument) observeRoot(node.contentDocument); } catch (_) {}
        }, { once: true });
      }
    }
    for (const child of Array.from(node.childNodes || [])) scrubNode(child);
    if (node.nodeType === Node.ELEMENT_NODE && node.childNodes && node.childNodes.length > 1 &&
        containsSensitiveValue(node.textContent || '')) {
      node.textContent = maskValue(node.textContent || '');
    }
  };
  observeRoot = root => {
    if (!root || observedRoots.has(root)) return;
    observedRoots.add(root);
    ensureGuardStyle(root);
    try { installRealmGuards(root.defaultView || root.ownerDocument?.defaultView); } catch (_) {}
    scrubNode(root);
    const RealmMutationObserver = root.defaultView?.MutationObserver ||
      root.ownerDocument?.defaultView?.MutationObserver || MutationObserver;
    const observer = new RealmMutationObserver(mutations => {
      for (const mutation of mutations) {
        if (mutation.type === 'characterData' || mutation.type === 'attributes') scrubNode(mutation.target);
        else for (const added of Array.from(mutation.addedNodes || [])) scrubNode(added);
      }
    });
    observer.observe(root, { subtree: true, childList: true, characterData: true, attributes: true });
    setTimeout(() => observer.disconnect(), Math.max(1, guardTtlSeconds * 1000));
  };
  observeRoot(document);
  let residual = 0;
  const inspectNode = node => {
    if (!node) return;
    if (node.nodeType === Node.TEXT_NODE && containsSensitiveValue(node.data || '')) residual += 1;
    if (node.nodeType === Node.ELEMENT_NODE) {
      for (const attribute of Array.from(node.attributes || [])) {
        if (containsSensitiveValue(attribute.value)) residual += 1;
      }
      if (typeof node.value === 'string' && containsSensitiveValue(node.value)) residual += 1;
      for (const pseudo of ['::before', '::after']) {
        try { if (containsSensitiveValue(getComputedStyle(node, pseudo).content || '')) residual += 1; } catch (_) {}
      }
      if (node.shadowRoot) inspectNode(node.shadowRoot);
      if (node.tagName === 'IFRAME') {
        try { if (node.contentDocument) inspectNode(node.contentDocument); } catch (_) {}
      }
      if (node.childNodes && node.childNodes.length > 1 && containsSensitiveValue(node.textContent || '')) residual += 1;
    }
    for (const child of Array.from(node.childNodes || [])) inspectNode(child);
  };
  inspectNode(document);
  return { guarded: residual === 0, masked, residual };
"#;

/// Validates an optional guard TTL in seconds (`1..=86400`, defaulting to `300`).
pub fn validate_guard_ttl(ttl_seconds: Option<&Value>) -> Result<u64, String> {
    let Some(val) = ttl_seconds else {
        return Ok(300);
    };
    let raw = val.as_u64().or_else(|| {
        val.as_f64().and_then(|f| {
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
                Some(f as u64)
            } else {
                None
            }
        })
    });
    let Some(ttl) = raw.filter(|&v| (1..=MAX_GUARD_TTL_SECONDS).contains(&v)) else {
        return Err(format!(
            "Sensitive output guard TTL must be an integer from 1 to {MAX_GUARD_TTL_SECONDS} seconds"
        ));
    };
    Ok(ttl)
}

/// Builds the fused extraction + page-mask JS expression for `extractSecretGuarded`.
pub fn build_guarded_extraction_expression(params: &Map<String, Value>) -> Result<String, String> {
    let ttl_seconds = validate_guard_ttl(params.get("ttlSeconds")).unwrap_or(300);
    let extraction = if params.get("trapClipboard") == Some(&Value::Bool(true)) {
        return Err(
            "trapClipboard is disabled because page-level interception cannot guarantee OS clipboard isolation; use selector or expression"
                .to_string(),
        );
    } else if let Some(expr) = params.get("expression").and_then(Value::as_str) {
        format!("secret = await ({expr});")
    } else if let Some(selector) = params.get("selector").and_then(Value::as_str) {
        let quoted_selector =
            serde_json::to_string(selector).map_err(|e| format!("Invalid selector: {e}"))?;
        format!(
            "const element = document.querySelector({quoted_selector});\nsecret = element && (element.value || element.innerText || element.textContent);"
        )
    } else {
        return Err(
            "Guarded extraction requires selector or expression; clipboard trapping is disabled"
                .to_string(),
        );
    };

    Ok(format!(
        r#"(async () => {{
    let secret = null;
    try {{ {extraction} }} catch (_) {{ return {{ beforeSecret: true }}; }}
    if (typeof secret !== 'string' || secret.trim().length === 0) return {{ beforeSecret: true }};
    let guard;
    try {{ guard = ((secret, guardTtlSeconds) => {{ {PAGE_GUARD_BODY} }})(secret, {ttl_seconds}); }}
    catch (_) {{ guard = {{ guarded: false, masked: 0, residual: 1 }}; }}
    return {{ secret, guard }};
  }})()"#
    ))
}

/// Builds the native-setter injection JS expression for `injectSecretGuarded`.
pub fn build_guarded_injection_expression(selector: &str, value: &str) -> Result<String, String> {
    if selector.is_empty() {
        return Err("Guarded injection requires a non-empty selector".to_string());
    }
    if value.is_empty() {
        return Err("Guarded injection requires a non-empty string value".to_string());
    }
    let quoted_selector =
        serde_json::to_string(selector).map_err(|e| format!("Invalid selector: {e}"))?;
    let quoted_value = serde_json::to_string(value).map_err(|e| format!("Invalid value: {e}"))?;

    Ok(format!(
        r#"(() => {{
    try {{
      const element = document.querySelector({quoted_selector});
      if (!element || !(element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement)) {{
        return {{ injected: false }};
      }}
      const prototype = element instanceof HTMLTextAreaElement
        ? element.ownerDocument.defaultView.HTMLTextAreaElement.prototype
        : element.ownerDocument.defaultView.HTMLInputElement.prototype;
      const originalSetter = prototype[Symbol.for('secureClipboard.originalValueSetter')];
      const descriptor = Object.getOwnPropertyDescriptor(prototype, 'value');
      const setter = typeof originalSetter === 'function' ? originalSetter : descriptor && descriptor.set;
      if (typeof setter !== 'function') return {{ injected: false }};
      element.focus();
      setter.call(element, {quoted_value});
      element.dispatchEvent(new Event('input', {{ bubbles: true }}));
      element.dispatchEvent(new Event('change', {{ bubbles: true }}));
      return {{ injected: element.value === {quoted_value} }};
    }} catch (_) {{
      return {{ injected: false }};
    }}
  }})()"#
    ))
}

/// In-memory TTL-bound secret redaction entry.
#[derive(Clone)]
pub struct SensitiveOutputGuard {
    pub value: String,
    pub patterns: Vec<String>,
    pub replacement: String,
    pub expires_at: Instant,
}

impl Drop for SensitiveOutputGuard {
    fn drop(&mut self) {
        self.value.zeroize();
        for p in &mut self.patterns {
            p.zeroize();
        }
    }
}

fn wrap_encoded(encoded: &str, width: usize, sep: &str) -> String {
    if encoded.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(encoded.len() + (encoded.len() / width) * sep.len());
    let mut idx = 0;
    while idx < encoded.len() {
        if idx > 0 {
            out.push_str(sep);
        }
        let end = (idx + width).min(encoded.len());
        out.push_str(&encoded[idx..end]);
        idx = end;
    }
    out
}

/// Generates all derived encoded forms (JSON-escaped, base64/url-safe, hex, percent, wrapped, reversed)
/// sorted longest-first so partial matches cannot bypass longer patterns.
pub fn sensitive_patterns(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let mut set = BTreeSet::new();
    set.insert(value.to_string());
    if let Ok(json_str) = serde_json::to_string(value) {
        if bytes.len() >= MIN_DERIVED_SECRET_LENGTH && json_str.len() >= 2 {
            let inner = &json_str[1..json_str.len() - 1];
            if inner != value {
                set.insert(inner.to_string());
            }
        }
        set.insert(json_str);
    }

    if bytes.len() >= MIN_DERIVED_SECRET_LENGTH {
        let std_b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let std_b64_unpadded = std_b64.trim_end_matches('=').to_string();
        let url_b64 = std_b64.replace('+', "-").replace('/', "_");
        let url_b64_unpadded = url_b64.trim_end_matches('=').to_string();

        let mut hex_lower = String::with_capacity(bytes.len() * 2);
        let mut pct_upper = String::with_capacity(bytes.len() * 3);
        let mut pct_lower = String::with_capacity(bytes.len() * 3);
        let mut uri_upper = String::with_capacity(bytes.len() * 3);
        let mut uri_lower = String::with_capacity(bytes.len() * 3);
        for &b in bytes {
            hex_lower.push_str(&format!("{b:02x}"));
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-') {
                let ch = b as char;
                pct_upper.push(ch);
                pct_lower.push(ch);
                uri_upper.push(ch);
                uri_lower.push(ch);
            } else if matches!(b, b'!' | b'\'' | b'(' | b')' | b'*') {
                let ch = b as char;
                pct_upper.push_str(&format!("%{b:02X}"));
                pct_lower.push_str(&format!("%{b:02x}"));
                uri_upper.push(ch);
                uri_lower.push(ch);
            } else {
                pct_upper.push_str(&format!("%{b:02X}"));
                pct_lower.push_str(&format!("%{b:02x}"));
                uri_upper.push_str(&format!("%{b:02X}"));
                uri_lower.push_str(&format!("%{b:02x}"));
            }
        }
        let hex_upper = hex_lower.to_ascii_uppercase();
        let reversed: String = value.chars().rev().collect();

        for encoded in [&std_b64, &std_b64_unpadded, &url_b64, &url_b64_unpadded] {
            for width in [64usize, 76, 80] {
                set.insert(wrap_encoded(encoded, width, "\n"));
                set.insert(wrap_encoded(encoded, width, "\r\n"));
            }
        }

        set.insert(std_b64);
        set.insert(std_b64_unpadded);
        set.insert(url_b64);
        set.insert(url_b64_unpadded);
        set.insert(hex_lower);
        set.insert(hex_upper);
        set.insert(pct_upper);
        set.insert(pct_lower);
        set.insert(uri_upper);
        set.insert(uri_lower);
        set.insert(reversed);
    }

    let mut patterns: Vec<String> = set.into_iter().collect();
    patterns.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    patterns
}

/// Chooses a replacement marker that does not overlap any pattern in `patterns`.
pub fn safe_replacement(patterns: &[String]) -> String {
    if !patterns
        .iter()
        .any(|p| REDACTED_SECRET.contains(p.as_str()))
    {
        return REDACTED_SECRET.to_string();
    }
    for cp in 0xe000u32..=0xf8ff {
        if let Some(ch) = char::from_u32(cp) {
            let candidate = std::iter::repeat_n(ch, 3).collect::<String>();
            if !patterns
                .iter()
                .any(|p| candidate.contains(p.as_str()) || p.contains(candidate.as_str()))
            {
                return candidate;
            }
        }
    }
    "\u{fffd}\u{fffd}\u{fffd}".to_string()
}

/// Redacts all `patterns` inside `value` with `replacement`.
pub fn redact_string(value: &str, patterns: &[String], replacement: &str) -> String {
    let mut output = value.to_string();
    for pattern in patterns {
        if !pattern.is_empty() && output.contains(pattern.as_str()) {
            output = output.replace(pattern.as_str(), replacement);
        }
    }
    output
}

/// Recursively sanitizes a JSON value (strings, matching numeric primitives, object keys, arrays).
pub fn redact_sensitive_output(value: Value, patterns: &[String], replacement: &str) -> Value {
    match value {
        Value::String(s) => Value::String(redact_string(&s, patterns, replacement)),
        Value::Number(n) => {
            let as_str = n.to_string();
            if patterns.iter().any(|p| p == &as_str) {
                Value::String(replacement.to_string())
            } else {
                Value::Number(n)
            }
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|item| redact_sensitive_output(item, patterns, replacement))
                .collect(),
        ),
        Value::Object(map) => {
            let mut sanitized = Map::new();
            for (k, v) in map {
                let rk = redact_string(&k, patterns, replacement);
                let rv = redact_sensitive_output(v, patterns, replacement);
                sanitized.insert(rk, rv);
            }
            Value::Object(sanitized)
        }
        other => other,
    }
}

fn strip_sensitive_value(value: Value) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("sensitive");
            map.remove("guardValue");
            map.remove("guardTtlSeconds");
            if let Some(actions) = map.remove("actions") {
                map.insert("actions".to_string(), strip_sensitive_array(actions));
            }
            if let Some(commands) = map.remove("commands") {
                map.insert("commands".to_string(), strip_sensitive_array(commands));
            }
            Value::Object(map)
        }
        other => other,
    }
}

fn strip_sensitive_array(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(strip_sensitive_value).collect()),
        other => other,
    }
}

/// Strips reserved internal sensitive fields recursively from external IPC/relay requests before forwarding to Chrome.
pub fn strip_internal_sensitive_params(params: &Map<String, Value>) -> Map<String, Value> {
    let Value::Object(sanitized) = strip_sensitive_value(Value::Object(params.clone())) else {
        unreachable!();
    };
    sanitized
}

/// Manages active in-memory output redaction guards.
#[derive(Default)]
pub struct SensitiveGuardRegistry {
    guards: Vec<SensitiveOutputGuard>,
}

impl SensitiveGuardRegistry {
    pub fn remove_expired(&mut self, now: Instant) {
        self.guards.retain(|g| g.expires_at > now);
    }

    pub fn len(&self) -> usize {
        self.guards.len()
    }

    pub fn is_empty(&self) -> bool {
        self.guards.is_empty()
    }

    pub fn contains_value(&self, value: &str) -> bool {
        self.guards.iter().any(|g| g.value == value)
    }

    pub fn assert_capacity(&mut self) -> Result<(), String> {
        self.remove_expired(Instant::now());
        if self.guards.len() >= MAX_SENSITIVE_GUARDS {
            return Err("Sensitive output guard capacity reached".to_string());
        }
        Ok(())
    }

    pub fn register(&mut self, value: &str, ttl_seconds: Option<&Value>) -> Result<(), String> {
        if value.is_empty() {
            return Err("Sensitive output guard requires a non-empty string value".to_string());
        }
        if value.len() > MAX_SENSITIVE_VALUE_BYTES {
            return Err("Sensitive output guard value exceeds the maximum size".to_string());
        }
        let ttl = validate_guard_ttl(ttl_seconds)?;
        let now = Instant::now();
        self.remove_expired(now);
        let next_expiry = now + Duration::from_secs(ttl);
        if let Some(existing) = self.guards.iter_mut().find(|g| g.value == value) {
            if next_expiry > existing.expires_at {
                existing.expires_at = next_expiry;
            }
            return Ok(());
        }
        if self.guards.len() >= MAX_SENSITIVE_GUARDS {
            return Err("Sensitive output guard capacity reached".to_string());
        }
        let patterns = sensitive_patterns(value);
        let replacement = safe_replacement(&patterns);
        self.guards.push(SensitiveOutputGuard {
            value: value.to_string(),
            patterns,
            replacement,
            expires_at: next_expiry,
        });
        Ok(())
    }

    pub fn sanitize_value(&mut self, mut value: Value) -> Value {
        self.remove_expired(Instant::now());
        for guard in &self.guards {
            value = redact_sensitive_output(value, &guard.patterns, &guard.replacement);
        }
        value
    }

    pub fn sanitize_str(&mut self, input: &str) -> String {
        self.remove_expired(Instant::now());
        let mut out = input.to_string();
        for guard in &self.guards {
            out = redact_string(&out, &guard.patterns, &guard.replacement);
        }
        out
    }

    pub fn clear(&mut self) {
        self.guards.clear();
    }
}
