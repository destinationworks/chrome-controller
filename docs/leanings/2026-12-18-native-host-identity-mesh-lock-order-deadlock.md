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
  - **Attempt:** Copy out of one lock before taking the other at each site.
    - **Outcome:** Partial
    - **Why:** It removed the deadlock, but nothing stopped a future site from nesting
      the two again. Moving `HostIdentity` into `MeshState` leaves one lock, so the
      inversion cannot recur.
  - **Attempt:** Cap a late batch item's Chrome wait at the batch's remaining budget.
    - **Outcome:** Did not work
    - **Why:** A second adversarial review showed the host then gave up on page
      actions Chrome was still running, sent later items with near-zero waits into the
      same tab, broke ordering, and dropped the pending entry that holds guarded
      actions off. Replaced by starting an item only if its longest wait still fits.
- **Root cause:** Two `std::sync::Mutex` guards held together in opposite orders on
  different paths, an AB/BA lock-order inversion introduced in the port.
- **Resolution:** The host's identity lives under the mesh lock (`MeshState.identity`),
  so the pair no longer exists. The same audit fixed two smaller gaps: a peer answer
  that both claims a tab and says it cannot tell is now rejected as invalid (it routed
  a guarded extraction to that peer), and a sequential batch split across profiles
  starts each item, sequential or parallel, only if its longest wait still fits the
  batch's remaining budget (`fits_remaining_budget`); an item that does not is reported
  "Not started", so the host answers inside the client's wait without abandoning work
  in Chrome. The second gap was inherited from the TypeScript host. With one lock,
  peer registration, the leader's `hello` and a peer's `peerUpdate` each check,
  remove replaced peers and insert or rename in one critical section, so two
  connections never share a profile id; replaced peers are finished after the lock
  is released.
- **Verification:** `topology_snapshots_never_deadlock_with_routed_requests` stalled
  after a few hundred operations before the fix (6 of 6 runs in review) and passes
  with it; `guarded_ownership_probes_fail_closed_on_wrong_malformed_busy_or_doubled_answers`;
  `split_sequential_batch_never_starts_an_item_that_cannot_finish_in_its_budget`
  (sends with the real client wait; fails without the rule because the client times
  out); `split_batch_admits_forwarded_and_unresolved_items_against_the_forward_wait`;
  `parallel_split_batch_starts_only_items_that_fit_after_routing`;
  `fits_remaining_budget_admits_only_requests_whose_longest_wait_fits`. Independent
  review rounds ran targeted mutations against each of these in scratch copies.
- **Prevention/follow-up:** AGENTS.md rules on host locks and on multi-step budgets.
  Tests for the #30 behaviours the port lacked or tested vacuously were added
  alongside (pre-upgrade peer fallback with a peer that does not know the probe,
  guarded wait-all past the grace, probe refusal with an explicit profileId, batch
  single routing phase, qualified success and the zero-owner error, the peer's
  forward margin).
- **Reusable learning:** Porting single-threaded event-loop code to a multi-threaded
  runtime turns every pair of shared-state reads into a lock-order question; prefer
  one lock for state that is read together. Test a deadlock from outside the runtime.
  Never shorten a wait for a request already sent; decide before sending it.
- **References:** `rust/native_host.rs`, `rust/chrome_wait.rs` (`fits_remaining_budget`),
  `tests/native_host_tests.rs`, `tests/chrome_wait_tests.rs`,
  `docs/leanings/2026-12-16-multi-profile-routing-probes-and-guarded-lock.md`.
