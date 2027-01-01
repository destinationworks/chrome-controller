# 2027-01-01 — A long temporary directory prevented a macOS test socket from binding

- **Status:** Resolved
- **Task/context:** Run the full dependency verification suite in an isolated worktree on macOS.
- **Unexpected observation or failure:** The native host test for refusing an insecure socket stopped at listener setup before reaching its permission check.
- **Evidence:** `join_leader_refuses_insecure_unix_socket_before_connecting` failed in `UnixListener::bind` with `InvalidInput` and `path must be shorter than SUN_LEN`. The fixture appends a random directory and `loose-leader.sock` to the temporary root.
- **Approaches tried:**
  - **Attempt:** Nest the temporary directory under the build output in the worktree.
    - **Outcome:** Failed.
    - **Why:** The complete socket pathname exceeded the platform limit.
  - **Attempt:** Give the test process a short private temporary directory while retaining the build output location.
    - **Outcome:** Worked.
    - **Why:** This shortened the socket path without changing permissions or test logic.
- **Root cause:** The operating system limits Unix socket pathnames independently of regular filesystem paths.
- **Resolution:** Set `TMPDIR` to a short task-specific path for the test process.
- **Verification:** The same native host test passed with the shorter path.
- **Prevention/follow-up:** The runtime update checklist now describes the macOS test prerequisite.
- **Reusable learning:** Include generated directory and file names when budgeting Unix socket path length.
- **References:** `rust/native_host.rs`, `docs/user-guide.md`.
