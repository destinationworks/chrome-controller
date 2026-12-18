//! Exhaustive timeout budget and strict ordering tests for `chrome_wait`.

use chrome_controller::chrome_wait::*;
use serde_json::{json, Map, Value};

fn map_from(val: Value) -> Map<String, Value> {
    val.as_object().cloned().unwrap()
}

fn assert_ordering(action: &str, params: &Map<String, Value>) {
    let cw = chrome_wait_ms(action, params).expect("chrome_wait_ms must succeed");
    let pf = peer_forward_timeout_ms(action, params);
    let rb = routed_request_budget_ms(action, params);
    let ic = ipc_client_timeout_ms(action, params);
    assert!(
        cw < pf && pf < rb && rb < ic,
        "Expected chromeWait({cw}) < peerForward({pf}) < routedBudget({rb}) < ipcClient({ic}) for action={action}"
    );
}

#[test]
fn routing_constants_match_pr30_parity() {
    assert_eq!(ROUTING_PROBE_WAIT_MS, DEFAULT_CHROME_WAIT_MS);
    assert_eq!(ROUTING_PROBE_WAIT_MS, 15_000);
    assert_eq!(ROUTING_COLLISION_GRACE_MS, 800);
    assert_eq!(PROFILE_PROBE_WAIT_MS, 3_000);
}

#[test]
fn strict_budget_ordering_holds_across_all_action_families() {
    assert_ordering("queryTabs", &Map::new());
    assert_ordering("queryTabs", &map_from(json!({ "timeoutMs": 5000 })));
    assert_ordering(
        "captureVideo",
        &map_from(json!({ "duration": 10, "fps": 5 })),
    );
    assert_ordering("captureScreenshot", &map_from(json!({ "tabId": 1 })));
    assert_ordering("getConsoleLogs", &map_from(json!({ "timeoutMs": 5000 })));
    assert_ordering("extractSecretGuarded", &map_from(json!({ "tabId": 1 })));
    assert_ordering("injectSecretGuarded", &map_from(json!({ "tabId": 1 })));
    assert_ordering(
        "sendCommand",
        &map_from(json!({
            "method": "Input.insertText",
            "commandParams": { "text": "hello world", "animateTyping": true, "typingDelayMs": 20 }
        })),
    );
    assert_ordering(
        "batch",
        &map_from(json!({
            "mode": "sequential",
            "actions": [
                { "action": "ensureDebugger", "tabId": 1 },
                { "action": "sendCommand", "tabId": 1, "method": "Input.insertText", "commandParams": { "text": "hello world", "animateTyping": true, "typingDelayMs": 20 } }
            ]
        })),
    );
}

#[test]
fn routed_budget_and_ipc_client_timeout_include_routing_probe_wait() {
    assert_eq!(routed_request_budget_ms("queryTabs", &Map::new()), 31_000);
    assert_eq!(ipc_client_timeout_ms("queryTabs", &Map::new()), 32_000);

    assert_eq!(
        routed_request_budget_ms("extractSecretGuarded", &map_from(json!({ "tabId": 1 }))),
        61_000
    );
    assert_eq!(
        ipc_client_timeout_ms("extractSecretGuarded", &map_from(json!({ "tabId": 1 }))),
        62_000
    );
    assert_eq!(
        ipc_client_timeout_ms("injectSecretGuarded", &map_from(json!({ "tabId": 1 }))),
        62_000
    );
}

#[test]
fn host_ping_uses_fixed_host_local_budget() {
    assert_eq!(
        peer_forward_timeout_ms("hostPing", &Map::new()),
        HOST_LOCAL_WAIT_MS
    );
    assert_eq!(
        routed_request_budget_ms("hostPing", &Map::new()),
        HOST_LOCAL_WAIT_MS
    );
    assert_eq!(
        ipc_client_timeout_ms("hostPing", &Map::new()),
        HOST_LOCAL_WAIT_MS
    );
    assert_eq!(HOST_LOCAL_WAIT_MS, 3_000);
}

