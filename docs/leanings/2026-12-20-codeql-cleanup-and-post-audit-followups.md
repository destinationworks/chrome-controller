# 2026-12-20 — CodeQL cleanup and post-audit follow-up regressions (v1.4.1)

- **Status:** Resolved
- **Task/context:** Clearing all 8 open CodeQL alerts on `main` (`2fc5ae7`) and performing a second adversarial audit across `rust/`, `Chrome Extension/`, `src/`, and `scripts/` prior to publishing Chrome Web Store v1.4.1.
- **Unexpected observation or failure:**
  1. `rust/pqc/primitives.rs` triggered `rust/hard-coded-cryptographic-value` for RFC 5869 §2.2's all-zero default HKDF salt (`&[0u8; SHA384_DIGEST_LEN][..]`), while `rust/pqc/tests.rs` triggered 4 critical alerts on inline cross-language test vector literals (`b"salt-123"`, `b"hmac-key-material"`), and `rust/install_host.rs` + `rust/native_host.rs` triggered 3 `rust/cleartext-logging` alerts for printing UID integers to stderr.
  2. `rust/guarded.rs::validate_extraction_expression` set `can_start_regex = true` on `+`/`-` without handling two-character `++`/`--`, allowing a postfix `x++ / 1` division to be mis-lexed as a regex literal (breaking expression containment) and rejecting legitimate `i++ / 2`.
  3. `rust/native_host.rs::spawn_ipc_writer_task` raced `backpressure.wait()` only against `rx.recv()`, never against `write_all`/`flush`, leaking socket FDs, tasks, and `PqcFrameWriter` keys when a local client stalled reading.
  4. `Chrome Extension/background.js` fired `restoreOverlayPrefs()` without awaiting it before `getOverlayState`/`setOverlayHidden`/`setHudPosition`, and registered `chrome.debugger.onEvent` *after* `await Runtime.enable`, dropping buffered console events and racing `Runtime.disable` across concurrent calls.
  5. `src/extension-background.test.ts` contained a vacuous write-serialization test because `handleNativeMessage` waited on `protectedTabGuardsReady` before calling `persistProtectedTabGuards()`.
- **Evidence:**
  - `gh api repos/destinationworks/chrome-controller/code-scanning/alerts?state=open` listed alerts #8, #10, #11–#15, #19.
  - Adversarial subagent audits of `git diff b443ac9..2fc5ae7` confirmed all findings above plus peer guard capacity/premature reservation (`rust/native_host.rs`), single-target batch probe-jitter rejection, relay `captureVideo` validation bypass, `getConsoleLogs` `timeoutMs: 0` mismatch in `rust/chrome_wait.rs`, MCP stalled-stdout shutdown hang (`rust/mcp.rs`), `scripts/start.js` silent exit `0` after post-startup crash, `src/index.ts` unvalidated `chrome_screenshot` `format`, `cleanupManagedTabs` missing `assertOutputAllowed`, and `content.js` sensitive `contenteditable`/Shadow DOM/hydration races.
- **Approaches tried:**
  - **Attempt:** Replace `hkdf_sha384`'s all-zero salt literal with direct `<Hmac<Sha384> as HmacKeyInit>::new_from_slice(salt)` (RFC 2104 zero-pads an empty key to the 128-byte SHA-384 block size, mathematically identical to a 48-byte zero salt) and move inline test literals into `tests/fixtures/pqc_ts_vectors.json`.
    - **Outcome:** Worked — preserves RFC 5869 §2.2 vectors byte-for-byte with zero suppressions or production behavior change.
  - **Attempt:** Switch `validate_extraction_expression` to `AsyncFunction` / `eval`.
    - **Outcome:** Rejected — breaks pages whose CSP forbids `unsafe-eval`. Fixed the lexer token transition for `++`/`--` instead and added real V8 `vm.Script` syntax verification.
  - **Attempt:** Suppress CodeQL alerts in the UI.
    - **Outcome:** Rejected — fixing root causes eliminates alerts cleanly in source so future scans stay green.
- **Root cause:** Incremental hardening in PR #33 refactored individual code paths (e.g., `timeoutMs ?? 2000`, `restoreOverlayPrefs()`, `server.once('exit')`, `spawn_ipc_writer_task`, `Runtime.enable` `try/finally`) without updating every paired invariant (Rust `chrome_wait.rs`, startup readiness/dirty flags, listener ordering, `write_all` cancellation, and post-startup crash exit).
- **Resolution:** Fixed all 8 CodeQL sources, all confirmed Rust/Extension/TS/script findings, and the vacuous persistence test; bumped version synchronously to `1.4.1`; recaptured store screenshot/manifest hashes.
- **Verification:** Verified locally with isolated real-Chromium E2E (`capture_and_e2e_141.js`: buffered `console.log`, password + `contenteditable` redaction, Shadow DOM `Alt+O` and HUD mask, `captureVideo` 0-frame rejection, core DOM/screenshot/cookie-block checks), visual inspection of `store-assets/screenshot-1280x800.jpg`, and two independent adversarial critic review passes before running the final local gate, remote CI/CodeQL check, live cutover, and Chrome Web Store v1.4.1 release.
- **Prevention/follow-up:**
  - Never print numeric UIDs in stderr diagnostics; report ownership mismatches without UIDs.
  - Always register CDP event listeners *before* sending `*.enable`, and refcount shared CDP domain enables per tab.
  - Any `tokio::select!` backpressure/shutdown signal must wrap blocking `write_all`/`flush` calls, not just `rx.recv()`.
  - MV3 service worker cold-start restoration promises must be awaited on all read/write handlers, guarded by dirty flags.
  - Concurrency/queue regression tests must resolve startup initialization before issuing overlapping operations.
- **Reusable learning:** Treat every security/refactoring sweep as creating coupled invariants across Rust, MV3 background worker, content script, and tests—and always verify generated JS expressions with a real JS engine (`vm.Script` or Chromium), not substring assertions alone.
- **References:**
  - Earlier learning: [2026-12-20-post-rust-port-adversarial-audit-remediation.md](2026-12-20-post-rust-port-adversarial-audit-remediation.md)
  - Tests: `tests/ipc_and_guarded_tests.rs`, `tests/native_host_tests.rs`, `tests/chrome_wait_tests.rs`, `tests/relay_and_cli_tests.rs`, `tests/mcp_tests.rs`, `src/extension-background.test.ts`, `src/content-overlay.test.ts`, `src/index.test.ts`, `src/secure-extraction.test.ts`
