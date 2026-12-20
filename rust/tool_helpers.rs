//! Shared helpers for tool batch construction, page extraction expressions,
//! and native-only sensitive request detection.

use serde_json::{json, Map, Value};

/// Coerces finite numeric JSON values, falling back to `fallback` otherwise.
pub fn finite_number_or_default(value: Option<&Value>, fallback: f64) -> f64 {
    match value.and_then(Value::as_f64) {
        Some(n) if n.is_finite() => n,
        _ => fallback,
    }
}

fn js_number_literal(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        format!("{:.0}", n)
    } else {
        n.to_string()
    }
}

const MAX_NATIVE_ONLY_DEPTH: usize = 16;

fn is_native_only_action(action: &str) -> bool {
    matches!(
        action,
        "extractSecretGuarded"
            | "injectSecretGuarded"
            | "preflightSecretTarget"
            | "hostPing"
            | "hostStatus"
    )
}

fn map_is_native_only(params: &Map<String, Value>, depth: usize) -> bool {
    if params
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(is_native_only_action)
        || params.get("sensitive") == Some(&Value::Bool(true))
        || params.contains_key("guardValue")
    {
        return true;
    }
    if depth >= MAX_NATIVE_ONLY_DEPTH {
        // Fail closed when nested batch containers exceed the inspection cap.
        return params.contains_key("actions") || params.contains_key("commands");
    }
    for key in ["actions", "commands"] {
        if let Some(Value::Array(items)) = params.get(key) {
            for item in items {
                if let Some(obj) = item.as_object() {
                    if map_is_native_only(obj, depth + 1) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Returns `true` when a request must never leave local Native Messaging IPC
/// (guarded secret operations, host diagnostics, `guardValue`, or explicit `sensitive: true`).
pub fn is_native_only_request(action: &str, params: &Map<String, Value>) -> bool {
    if is_native_only_action(action) {
        return true;
    }
    map_is_native_only(params, 0)
}

/// Builds the page-evaluation JS expression for `chrome_extract_content`.
pub fn build_extract_content_expression(params: &Map<String, Value>) -> String {
    let max_depth = js_number_literal(finite_number_or_default(params.get("maxDepth"), 3.0));
    let raw_max_len = finite_number_or_default(params.get("maxLength"), 15_000.0);
    let untruncated = matches!(params.get("untruncated"), Some(Value::Bool(true)));
    let max_length = js_number_literal(if untruncated {
        1_000_000.0
    } else {
        raw_max_len
    });
    let include_links = params.get("includeLinks") != Some(&Value::Bool(false));
    let include_tables = params.get("includeTables") != Some(&Value::Bool(false));

    format!(
        r#"(() => {{
          const maxDepth = {max_depth};
          const maxLength = {max_length};
          const includeLinks = {include_links};
          const includeTables = {include_tables};

          const result = {{ headings: [], sections: [], links: [], tables: [] }};
          let totalLen = 0;

          const isVisible = el => {{
            if (!el) return false;
            const rect = typeof el.getBoundingClientRect === 'function' ? el.getBoundingClientRect() : null;
            if (!rect) return Boolean(el.offsetParent);
            if (rect.width <= 0 || rect.height <= 0) return false;
            const style = typeof window !== 'undefined' && typeof window.getComputedStyle === 'function'
              ? window.getComputedStyle(el)
              : (typeof getComputedStyle === 'function' ? getComputedStyle(el) : null);
            if (style && (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse')) {{
              return false;
            }}
            return true;
          }};

          document.querySelectorAll('h1, h2, h3, h4, h5, h6').forEach(h => {{
            const level = parseInt(h.tagName[1]);
            if (level <= maxDepth && isVisible(h)) {{
              result.headings.push({{ level, text: h.innerText.trim().substring(0, 200) }});
              totalLen += h.innerText.length;
            }}
          }});

          const textBlocks = [];
          const blockSelectors = 'p, li, blockquote, dt, dd, figcaption, td, th, .content, .text, .description';
          document.querySelectorAll(blockSelectors).forEach(el => {{
            if (isVisible(el) && !el.closest('script, style, noscript, .chrome-controller-overlay-root')) {{
              const text = el.innerText.trim();
              if (text.length > 10) textBlocks.push(text);
            }}
          }});

          const seen = new Set();
          textBlocks.forEach(text => {{
            const key = text.substring(0, 50);
            if (!seen.has(key) && text.length <= 500) {{
              seen.add(key);
              result.sections.push(text.substring(0, 500));
              totalLen += text.length;
            }}
          }});

          if (includeLinks) {{
            document.querySelectorAll('a[href]').forEach(a => {{
              if (isVisible(a) && a.innerText.trim()) {{
                const text = a.innerText.trim().substring(0, 150);
                const href = a.getAttribute('href') || '';
                if (!seen.has('l:' + href.substring(0, 30))) {{
                  seen.add('l:' + href.substring(0, 30));
                  result.links.push({{ text, href }});
                  totalLen += text.length + href.length;
                }}
              }}
            }});
          }}

          if (includeTables) {{
            for (const t of document.querySelectorAll('table')) {{
              if (isVisible(t)) {{
                const rows = [];
                for (const tr of t.querySelectorAll('tr')) {{
                  const cells = [];
                  for (const cell of tr.querySelectorAll('td, th')) {{ cells.push(cell.innerText.trim().substring(0, 200)); }}
                  if (cells.length > 0) rows.push(cells);
                  if (rows.length >= 20) break;
                }}
                if (rows.length > 0 && rows.length <= 50) {{ result.tables.push(rows); totalLen += rows.length * 100; }}
              }}
            }}
          }}

          if (totalLen > maxLength) {{
            result.sections = result.sections.filter(s => s.length < 200);
            result.links = result.links.slice(0, 10);
          }}

          return result;
        }})()"#
    )
}

/// Builds the page-evaluation JS expression for `chrome_extract_regions`.
pub fn build_extract_regions_expression(params: &Map<String, Value>) -> String {
    let min_len = js_number_literal(finite_number_or_default(params.get("minTextLength"), 30.0));
    let max_results = js_number_literal(finite_number_or_default(params.get("maxResults"), 50.0));
    let max_text_len = if matches!(params.get("untruncated"), Some(Value::Bool(true))) {
        5000
    } else {
        500
    };

    format!(
        r#"(() => {{
          const regions = [];
          const seen = new Set();
          if ({max_results} <= 0) return regions;
          const selectors = [
            '[class*="card"], [class*="item"], [class*="result"], [class*="post"]',
            '[class*="listing"], [class*="entry"], [class*="job"], [class*="vacancy"]',
            '[class*="product"], [class*="review"], [class*="comment"], [class*="article"]'
          ].join(',');

          const isVisible = el => {{
            if (!el) return false;
            const rect = typeof el.getBoundingClientRect === 'function' ? el.getBoundingClientRect() : null;
            if (!rect) return Boolean(el.offsetParent);
            if (rect.width <= 0 || rect.height <= 0) return false;
            const style = typeof window !== 'undefined' && typeof window.getComputedStyle === 'function'
              ? window.getComputedStyle(el)
              : (typeof getComputedStyle === 'function' ? getComputedStyle(el) : null);
            if (style && (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse')) {{
              return false;
            }}
            return true;
          }};

          for (const el of document.querySelectorAll(selectors)) {{
            if (!isVisible(el) || el.closest('.chrome-controller-overlay-root')) continue;
            const text = el.innerText.trim();
            if (text.length < {min_len}) continue;
            const cls = typeof el.className === 'string' ? el.className : '';
            const key = cls + ':' + text.substring(0, 40);
            if (seen.has(key)) continue;
            seen.add(key);
            const links = [];
            for (const a of el.querySelectorAll('a[href]')) {{
              links.push({{ text: a.innerText.trim().substring(0, 100), href: a.getAttribute('href') }});
            }}
            regions.push({{ class: cls, text: text.substring(0, {max_text_len}), links: links.slice(0, 3) }});
            if (regions.length >= {max_results}) break;
          }}

          return regions;
        }})()"#
    )
}