#[test]
fn explicit_waits_and_float_safe_integers_match_js_semantics() {
    // JSON float representation of safe integer (e.g. `1.0`) is accepted
    assert_eq!(
        chrome_wait_ms("queryTabs", &map_from(json!({ "timeoutMs": 5000.0 }))).unwrap(),
        5000
    );
    // `requestTimeoutMs: null` falls through to `timeoutMs`
    assert_eq!(
        chrome_wait_ms(
            "queryTabs",
            &map_from(json!({ "requestTimeoutMs": null, "timeoutMs": 2500 }))
        )
        .unwrap(),
        2500
    );
    // `timeoutMs: null` explicitly fails validation
    assert!(chrome_wait_ms("queryTabs", &map_from(json!({ "timeoutMs": null }))).is_err());
    // Out-of-range explicit timeouts fail closed
    assert!(chrome_wait_ms("queryTabs", &map_from(json!({ "timeoutMs": 0 }))).is_err());
    assert!(chrome_wait_ms(
        "queryTabs",
        &map_from(json!({ "timeoutMs": MAX_CHROME_WAIT_MS + 1 }))
    )
    .is_err());
    // `getConsoleLogs` ignores `timeoutMs: "soon"` (collection window) and falls back to DEFAULT
    assert_eq!(
        chrome_wait_ms("getConsoleLogs", &map_from(json!({ "timeoutMs": "soon" }))).unwrap(),
        DEFAULT_CHROME_WAIT_MS
    );
}

#[test]
fn excessive_work_actions_fail_closed_when_minimum_exceeds_max() {
    let err = chrome_wait_ms(
        "captureVideo",
        &map_from(json!({ "duration": 150, "fps": 1 })),
    )
    .unwrap_err();
    assert!(err.contains("beyond the 120000ms limit"));

    let typing_err = chrome_wait_ms(
        "sendCommand",
        &map_from(json!({
            "method": "Input.insertText",
            "commandParams": { "text": "x".repeat(5000), "typingDelayMs": 30, "animateTyping": true }
        })),
    )
    .unwrap_err();
    assert!(typing_err.contains("beyond the 120000ms limit"));
}

#[test]
fn with_chrome_wait_stamps_request_timeout_and_nested_batch_items() {
    let stamped = with_chrome_wait(
        "batch",
        &map_from(json!({
            "mode": "sequential",
            "actions": [
                { "action": "queryTabs" },
                { "action": "captureVideo", "duration": 4, "fps": 5 }
            ]
        })),
    )
    .unwrap();
    assert!(
        stamped
            .get("requestTimeoutMs")
            .and_then(Value::as_u64)
            .unwrap()
            > DEFAULT_CHROME_WAIT_MS
    );
    let items = stamped["actions"].as_array().unwrap();
    assert!(items[0].get("requestTimeoutMs").is_none());
    assert!(
        items[1]
            .get("requestTimeoutMs")
            .and_then(Value::as_u64)
            .unwrap()
            > DEFAULT_CHROME_WAIT_MS
    );
}

#[test]
fn with_chrome_wait_rejects_invalid_explicit_waits() {
    for bad in [
        json!({ "timeoutMs": 0 }),
        json!({ "timeoutMs": MAX_CHROME_WAIT_MS + 1 }),
        json!({ "requestTimeoutMs": 0 }),
        json!({ "requestTimeoutMs": MAX_CHROME_WAIT_MS + 1 }),
        json!({ "timeoutMs": -1 }),
        json!({ "timeoutMs": -0.0 }),
    ] {
        assert!(
            with_chrome_wait("queryTabs", &map_from(bad.clone())).is_err(),
            "expected with_chrome_wait to reject {bad}"
        );
    }

    // Nested batch items with invalid explicit waits also fail closed.
    let nested_bad = with_chrome_wait(
        "batch",
        &map_from(json!({
            "mode": "sequential",
            "actions": [
                { "action": "queryTabs", "timeoutMs": 0 }
            ]
        })),
    );
    assert!(nested_bad.is_err());

    let nested_over = with_chrome_wait(
        "batch",
        &map_from(json!({
            "mode": "sequential",
            "actions": [
                { "action": "queryTabs", "requestTimeoutMs": MAX_CHROME_WAIT_MS + 1 }
            ]
        })),
    );
    assert!(nested_over.is_err());
}

