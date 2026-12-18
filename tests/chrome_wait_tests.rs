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
fn fits_remaining_budget_admits_only_requests_whose_longest_wait_fits() {
    let click = map_from(json!({ "tabId": 1, "selector": "#go" }));
    // On this host the longest wait is the Chrome wait; forwarded, the peer's.
    let local = chrome_wait_ms("clickSelector", &click).unwrap();
    let forwarded = peer_forward_timeout_ms("clickSelector", &click);
    assert!(local < forwarded);
    assert!(fits_remaining_budget("clickSelector", &click, local, false));
    assert!(!fits_remaining_budget(
        "clickSelector",
        &click,
        local - 1,
        false
    ));
    assert!(fits_remaining_budget(
        "clickSelector",
        &click,
        forwarded,
        true
    ));
    assert!(!fits_remaining_budget(
        "clickSelector",
        &click,
        forwarded - 1,
        true
    ));
    assert!(!fits_remaining_budget("clickSelector", &click, 0, false));

    // Work of the action's own counts: a 10 s console window needs 25 s here.
    let logs = map_from(json!({ "tabId": 1, "timeoutMs": 10_000 }));
    assert!(!fits_remaining_budget(
        "getConsoleLogs",
        &logs,
        20_000,
        false
    ));
    assert!(fits_remaining_budget(
        "getConsoleLogs",
        &logs,
        25_000,
        false
    ));

    // An explicit short wait fits a small budget; an invalid one is left for
    // the host to refuse at once.
    let short = map_from(json!({ "tabId": 1, "requestTimeoutMs": 4_000 }));
    assert!(fits_remaining_budget(
        "evaluateOnPage",
        &short,
        4_000,
        false
    ));
    let invalid = map_from(json!({ "tabId": 1, "requestTimeoutMs": -5 }));
    assert!(fits_remaining_budget("queryTabs", &invalid, 0, false));
    assert!(
        fits_remaining_budget("queryTabs", &invalid, 0, true),
        "forwarded too: the peer refuses it with its own validation error"
    );
    assert_eq!(longest_wait_ms("queryTabs", &invalid, true), None);
    assert_eq!(longest_wait_ms("clickSelector", &click, false), Some(local));
    assert_eq!(
        longest_wait_ms("clickSelector", &click, true),
        Some(forwarded)
    );
}