/// Builds the sequential batch payload for `chrome_type_text`.
pub fn build_type_text_batch(args: &Map<String, Value>) -> Map<String, Value> {
    let tab_id = args.get("tabId").cloned().unwrap_or(Value::Null);
    let text = args.get("text").cloned().unwrap_or(Value::Null);
    let instant = matches!(args.get("instant"), Some(Value::Bool(true)));
    let typing_delay_ms = args
        .get("typingDelayMs")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!(50));
    let sound = args.get("sound") != Some(&Value::Bool(false));

    let mut out = Map::new();
    out.insert("mode".to_string(), json!("sequential"));
    if let Some(profile_id) = args.get("profileId").filter(|v| !v.is_null()) {
        out.insert("profileId".to_string(), profile_id.clone());
    }
    out.insert(
        "actions".to_string(),
        json!([
            { "action": "ensureDebugger", "tabId": tab_id },
            {
                "action": "sendCommand",
                "tabId": tab_id,
                "method": "Input.insertText",
                "commandParams": {
                    "text": text,
                    "animateTyping": !instant,
                    "typingDelayMs": typing_delay_ms,
                    "sound": sound,
                }
            }
        ]),
    );
    out
}

fn parse_mouse_action_field(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<&'static str>, String> {
    let Some(raw) = args.get(key) else {
        return Ok(None);
    };
    let Some(s) = raw.as_str() else {
        return Err(format!("chrome_mouse '{key}' must be a string"));
    };
    match s {
        "move" => Ok(Some("move")),
        "press" => Ok(Some("press")),
        "release" => Ok(Some("release")),
        "click" => Ok(Some("click")),
        other => Err(format!(
            "Invalid mouse {key} \"{other}\"; expected one of: move, press, release, click"
        )),
    }
}

