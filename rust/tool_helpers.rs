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

/// Returns `true` when a request must never leave local Native Messaging IPC
/// (guarded secret operations, host diagnostics, or explicit `sensitive: true`).
pub fn is_native_only_request(action: &str, params: &Map<String, Value>) -> bool {
    if matches!(
        action,
        "extractSecretGuarded"
            | "injectSecretGuarded"
            | "preflightSecretTarget"
            | "hostPing"
            | "hostStatus"
    ) || params.get("sensitive") == Some(&Value::Bool(true))
    {
        return true;
    }
    let items = params
        .get("actions")
        .and_then(Value::as_array)
        .or_else(|| params.get("commands").and_then(Value::as_array));
    let Some(items) = items else {
        return false;
    };
    items.iter().any(|item| {
        item.as_object().is_some_and(|obj| {
            matches!(
                obj.get("action").and_then(Value::as_str),
                Some(
                    "extractSecretGuarded"
                        | "injectSecretGuarded"
                        | "preflightSecretTarget"
                        | "hostPing"
                        | "hostStatus"
                )
            ) || obj.get("sensitive") == Some(&Value::Bool(true))
        })
    })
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

          document.querySelectorAll('h1, h2, h3, h4, h5, h6').forEach(h => {{
            const level = parseInt(h.tagName[1]);
            if (level <= maxDepth && h.offsetParent) {{
              result.headings.push({{ level, text: h.innerText.trim().substring(0, 200) }});
              totalLen += h.innerText.length;
            }}
          }});

          const textBlocks = [];
          const blockSelectors = 'p, li, blockquote, dt, dd, figcaption, td, th, .content, .text, .description';
          document.querySelectorAll(blockSelectors).forEach(el => {{
            if (el.offsetParent && !el.closest('script, style, noscript, .chrome-controller-overlay-root')) {{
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
              if (a.offsetParent && a.innerText.trim()) {{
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
            document.querySelectorAll('table').forEach(t => {{
              if (t.offsetParent) {{
                const rows = [];
                t.querySelectorAll('tr').forEach(tr => {{
                  const cells = [];
                  tr.querySelectorAll('td, th').forEach(cell => {{ cells.push(cell.innerText.trim().substring(0, 200)); }});
                  if (cells.length > 0) rows.push(cells);
                  if (rows.length >= 20) return;
                }});
                if (rows.length > 0 && rows.length <= 50) {{ result.tables.push(rows); totalLen += rows.length * 100; }}
              }}
            }});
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
          const selectors = [
            '[class*="card"], [class*="item"], [class*="result"], [class*="post"]',
            '[class*="listing"], [class*="entry"], [class*="job"], [class*="vacancy"]',
            '[class*="product"], [class*="review"], [class*="comment"], [class*="article"]'
          ].join(',');

          document.querySelectorAll(selectors).forEach(el => {{
            if (!el.offsetParent || el.closest('.chrome-controller-overlay-root')) return;
            const text = el.innerText.trim();
            if (text.length < {min_len}) return;
            const cls = typeof el.className === 'string' ? el.className : '';
            const key = cls + ':' + text.substring(0, 40);
            if (seen.has(key)) return;
            seen.add(key);
            const links = [];
            el.querySelectorAll('a[href]').forEach(a => {{
              links.push({{ text: a.innerText.trim().substring(0, 100), href: a.getAttribute('href') }});
            }});
            regions.push({{ class: cls, text: text.substring(0, {max_text_len}), links: links.slice(0, 3) }});
            if (regions.length >= {max_results}) return;
          }});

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

/// Builds the sequential batch payload for `chrome_mouse`.
pub fn build_mouse_batch(args: &Map<String, Value>) -> Map<String, Value> {
    let tab_id = args.get("tabId").cloned().unwrap_or(Value::Null);
    let x = args.get("x").cloned().unwrap_or(Value::Null);
    let y = args.get("y").cloned().unwrap_or(Value::Null);
    let mouse_type = args
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| args.get("action").and_then(Value::as_str))
        .unwrap_or("click");
    let button = args
        .get("button")
        .and_then(Value::as_str)
        .unwrap_or(if mouse_type == "move" { "none" } else { "left" });
    let click_count = args
        .get("clickCount")
        .and_then(Value::as_u64)
        .filter(|&c| c > 0)
        .unwrap_or(1);

    let event = |command_params: Value| {
        json!({
            "action": "sendCommand",
            "tabId": tab_id,
            "method": "Input.dispatchMouseEvent",
            "commandParams": command_params,
        })
    };

    let move_ev = event(json!({ "type": "mouseMoved", "x": x, "y": y, "button": "none" }));
    let press_ev = event(json!({
        "type": "mousePressed",
        "x": x,
        "y": y,
        "button": button,
        "clickCount": click_count
    }));
    let release_ev = event(json!({
        "type": "mouseReleased",
        "x": x,
        "y": y,
        "button": button,
        "clickCount": click_count
    }));

    let mut actions = Vec::with_capacity(4);
    actions.push(json!({ "action": "ensureDebugger", "tabId": tab_id }));
    match mouse_type {
        "move" => actions.push(move_ev),
        "press" => actions.push(press_ev),
        "release" => actions.push(release_ev),
        _ => {
            actions.push(move_ev);
            actions.push(press_ev);
            actions.push(release_ev);
        }
    }

    let mut out = Map::new();
    out.insert("mode".to_string(), json!("sequential"));
    if let Some(profile_id) = args.get("profileId").filter(|v| !v.is_null()) {
        out.insert("profileId".to_string(), profile_id.clone());
    }
    out.insert("actions".to_string(), Value::Array(actions));
    out
}
