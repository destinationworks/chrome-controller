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

const GUARD_INTRINSICS_SNAPSHOT: &str = r#"
  const _objectCreate = Object.create;
  const _defineProperty = Object.defineProperty;
  const _getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
  const _call = Function.prototype.call.bind(Function.prototype.call);
  const _WeakSet = WeakSet;
  const _Set = Set;
  const _TextEncoder = TextEncoder;
  const _encodeUtf8 = TextEncoder.prototype.encode;
  const _btoa = btoa;
  const _jsonStringify = JSON.stringify;
  const _encodeURIComponent = encodeURIComponent;
  const _getComputedStyle = getComputedStyle;
  const _MutationObserver = MutationObserver;
  const _DateNow = Date.now;
  const _setTimeout = setTimeout;
  const _MathMax = Math.max;
  const _String = String;
  const _fromCharCode = String.fromCharCode;
  const _fromCodePoint = String.fromCodePoint;
  const _strIncludes = String.prototype.includes;
  const _strSplit = String.prototype.split;
  const _strRepeat = String.prototype.repeat;
  const _strSlice = String.prototype.slice;
  const _strTrim = String.prototype.trim;
  const _strLocaleCompare = String.prototype.localeCompare;
  const _strCharCodeAt = String.prototype.charCodeAt;
  const _arrPush = Array.prototype.push;
  const _arrJoin = Array.prototype.join;
  const _arrSort = Array.prototype.sort;
  const _arrSome = Array.prototype.some;
  const _setAdd = Set.prototype.add;
  const _setForEach = Set.prototype.forEach;
  const _wsAdd = WeakSet.prototype.add;
  const _wsHas = WeakSet.prototype.has;
  const _docQuerySelector = Document.prototype.querySelector;
  const _docCreateElement = Document.prototype.createElement;
  const _nodeAppendChild = Node.prototype.appendChild;
  const _elemSetAttribute = Element.prototype.setAttribute;
  const _elemAddEventListener = Element.prototype.addEventListener;
  const _TEXT_NODE = Node.TEXT_NODE;
  const _ELEMENT_NODE = Node.ELEMENT_NODE;
  const _DOCUMENT_NODE = Node.DOCUMENT_NODE;
  const _doc = document;
  const _defineField = (obj, key, value) => _defineProperty(obj, key, {
    value,
    enumerable: true,
    configurable: true,
    writable: true,
  });
"#;