/// Builds the sequential batch payload for `chrome_mouse`, rejecting invalid actions or parameters.
pub fn build_mouse_batch(args: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let raw_type = parse_mouse_action_field(args, "type")?;
    let raw_action = parse_mouse_action_field(args, "action")?;
    if let (Some(t), Some(a)) = (raw_type, raw_action) {
        if t != a {
            return Err(format!("Conflicting mouse type \"{t}\" and action \"{a}\""));
        }
    }
    let mouse_type = raw_type.or(raw_action).ok_or_else(|| {
        "Mouse action/type is required and must be one of: move, press, release, click".to_string()
    })?;

    let x_val = args
        .get("x")
        .filter(|v| v.as_f64().is_some_and(f64::is_finite))
        .cloned()
        .ok_or_else(|| "Mouse coordinate 'x' must be a finite number".to_string())?;
    let y_val = args
        .get("y")
        .filter(|v| v.as_f64().is_some_and(f64::is_finite))
        .cloned()
        .ok_or_else(|| "Mouse coordinate 'y' must be a finite number".to_string())?;

    let button = match args.get("button") {
        None | Some(Value::Null) => {
            if mouse_type == "move" {
                "none"
            } else {
                "left"
            }
        }
        Some(v) => match v.as_str() {
            Some("none") => "none",
            Some("left") => "left",
            Some("middle") => "middle",
            Some("right") => "right",
            _ => {
                return Err("Mouse 'button' must be one of: none, left, middle, right".to_string());
            }
        },
    };

    let click_count = match args.get("clickCount") {
        None | Some(Value::Null) => 1u64,
        Some(v) => crate::chrome_wait::json_safe_u64(v)
            .filter(|&c| c >= 1)
            .ok_or_else(|| "Mouse 'clickCount' must be a positive integer".to_string())?,
    };

    let tab_id = args.get("tabId").cloned().unwrap_or(Value::Null);

    let event = |command_params: Value| {
        json!({
            "action": "sendCommand",
            "tabId": tab_id,
            "method": "Input.dispatchMouseEvent",
            "commandParams": command_params,
        })
    };

    let move_ev = event(json!({ "type": "mouseMoved", "x": x_val, "y": y_val, "button": "none" }));
    let press_ev = event(json!({
        "type": "mousePressed",
        "x": x_val,
        "y": y_val,
        "button": button,
        "clickCount": click_count
    }));
    let release_ev = event(json!({
        "type": "mouseReleased",
        "x": x_val,
        "y": y_val,
        "button": button,
        "clickCount": click_count
    }));

    let mut actions = Vec::with_capacity(4);
    actions.push(json!({ "action": "ensureDebugger", "tabId": tab_id }));
    match mouse_type {
        "move" => actions.push(move_ev),
        "press" => actions.push(press_ev),
        "release" => actions.push(release_ev),
        "click" => {
            actions.push(move_ev);
            actions.push(press_ev);
            actions.push(release_ev);
        }
        other => {
            return Err(format!(
                "Invalid mouse action \"{other}\"; expected one of: move, press, release, click"
            ));
        }
    }

    let mut out = Map::new();
    out.insert("mode".to_string(), json!("sequential"));
    if let Some(profile_id) = args.get("profileId").filter(|v| !v.is_null()) {
        out.insert("profileId".to_string(), profile_id.clone());
    }
    out.insert("actions".to_string(), Value::Array(actions));
    Ok(out)
}
