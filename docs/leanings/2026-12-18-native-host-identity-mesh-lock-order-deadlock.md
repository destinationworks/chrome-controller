# 2026-12-18 — Rust native host deadlocked on identity/mesh lock order

- **Status:** Resolved
- **Task/context:** Parity audit of the single-binary Rust port (#31) against the
  TypeScript multi-profile routing fix (#30). An independent review ran
  targeted mutations and stress probes against `rust/native_host.rs`.
- **Unexpected observation or failure:** The host could wedge: alive, socket bound,
  answering nothing. The TypeScript host never could, because Node runs one event loop
  and needs no locks.
- **Evidence:** `route_ipc_action` held `mesh` while taking `identity`;
  `host_topology_snapshot` (hostStatus, the watchdog, MCP health) and the local
  branch of `probe_profile_summary` held `identity` while taking `mesh`. With two
  runtime workers, hostStatus racing routed requests deadlocked in 3 of 4 runs; a
  snapshot loop on its own thread racing routed IPC requests deadlocked every run,
  within a few hundred operations. `sample` showed one worker blocked on
  `HostIdentity` holding `MeshState` and the other the reverse.
- **Approaches tried:**
  - **Attempt:** A test that waits on a tokio timeout for the deadlock.
    - **Outcome:** Did not work
    - **Why:** A deadlock blocks the runtime's workers, so no tokio timer fires. The
      regression test watches progress from a plain OS thread instead and exits the
      test binary with a message written past the harness's output capture.
- **Root cause:** Two `std::sync::Mutex` guards held together in opposite orders on
  different paths, an AB/BA lock-order inversion introduced in the port.
- **Resolution:** Never hold `identity` and `mesh` together: each site copies what it
  needs from one lock in its own scope before taking the other
  (`host_topology_snapshot`, `probe_profile_summary`, `route_ipc_action`, and
  `liveness_snapshot` for uniformity). The same audit also fixed two smaller gaps:
  a peer answer that both claims a tab and says it cannot tell is now rejected as
  invalid (it routed a guarded extraction to that peer), and a sequential batch
  split across profiles caps each later local item's Chrome wait at the batch's
  remaining budget (`cap_chrome_wait`), so the host answers before the client gives
  up. The second gap was inherited from the TypeScript host.
- **Verification:** `topology_snapshots_never_deadlock_with_routed_requests` stalls
  after a few hundred operations without the fix and passes with it;
  `guarded_ownership_probes_fail_closed_on_wrong_malformed_busy_or_doubled_answers`;
  `split_sequential_batch_caps_late_local_items_at_the_remaining_budget`;
  `cap_chrome_wait_lowers_only_waits_that_would_outlast_the_remaining_budget`.
- **Prevention/follow-up:** AGENTS.md rule on holding host locks. Tests for the #30
  behaviours the port lacked or tested vacuously were added alongside (pre-upgrade
  peer fallback with a peer that does not know the probe, guarded wait-all past the
  grace, probe refusal with an explicit profileId, batch single routing phase,
  qualified success and the zero-owner error, the peer's forward margin).
- **Reusable learning:** Porting single-threaded event-loop code to a multi-threaded
  runtime turns every pair of shared-state reads into a lock-order question; copy
  out of one lock before taking another. Test a deadlock from outside the runtime.
- **References:** `rust/native_host.rs`, `rust/chrome_wait.rs` (`cap_chrome_wait`),
  `tests/native_host_tests.rs`, `tests/chrome_wait_tests.rs`,
  `docs/leanings/2026-12-16-multi-profile-routing-probes-and-guarded-lock.md`.