const PAGE_GUARD_BODY: &str = r#"
  const bytes = _call(_encodeUtf8, new _TextEncoder(), secret);
  const patterns = [secret];
  const replaceAll = (str, find, repl) => _call(_arrJoin, _call(_strSplit, str, find), repl);
  const wrapEncoded = (encoded, width, sep) => {
    if (!encoded) return '';
    let out = '';
    for (let i = 0; i < encoded.length; i += width) {
      if (i > 0) out += sep;
      out += _call(_strSlice, encoded, i, i + width);
    }
    return out;
  };
  const jsonStr = _jsonStringify(secret);
  if (typeof jsonStr === 'string') {
    if (bytes.length >= 4 && jsonStr.length >= 2) {
      const inner = _call(_strSlice, jsonStr, 1, -1);
      if (inner !== secret) _call(_arrPush, patterns, inner);
    }
    _call(_arrPush, patterns, jsonStr);
  }
  if (bytes.length >= 4) {
    let binary = '';
    for (let i = 0; i < bytes.length; i += 1) {
      binary += _fromCharCode(bytes[i]);
    }
    const b64 = _btoa(binary);
    let b64Unpadded = b64;
    while (b64Unpadded.length > 0 && b64Unpadded[b64Unpadded.length - 1] === '=') {
      b64Unpadded = _call(_strSlice, b64Unpadded, 0, -1);
    }
    const b64url = replaceAll(replaceAll(b64, '+', '-'), '/', '_');
    let b64urlUnpadded = b64url;
    while (b64urlUnpadded.length > 0 && b64urlUnpadded[b64urlUnpadded.length - 1] === '=') {
      b64urlUnpadded = _call(_strSlice, b64urlUnpadded, 0, -1);
    }
    const HEX_LOWER = '0123456789abcdef';
    const HEX_UPPER = '0123456789ABCDEF';
    let hex = '';
    let hexUpper = '';
    let pctUpper = '';
    let pctLower = '';
    let uriUpper = '';
    let uriLower = '';
    for (let i = 0; i < bytes.length; i += 1) {
      const b = bytes[i];
      const hLo = HEX_LOWER[b >> 4] + HEX_LOWER[b & 0x0f];
      const hHi = HEX_UPPER[b >> 4] + HEX_UPPER[b & 0x0f];
      hex += hLo;
      hexUpper += hHi;
      const isUnreserved =
        (b >= 0x41 && b <= 0x5a) || (b >= 0x61 && b <= 0x7a) ||
        (b >= 0x30 && b <= 0x39) || b === 0x2d || b === 0x2e || b === 0x5f || b === 0x7e;
      const isUriExtra = b === 0x21 || b === 0x27 || b === 0x28 || b === 0x29 || b === 0x2a;
      if (isUnreserved) {
        const ch = _fromCharCode(b);
        pctUpper += ch; pctLower += ch; uriUpper += ch; uriLower += ch;
      } else if (isUriExtra) {
        const ch = _fromCharCode(b);
        pctUpper += '%' + hHi; pctLower += '%' + hLo; uriUpper += ch; uriLower += ch;
      } else {
        pctUpper += '%' + hHi; pctLower += '%' + hLo; uriUpper += '%' + hHi; uriLower += '%' + hLo;
      }
    }
    let reversed = '';
    for (let i = secret.length - 1; i >= 0; i -= 1) {
      const c = _call(_strCharCodeAt, secret, i);
      if (c >= 0xdc00 && c <= 0xdfff && i > 0) {
        const prev = _call(_strCharCodeAt, secret, i - 1);
        if (prev >= 0xd800 && prev <= 0xdbff) {
          reversed += _call(_strSlice, secret, i - 1, i + 1);
          i -= 1;
          continue;
        }
      }
      reversed += _call(_strSlice, secret, i, i + 1);
    }
    const encList = [b64, b64Unpadded, b64url, b64urlUnpadded];
    const widths = [64, 76, 80];
    for (let e = 0; e < encList.length; e += 1) {
      for (let w = 0; w < widths.length; w += 1) {
        _call(_arrPush, patterns, wrapEncoded(encList[e], widths[w], '\n'));
        _call(_arrPush, patterns, wrapEncoded(encList[e], widths[w], '\r\n'));
      }
    }
    try { _call(_arrPush, patterns, _encodeURIComponent(secret)); } catch (_) {}
    _call(
      _arrPush,
      patterns,
      b64, b64Unpadded, b64url, b64urlUnpadded,
      hex, hexUpper, pctUpper, pctLower, uriUpper, uriLower, reversed
    );
  }
  const patternSet = new _Set();
  for (let i = 0; i < patterns.length; i += 1) {
    if (patterns[i]) _call(_setAdd, patternSet, patterns[i]);
  }
  const uniquePatterns = [];
  _call(_setForEach, patternSet, pattern => {
    _call(_arrPush, uniquePatterns, pattern);
  });
  _call(_arrSort, uniquePatterns, (a, b) => b.length - a.length || _call(_strLocaleCompare, a, b));
  const preferredReplacement = '[SECURE_CLIPBOARD_REDACTED]';
  let replacement = preferredReplacement;
  if (_call(_arrSome, uniquePatterns, pattern => _call(_strIncludes, replacement, pattern))) {
    for (let codePoint = 0xe000; codePoint <= 0xf8ff; codePoint += 1) {
      const candidate = _call(_strRepeat, _fromCodePoint(codePoint), 3);
      if (!_call(_arrSome, uniquePatterns, pattern =>
        _call(_strIncludes, candidate, pattern) || _call(_strIncludes, pattern, candidate))) {
        replacement = candidate;
        break;
      }
    }
  }
  let masked = 0;
  const maskValue = value => {
    const raw = _String(value);
    let output = raw;
    for (let i = 0; i < uniquePatterns.length; i += 1) {
      const pattern = uniquePatterns[i];
      if (_call(_strIncludes, output, pattern)) {
        output = replaceAll(output, pattern, replacement);
      }
    }
    if (output !== raw) masked += 1;
    return output;
  };
  const containsSensitiveValue = value => {
    const raw = _String(value);
    for (let i = 0; i < uniquePatterns.length; i += 1) {
      if (_call(_strIncludes, raw, uniquePatterns[i])) return true;
    }
    return false;
  };
  const pseudoMaskAttribute = 'data-secure-clipboard-pseudo-mask';
  const styledRoots = new _WeakSet();
  const cssReplacement = replaceAll(replaceAll(replacement, '\\', '\\\\'), '"', '\\"');
  const ensureGuardStyle = root => {
    if (!root || _call(_wsHas, styledRoots, root)) return;
    const styleDocument = root.nodeType === _DOCUMENT_NODE ? root : root.ownerDocument;
    if (!styleDocument) return;
    const style = _call(_docCreateElement, styleDocument, 'style');
    style.textContent =
      '[' + pseudoMaskAttribute + '~="before"]::before,' +
      '[' + pseudoMaskAttribute + '~="after"]::after {' +
      'content: "' + cssReplacement + '" !important;}';
    try {
      if (root.nodeType === _DOCUMENT_NODE) {
        _call(_nodeAppendChild, root.head || root.documentElement, style);
      } else if (typeof root.appendChild === 'function') {
        _call(_nodeAppendChild, root, style);
      }
      _call(_wsAdd, styledRoots, root);
    } catch (_) {}
  };
  const observedRoots = new _WeakSet();
  const guardedRealms = new _WeakSet();
  const guardExpiresAt = _DateNow() + guardTtlSeconds * 1000;
  let observeRoot;
  const installValueGuard = prototype => {
    if (!prototype) return;
    const descriptor = _getOwnPropertyDescriptor(prototype, 'value');
    if (!descriptor || typeof descriptor.get !== 'function' || typeof descriptor.set !== 'function') return;
    const baseSetter = descriptor.set;
    const wrapper = function(next) {
      const guarded = _DateNow() < guardExpiresAt ? maskValue(next) : next;
      return _call(baseSetter, this, guarded);
    };
    _defineProperty(prototype, 'value', {
      get: descriptor.get,
      set: wrapper,
      enumerable: descriptor.enumerable,
      configurable: descriptor.configurable,
    });
  };
  const installRealmGuards = realm => {
    if (!realm || _call(_wsHas, guardedRealms, realm)) return;
    _call(_wsAdd, guardedRealms, realm);
    installValueGuard(realm.HTMLInputElement && realm.HTMLInputElement.prototype);
    installValueGuard(realm.HTMLTextAreaElement && realm.HTMLTextAreaElement.prototype);
    const elementPrototype = realm.Element && realm.Element.prototype;
    const currentAttachShadow = elementPrototype && elementPrototype.attachShadow;
    if (elementPrototype && typeof currentAttachShadow === 'function') {
      const originalAttachShadow = currentAttachShadow;
      const wrapper = function(init) {
        const root = _call(originalAttachShadow, this, init);
        if (_DateNow() < guardExpiresAt) {
          try { observeRoot(root); } catch (_) {}
        }
        return root;
      };
      _defineProperty(elementPrototype, 'attachShadow', {
        value: wrapper,
        configurable: true,
        enumerable: false,
        writable: true,
      });
    }
  };
  const copyList = list => {
    const out = [];
    if (!list) return out;
    for (let i = 0; i < list.length; i += 1) {
      _call(_arrPush, out, list[i]);
    }
    return out;
  };
  const scrubNode = node => {
    if (!node) return;
    if (node.nodeType === _TEXT_NODE) {
      const next = maskValue(node.data || '');
      if (next !== node.data) node.data = next;
      return;
    }
    if (node.nodeType === _ELEMENT_NODE) {
      const attrs = copyList(node.attributes);
      for (let i = 0; i < attrs.length; i += 1) {
        const attribute = attrs[i];
        const next = maskValue(attribute.value);
        if (next !== attribute.value) _call(_elemSetAttribute, node, attribute.name, next);
      }
      if (typeof node.value === 'string') {
        const next = maskValue(node.value);
        if (next !== node.value) node.value = next;
      }
      const pseudoMatches = [];
      const pseudos = ['::before', '::after'];
      for (let i = 0; i < pseudos.length; i += 1) {
        const pseudo = pseudos[i];
        try {
          if (containsSensitiveValue(_getComputedStyle(node, pseudo).content || '')) {
            _call(_arrPush, pseudoMatches, _call(_strSlice, pseudo, 2));
          }
        } catch (_) {}
      }
      if (pseudoMatches.length > 0) {
        _call(_elemSetAttribute, node, pseudoMaskAttribute, _call(_arrJoin, pseudoMatches, ' '));
      }
      if (node.shadowRoot) observeRoot(node.shadowRoot);
      if (node.tagName === 'IFRAME') {
        try { if (node.contentDocument) observeRoot(node.contentDocument); } catch (_) {}
        _call(_elemAddEventListener, node, 'load', () => {
          try { if (node.contentDocument) observeRoot(node.contentDocument); } catch (_) {}
        }, { once: true });
      }
    }
    const children = copyList(node.childNodes);
    for (let i = 0; i < children.length; i += 1) scrubNode(children[i]);
    if (node.nodeType === _ELEMENT_NODE && node.childNodes && node.childNodes.length > 1 &&
        containsSensitiveValue(node.textContent || '')) {
      node.textContent = maskValue(node.textContent || '');
    }
  };
  observeRoot = root => {
    if (!root || _call(_wsHas, observedRoots, root)) return;
    _call(_wsAdd, observedRoots, root);
    ensureGuardStyle(root);
    try { installRealmGuards(root.defaultView || (root.ownerDocument && root.ownerDocument.defaultView)); } catch (_) {}
    scrubNode(root);
    const RealmMutationObserver = (root.defaultView && root.defaultView.MutationObserver) ||
      (root.ownerDocument && root.ownerDocument.defaultView && root.ownerDocument.defaultView.MutationObserver) ||
      _MutationObserver;
    const observer = new RealmMutationObserver(mutations => {
      for (let i = 0; i < mutations.length; i += 1) {
        const mutation = mutations[i];
        if (mutation.type === 'characterData' || mutation.type === 'attributes') scrubNode(mutation.target);
        else {
          const added = copyList(mutation.addedNodes);
          for (let j = 0; j < added.length; j += 1) scrubNode(added[j]);
        }
      }
    });
    observer.observe(root, { subtree: true, childList: true, characterData: true, attributes: true });
    _setTimeout(() => observer.disconnect(), _MathMax(1, guardTtlSeconds * 1000));
  };
  observeRoot(_doc);
  let residual = 0;
  const inspectNode = node => {
    if (!node) return;
    if (node.nodeType === _TEXT_NODE && containsSensitiveValue(node.data || '')) residual += 1;
    if (node.nodeType === _ELEMENT_NODE) {
      const attrs = copyList(node.attributes);
      for (let i = 0; i < attrs.length; i += 1) {
        if (containsSensitiveValue(attrs[i].value)) residual += 1;
      }
      if (typeof node.value === 'string' && containsSensitiveValue(node.value)) residual += 1;
      const pseudos = ['::before', '::after'];
      for (let i = 0; i < pseudos.length; i += 1) {
        try { if (containsSensitiveValue(_getComputedStyle(node, pseudos[i]).content || '')) residual += 1; } catch (_) {}
      }
      if (node.shadowRoot) inspectNode(node.shadowRoot);
      if (node.tagName === 'IFRAME') {
        try { if (node.contentDocument) inspectNode(node.contentDocument); } catch (_) {}
      }
      if (node.childNodes && node.childNodes.length > 1 && containsSensitiveValue(node.textContent || '')) residual += 1;
    }
    const children = copyList(node.childNodes);
    for (let i = 0; i < children.length; i += 1) inspectNode(children[i]);
  };
  inspectNode(_doc);
  const guardResult = _objectCreate(null);
  _defineField(guardResult, 'guarded', residual === 0);
  _defineField(guardResult, 'masked', masked);
  _defineField(guardResult, 'residual', residual);
  _defineField(guardResult, 'guardNonce', guardNonce);
  return guardResult;
