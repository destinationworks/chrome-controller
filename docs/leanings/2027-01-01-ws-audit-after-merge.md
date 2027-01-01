# 2027-01-01 — The npm audit result changed after a passing pull request

- **Status:** Resolved
- **Task/context:** Verify the merged tab concurrency fix from PR #35.
- **Unexpected observation or failure:** The pull request passed CI on December 30. The December 31 run on main failed at the dependency audit after the tests passed.
- **Evidence:** Both revisions used lockfile blob `a722df3`. Running `npm audit --audit-level=low` on the merged lock reproduced the high severity finding for `ws` 8.23.1.
- **Approaches tried:**
  - **Attempt:** Compare the pull request and merge lockfiles for integration drift.
    - **Outcome:** Ruled out.
    - **Why:** The blobs matched exactly.
  - **Attempt:** Run `npm update ws --package-lock-only --ignore-scripts` in an isolated worktree.
    - **Outcome:** Worked.
    - **Why:** The development dependency `@google/genai` already accepts `ws` versions in the range `^8.21.0`.
- **Root cause:** The registry audit returned findings for the locked version at merge time. A lockfile fixes package versions while the audit service evaluates them against current advisories.
- **Resolution:** Update only the `ws` lock entry to 8.23.4. Keep the dependency ranges and audit threshold.
- **Verification:** The updated lockfile passed the same audit with zero findings. The registry integrity value matched the lockfile.
- **Prevention/follow-up:** Check the merged commit's CI before updating the runtime, as described in the runtime update checklist.
- **Reusable learning:** Verify a time-sensitive check again on main even if the merged dependency tree matches the pull request.
- **References:** [Failed run](https://github.com/destinationworks/chrome-controller/actions/runs/53019840240), `docs/user-guide.md`, `package-lock.json`.
