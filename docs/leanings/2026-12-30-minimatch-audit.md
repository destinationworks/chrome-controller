# 2026-12-30 — A locked minimatch release blocked the extension checks

- **Status:** Resolved
- **Task/context:** Run the required dependency audit for the tab concurrency fix.
- **Unexpected observation or failure:** The low-threshold npm audit reported two moderate findings, one inherited by the development Pi dependency.
- **Evidence:** GHSA-p9q2-3w37-w9wr affected the locked minimatch 11.0.12. The suggested forced change would downgrade Pi to 1.4.0.
- **Approaches tried:**
  - **Attempt:** Evaluate the proposed forced downgrade.
    - **Outcome:** Rejected.
    - **Why:** Changing the direct API dependency was unnecessary.
  - **Attempt:** Run `npm update minimatch --package-lock-only --ignore-scripts` against a disposable copy of the manifests.
    - **Outcome:** Worked.
    - **Why:** The current override already permits the fixed version.
- **Root cause:** The lockfile retained a vulnerable release despite a compatible version range.
- **Resolution:** Refresh minimatch to 11.0.31 and its two required glob dependencies. Keep the direct Pi version, peer range and audit threshold.
- **Verification:** A clean `npm ci --ignore-scripts` and `npm audit --audit-level=low` reported zero vulnerabilities. The only lockfile entries changed were minimatch and its two dependencies.
- **Prevention/follow-up:** Inspect the transitive dependency path before accepting a forced change to the direct package.
- **Reusable learning:** A compatible patch can be available even when an automated fixer proposes a breaking dependency change.
- **References:** `package-lock.json`, `.github/workflows/ci.yml`, GHSA-p9q2-3w37-w9wr.