"#;

fn validate_guard_nonce(nonce: &str) -> Result<(), String> {
    if !(16..=128).contains(&nonce.len()) || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid guardNonce: expected 16..=128 ASCII hex characters".to_string());
    }
    Ok(())
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
}

fn is_ident_part(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn is_line_terminator(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_regex_preceding_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "typeof"
            | "void"
            | "delete"
            | "in"
            | "instanceof"
            | "new"
            | "throw"
            | "case"
            | "else"
            | "do"
    )
}

fn is_disallowed_top_level_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "throw"
            | "break"
            | "continue"
            | "var"
            | "let"
            | "const"
            | "if"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "try"
            | "catch"
            | "finally"
            | "import"
            | "export"
            | "debugger"
    )
}

/// Lexes a caller-supplied JS extraction expression to verify balanced delimiters,
/// closed strings/templates/comments/regex literals, and no top-level statement
/// separators or control-flow breakout keywords that could escape the outer wrapper.
fn validate_extraction_expression(expr: &str) -> Result<(), String> {
    if expr.trim().is_empty() {
        return Err("Guarded extraction expression must be non-empty".to_string());
    }

    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0usize;
    let mut stack: Vec<char> = Vec::new();
    let mut can_start_regex = true;
    let mut after_dot = false;
    let mut in_template = false;

    while i < chars.len() {
        if in_template {
            match chars[i] {
                '\\' => {
                    if i + 1 >= chars.len() {
                        return Err("Unterminated escape in template literal".to_string());
                    }
                    i += 2;
                }
                '`' => {
                    in_template = false;
                    can_start_regex = false;
                    after_dot = false;
                    i += 1;
                }
                '$' if i + 1 < chars.len() && chars[i + 1] == '{' => {
                    in_template = false;
                    stack.push('T');
                    can_start_regex = true;
                    after_dot = false;
                    i += 2;
                }
                _ => i += 1,
            }
            continue;
        }

        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && !is_line_terminator(chars[i]) {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            let mut closed = false;
            while i + 1 < chars.len() {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("Unterminated block comment in extraction expression".to_string());
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                let c = chars[i];
                if c == '\\' {
                    if i + 1 >= chars.len() {
                        return Err("Unterminated escape in string literal".to_string());
                    }
                    i += 2;
                    continue;
                }
                if c == '\n' || c == '\r' {
                    return Err("Unterminated string literal in extraction expression".to_string());
                }
                i += 1;
                if c == quote {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err("Unterminated string literal in extraction expression".to_string());
            }
            can_start_regex = false;
            after_dot = false;
            continue;
        }
        if ch == '`' {
            in_template = true;
            i += 1;
            continue;
        }
        if ch == '/' && can_start_regex {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < chars.len() {
                let c = chars[i];
                if c == '\\' {
                    if i + 1 >= chars.len() {
                        return Err("Unterminated escape in regex literal".to_string());
                    }
                    i += 2;
                    continue;
                }
                if is_line_terminator(c) {
                    return Err("Unterminated regex literal in extraction expression".to_string());
                }
                if c == '[' {
                    in_class = true;
                } else if c == ']' {
                    in_class = false;
                } else if c == '/' && !in_class {
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("Unterminated regex literal in extraction expression".to_string());
            }
            can_start_regex = false;
            after_dot = false;
            continue;
        }
        match ch {
            '(' => {
                stack.push(')');
                can_start_regex = true;
                after_dot = false;
                i += 1;
            }
            '[' => {
                stack.push(']');
                can_start_regex = true;
                after_dot = false;
                i += 1;
            }
            '{' => {
                stack.push('}');
                can_start_regex = true;
                after_dot = false;
                i += 1;
            }
            ')' | ']' | '}' => {
                match stack.pop() {
                    Some('T') if ch == '}' => {
                        in_template = true;
                    }
                    Some(expected) if expected == ch => {
                        can_start_regex = false;
                        after_dot = false;
                    }
                    _ => {
                        return Err(format!(
                            "Unbalanced delimiter '{ch}' in extraction expression"
                        ));
                    }
                }
                i += 1;
            }
            ';' => {
                if stack.is_empty() {
                    return Err(
                        "Top-level ';' is disallowed in guarded extraction expression".to_string(),
                    );
                }
                can_start_regex = true;
                after_dot = false;
                i += 1;
            }
            '.' => {
                after_dot = true;
                can_start_regex = false;
                i += 1;
            }
            '+' if chars.get(i + 1) == Some(&'+') => {
                // Keep `can_start_regex` unchanged: postfix `x++` leaves it false so a
                // following `/` is parsed as division, while prefix `++x` leaves it true.
                after_dot = false;
                i += 2;
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                after_dot = false;
                i += 2;
            }
            ',' | ':' | '?' | '=' | '!' | '&' | '|' | '^' | '~' | '+' | '-' | '*' | '%' | '<'
            | '>' | '/' => {
                can_start_regex = true;
                after_dot = false;
                i += 1;
            }
            c if is_ident_start(c) => {
                let start = i;
                i += 1;
                while i < chars.len() && is_ident_part(chars[i]) {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                if stack.is_empty() && !after_dot && is_disallowed_top_level_keyword(&ident) {
                    return Err(format!(
                        "Top-level keyword '{ident}' is disallowed in guarded extraction expression"
                    ));
                }
                can_start_regex = !after_dot && is_regex_preceding_keyword(&ident);
                after_dot = false;
            }
            c if c.is_ascii_digit() => {
                i += 1;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
                {
                    i += 1;
                }
                can_start_regex = false;
                after_dot = false;
            }
            _ => {
                can_start_regex = false;
                after_dot = false;
                i += 1;
            }
        }
    }

    if in_template {
        return Err("Unterminated template literal in extraction expression".to_string());
    }
    if !stack.is_empty() {
        return Err("Unbalanced delimiters in guarded extraction expression".to_string());
    }
    Ok(())
}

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

/// Builds the fused extraction + page-mask JS expression with an explicit caller-verified `guard_nonce`.
pub fn build_guarded_extraction_expression_with_nonce(
    params: &Map<String, Value>,
    guard_nonce: &str,
) -> Result<String, String> {
    validate_guard_nonce(guard_nonce)?;
    let ttl_seconds = validate_guard_ttl(params.get("ttlSeconds"))?;
    let extraction = if params.get("trapClipboard") == Some(&Value::Bool(true)) {
        return Err(
            "trapClipboard is disabled because page-level interception cannot guarantee OS clipboard isolation; use selector or expression"
                .to_string(),
        );
    } else if let Some(expr) = params.get("expression").and_then(Value::as_str) {
        validate_extraction_expression(expr)?;
        format!("secret = await (async () => (\n{expr}\n))();")
    } else if let Some(selector) = params.get("selector").and_then(Value::as_str) {
        let quoted_selector =
            serde_json::to_string(selector).map_err(|e| format!("Invalid selector: {e}"))?;
        format!(
            "const element = _call(_docQuerySelector, _doc, {quoted_selector});\nsecret = element && (element.value || element.innerText || element.textContent);"
        )
    } else {
        return Err(
            "Guarded extraction requires selector or expression; clipboard trapping is disabled"
                .to_string(),
        );
    };
    let quoted_nonce =
        serde_json::to_string(guard_nonce).map_err(|e| format!("Invalid guardNonce: {e}"))?;

    Ok(format!(
        r#"(async () => {{
    {GUARD_INTRINSICS_SNAPSHOT}
    let secret = null;
    try {{ {extraction} }} catch (_) {{
      const errOut = _objectCreate(null);
      _defineField(errOut, 'beforeSecret', true);
      return errOut;
    }}
    if (typeof secret !== 'string' || _call(_strTrim, secret).length === 0) {{
      const errOut = _objectCreate(null);
      _defineField(errOut, 'beforeSecret', true);
      return errOut;
    }}
    let guard;
    try {{ guard = ((secret, guardTtlSeconds, guardNonce) => {{ {PAGE_GUARD_BODY} }})(secret, {ttl_seconds}, {quoted_nonce}); }}
    catch (_) {{
      guard = _objectCreate(null);
      _defineField(guard, 'guarded', false);
      _defineField(guard, 'masked', 0);
      _defineField(guard, 'residual', 1);
    }}
    const out = _objectCreate(null);
    _defineField(out, 'secret', secret);
    _defineField(out, 'guard', guard);
    return out;
  }})()"#
    ))
}