#[test]
fn batch_supports_commands_and_falsy_actions() {
    for falsy in [json!(null), json!(false), json!(""), json!(0)] {
        let params = map_from(json!({
            "actions": falsy,
            "commands": [
                { "action": "queryTabs" },
                { "action": "captureVideo", "duration": 2, "fps": 5 }
            ]
        }));
        let work = chrome_work_ms("batch", &params);
        let expected_video = 10.0 * (200.0 + FRAME_CAPTURE_ALLOWANCE_MS);
        let expected_work = 2.0 * BATCH_ITEM_ALLOWANCE_MS + expected_video;
        assert_eq!(work, expected_work);
        assert_eq!(
            chrome_wait_ms("batch", &params).unwrap(),
            DEFAULT_CHROME_WAIT_MS + expected_work as u64
        );

        let stamped = with_chrome_wait("batch", &params).unwrap();
        let cmds = stamped["commands"].as_array().unwrap();
        assert!(cmds[0].get("requestTimeoutMs").is_none());
        assert!(
            cmds[1]
                .get("requestTimeoutMs")
                .and_then(Value::as_u64)
                .unwrap()
                > DEFAULT_CHROME_WAIT_MS
        );
    }
}

#[test]
fn typing_delay_jitter_clamping_and_unicode_scalar_counting() {
    // Lower clamp: typingDelayMs < 12 clamps to 12; typingJitterMs: 0 stays 0.
    // per_key = 12 + 0 + round(12 * 0.65 = 7.8 -> 8) + 300 = 320.
    let low = map_from(json!({
        "method": "Input.insertText",
        "commandParams": {
            "text": "ab",
            "animateTyping": true,
            "typingDelayMs": 5,
            "typingJitterMs": 0
        }
    }));
    assert_eq!(chrome_work_ms("sendCommand", &low), 640.0);

    // Upper clamp: typingDelayMs > 240 clamps to 240; typingJitterMs > 80 clamps to 80.
    // per_key = 240 + 80 + round(240 * 0.65 = 156) + 300 = 776.
    let high = map_from(json!({
        "method": "Input.insertText",
        "commandParams": {
            "text": "a",
            "animateTyping": true,
            "typingDelayMs": 500,
            "typingJitterMs": 200
        }
    }));
    assert_eq!(chrome_work_ms("sendCommand", &high), 776.0);

    // Multi-byte Unicode scalar ("🚀": 4 UTF-8 bytes, 2 UTF-16 units) counts as 1 char.
    // delay=20, jitter=0 -> per_key = 20 + 0 + round(13.0) + 300 = 333.
    let rocket = map_from(json!({
        "method": "Input.insertText",
        "commandParams": {
            "text": "🚀",
            "animateTyping": true,
            "typingDelayMs": 20,
            "typingJitterMs": 0
        }
    }));
    assert_eq!(chrome_work_ms("sendCommand", &rocket), 333.0);
}

