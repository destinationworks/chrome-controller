# 2026-12-16 — Multi-profile routing probes failed under load and misread the output lock

- **Status:** Resolved
- **Task/context:** Two Chrome profiles were connected to one leader native host. A
  secure-clipboard `browser_extract_secret` call (no `profileId`) failed three times with
  `Guarded target admission failed; no secret operation started`, and ordinary MCP calls
  failed roughly every second call.
- **Unexpected observation or failure:** The guarded error claimed admission failed, but
  admission never ran: routing failed first. Ordinary routed calls failed with
  `Tab N was not found and could not be checked on <profile> (... timed out after 800ms)`.
- **Evidence:** All on a synthetic local page and a fake value. Load average was 100-290
  with heavy swapping. Over four minutes, 28-29% of `hasTab` round trips exceeded 800 ms in
  both profiles at once (spikes of 3-15 s, one 15 s timeout), while `hostPing` answered
  in about 100 ms and the host had used under 5 s of CPU in 8.5 h. 7 of 12 routed
  `evaluateOnPage` calls on one tab failed with the 800 ms message. With a protected-tab
  guard active in the owning profile, its `hasTab` answered `Browser output is locked
  while a protected secret tab is active` and the next guarded extraction on that profile
  failed with the exact reported error every time. With no load and no guard, the same
  extraction succeeded.
- **Approaches tried:**
  - **Attempt:** Suspected a stale `sensitiveActionDepth` or quarantine after a timed-out request.
    - **Outcome:** Did not work
    - **Why:** Both are reset in `finally`/failure paths; live probes to both profiles
      answered unlocked after the guard TTL expired.
  - **Attempt:** Suspected the host's PQC handshake blocking its event loop.
    - **Outcome:** Did not work
    - **Why:** Host CPU stayed near zero and `hostPing` stayed fast while Chrome round trips were slow.
  - **Attempt:** Larger probe budget alone.
    - **Outcome:** Partial
    - **Why:** Fixes slow owners, but would let a silent profile stall every call and
      break the client timeout ordering; needs an early exit and a client-side routing
      allowance.
  - **Attempt:** Early exit after a collision grace (first version of this fix).
    - **Outcome:** Partial
    - **Why:** An adversarial test review found that probes the router abandons stay in
      the host's `pendingRequests`, and guarded actions refused while any request was
      pending, so the next guarded call on that host failed for up to 15 s, even with
      an explicit `profileId`. Mocked `requestFromChrome` tests could not see it. Fixed
      by exempting metadata-only actions (`hasTab`, `getProfileSummary`,
      `preflightSecretTarget`) from that check, tested with Chrome scripted below
      `requestFromChrome`. The same review found createTab picked the fastest rather
      than the focused profile, and a batch's createTab item started a second routing
      phase outside the client's wait; both fixed.
- **Root cause:** `routingProbeBudgetMs` capped every routing probe at 800 ms, below
  real Chrome latency under load, and the guarded router read an output-lock refusal of
  `hasTab` (non-sensitive) as "cannot tell" for the owner itself, then reported the
  no-owner case with the admission error text.
- **Resolution:** Routing probes wait `ROUTING_PROBE_WAIT_MS` (one ordinary round trip,
  in `src/chrome-wait.ts`); ordinary actions proceed `ROUTING_COLLISION_GRACE_MS` after
  one profile claims the tab; guarded actions wait for all. A lock-refused profile is
  asked for metadata-only admission (`__probeGuardedTarget`, leader-to-peer only,
  refused from IPC clients). Client waits include one routing round trip (62 s guarded,
  32 s ordinary). Routing failures say so. secure-clipboard-mcp accepts `profile_id`.
  In the single-binary Rust port, this routing and timeout logic lives in
  `rust/native_host.rs` and `rust/chrome_wait.rs`.
- **Verification:** Regression tests in `src/native-host.test.ts` (owner locked, other
  locked stays strict, routing-vs-admission message, slow owner for tab/guarded/batch/
  createTab, pre-upgrade peer, internal probe refused), `src/chrome-wait.test.ts`
  ordering, and an extension contract pin in `src/extension-background.test.ts`.
  Live check on a synthetic page in the non-default profile.
- **Prevention/follow-up:** AGENTS.md rule on routing probe budgets. Remaining, not
  fixed here: Chrome itself stalls beyond 15 s under this load; a guarded action still
  refuses while a request that can return page data is pending on the owning host
  (including another agent's); a createTab with an explicit `windowId` probes with
  `queryTabs`, which is not metadata-only, so an abandoned one can hold a guarded
  action off on that host for up to 15 s.
- **Reusable learning:** A routing probe is an ordinary Chrome round trip; cap it below
  one and a slow but healthy owner reads as missing. A refusal by an output lock is not
  evidence of absence. A probe abandoned early is still pending: anything that counts
  pending requests must know which ones can carry page data, and tests for it must
  script Chrome below `requestFromChrome`.
- **References:** `rust/native_host.rs`, `rust/chrome_wait.rs`, `src/native-host.ts`
  (`resolveUniqueTabTarget`, `probeGuardedTabLocal`), `src/chrome-wait.ts`
  (`ROUTING_PROBE_WAIT_MS`, `routedRequestBudgetMs`), `docs/user-guide.md`.