/// Builds the fused extraction + page-mask JS expression for `extractSecretGuarded`.
pub fn build_guarded_extraction_expression(params: &Map<String, Value>) -> Result<String, String> {
    let nonce_bytes = crate::pqc::primitives::random_bytes::<16>().map_err(|e| e.to_string())?;
    let nonce = crate::pqc::primitives::encode_hex(&*nonce_bytes);
    build_guarded_extraction_expression_with_nonce(params, &nonce)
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
    const _doc = document;
    const _createElement = Document.prototype.createElement;
    const _querySelector = Document.prototype.querySelector;
    const _getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
    const _appendChild = Node.prototype.appendChild;
    const _removeChild = Node.prototype.removeChild;
    const _setAttribute = Element.prototype.setAttribute;
    const _call = Function.prototype.call.bind(Function.prototype.call);
    const _objectCreate = Object.create;
    const _defineProperty = Object.defineProperty;
    const result = injected => {{
      const out = _objectCreate(null);
      _defineProperty(out, 'injected', {{ value: injected, enumerable: true, configurable: true, writable: true }});
      return out;
    }};
    const secretValue = {quoted_value};
    try {{
      const element = _call(_querySelector, _doc, {quoted_selector});
      if (!element || !(element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement)) {{
        return result(false);
      }}
      const isTextArea = element instanceof HTMLTextAreaElement;
      const view = element.ownerDocument && element.ownerDocument.defaultView;
      const prototype = isTextArea
        ? view.HTMLTextAreaElement.prototype
        : view.HTMLInputElement.prototype;
      const descriptor = _getOwnPropertyDescriptor(prototype, 'value');
      let setter = descriptor && descriptor.set;
      const targetDoc = element.ownerDocument || _doc;
      if (targetDoc && targetDoc.documentElement) {{
        let probeFrame = null;
        try {{
          probeFrame = _call(_createElement, targetDoc, 'iframe');
          _call(_setAttribute, probeFrame, 'aria-hidden', 'true');
          probeFrame.style.cssText = 'position:fixed;width:0;height:0;border:0;visibility:hidden;pointer-events:none;';
          _call(_appendChild, targetDoc.documentElement, probeFrame);
          const frameWin = probeFrame.contentWindow;
          const nativeProto = frameWin && (isTextArea
            ? frameWin.HTMLTextAreaElement.prototype
            : frameWin.HTMLInputElement.prototype);
          const nativeDesc = nativeProto && _getOwnPropertyDescriptor(nativeProto, 'value');
          if (nativeDesc && typeof nativeDesc.set === 'function') {{
            setter = nativeDesc.set;
          }}
        }} catch (_) {{}}
        finally {{
          if (probeFrame && probeFrame.parentNode) {{
            try {{ _call(_removeChild, probeFrame.parentNode, probeFrame); }} catch (_) {{}}
          }}
        }}
      }}
      if (typeof setter !== 'function') return result(false);
      element.focus();
      _call(setter, element, secretValue);
      element.dispatchEvent(new Event('input', {{ bubbles: true }}));
      element.dispatchEvent(new Event('change', {{ bubbles: true }}));
      return result(element.value === secretValue);
    }} catch (_) {{
      return result(false);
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

const MAX_SENSITIVE_STRIP_DEPTH: usize = 16;

fn strip_sensitive_value(value: Value, depth: usize) -> Value {
    match value {
        Value::Object(mut map) => {
            map.remove("sensitive");
            map.remove("guardValue");
            map.remove("guardTtlSeconds");
            if depth >= MAX_SENSITIVE_STRIP_DEPTH {
                // Fail closed when nested batch containers exceed the inspection cap.
                map.remove("actions");
                map.remove("commands");
                return Value::Object(map);
            }
            if let Some(actions) = map.remove("actions") {
                map.insert(
                    "actions".to_string(),
                    strip_sensitive_array(actions, depth + 1),
                );
            }
            if let Some(commands) = map.remove("commands") {
                map.insert(
                    "commands".to_string(),
                    strip_sensitive_array(commands, depth + 1),
                );
            }
            Value::Object(map)
        }
        other => other,
    }
}

fn strip_sensitive_array(value: Value, depth: usize) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| strip_sensitive_value(item, depth))
                .collect(),
        ),
        other => other,
    }
}

/// Strips reserved internal sensitive fields recursively from external IPC/relay requests before forwarding to Chrome.
pub fn strip_internal_sensitive_params(params: &Map<String, Value>) -> Map<String, Value> {
    let Value::Object(sanitized) = strip_sensitive_value(Value::Object(params.clone()), 0) else {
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

    pub fn active_count(&mut self) -> usize {
        self.remove_expired(Instant::now());
        self.guards.len()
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