#[test]
fn max_chrome_wait_clamping_preserves_budget_ordering() {
    // least = (110 - 1) * 1000 = 109_000 (< 120_000), worst = 220_000 -> clamped to 120_000.
    let params = map_from(json!({ "duration": 110, "fps": 1 }));
    let cw = chrome_wait_ms("captureVideo", &params).unwrap();
    assert_eq!(cw, MAX_CHROME_WAIT_MS);
    let pf = peer_forward_timeout_ms("captureVideo", &params);
    let rb = routed_request_budget_ms("captureVideo", &params);
    let ic = ipc_client_timeout_ms("captureVideo", &params);
    assert_eq!(pf, MAX_CHROME_WAIT_MS + PEER_FORWARD_MARGIN_MS);
    assert_eq!(
        rb,
        ROUTING_PROBE_WAIT_MS + MAX_CHROME_WAIT_MS + PEER_FORWARD_MARGIN_MS
    );
    assert_eq!(
        ic,
        ROUTING_PROBE_WAIT_MS + MAX_CHROME_WAIT_MS + IPC_CLIENT_MARGIN_MS
    );
    assert!(cw < pf && pf < rb && rb < ic);
}

#[test]
fn json_safe_u64_boundary_values() {
    assert_eq!(
        json_safe_u64(&json!(9_007_199_254_740_991.0)),
        Some(9_007_199_254_740_991)
    );
    assert_eq!(json_safe_u64(&json!(9_007_199_254_740_992.0)), None);
    assert_eq!(json_safe_u64(&json!(-0.0)), Some(0));
    assert_eq!(json_safe_u64(&json!(-1)), None);
    assert_eq!(json_safe_u64(&json!(1.5)), None);

    assert!(chrome_wait_ms("queryTabs", &map_from(json!({ "timeoutMs": -0.0 }))).is_err());
    assert!(chrome_wait_ms("queryTabs", &map_from(json!({ "timeoutMs": -1 }))).is_err());
    assert!(chrome_wait_ms(
        "queryTabs",
        &map_from(json!({ "timeoutMs": 9_007_199_254_740_992.0 }))
    )
    .is_err());
}

#[test]
fn cap_chrome_wait_lowers_only_waits_that_would_outlast_the_remaining_budget() {
    let click = map_from(json!({ "tabId": 1, "selector": "#go" }));
    // Enough budget left: the request goes out unchanged.
    assert_eq!(
        cap_chrome_wait("clickSelector", &click, DEFAULT_CHROME_WAIT_MS),
        None
    );
    assert_eq!(cap_chrome_wait("clickSelector", &click, 60_000), None);

    // Less left than an ordinary round trip: the host waits only what is left.
    let capped = cap_chrome_wait("clickSelector", &click, 9_000).expect("capped");
    assert_eq!(capped["requestTimeoutMs"], json!(9_000));
    assert_eq!(capped["selector"], json!("#go"), "other fields are kept");
    assert_eq!(chrome_wait_ms("clickSelector", &capped).unwrap(), 9_000);

    // An exhausted budget still yields a wait the host accepts.
    let floor = cap_chrome_wait("clickSelector", &click, 0).expect("capped");
    assert_eq!(chrome_wait_ms("clickSelector", &floor).unwrap(), 1);

    // An explicit wait above the budget is lowered too; one below it is kept.
    let explicit = map_from(json!({ "tabId": 1, "requestTimeoutMs": 50_000 }));
    let lowered = cap_chrome_wait("evaluateOnPage", &explicit, 20_000).expect("capped");
    assert_eq!(lowered["requestTimeoutMs"], json!(20_000));
    let short = map_from(json!({ "tabId": 1, "requestTimeoutMs": 4_000 }));
    assert_eq!(cap_chrome_wait("evaluateOnPage", &short, 20_000), None);

    // Guarded and host-local actions keep their own budgets; an invalid wait is
    // left for chrome_wait_ms to refuse.
    let guarded = map_from(json!({ "tabId": 1 }));
    assert_eq!(
        cap_chrome_wait("extractSecretGuarded", &guarded, 1_000),
        None
    );
    assert_eq!(
        cap_chrome_wait("injectSecretGuarded", &guarded, 1_000),
        None
    );
    assert_eq!(cap_chrome_wait("hostPing", &map_from(json!({})), 1), None);
    let invalid = map_from(json!({ "tabId": 1, "requestTimeoutMs": -5 }));
    assert_eq!(cap_chrome_wait("queryTabs", &invalid, 1_000), None);
}
