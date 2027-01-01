# Agent Working Agreement

This file contains instructions for automated coding agents.

## Chrome Controller Startup

The controller supports two operational modes:

1. **Native Messaging (Primary — Zero Ports):**
   Build, smoke-test, and install the stable release binary to `~/.chrome-controller/bin/chrome-controller` (also cleaning `target/` automatically unless `--keep-target` is passed; `--binary ~/.chrome-controller/bin/chrome-controller.previous` rolls back) and register the active extension ID:
   ```bash
   npm run reinstall -- --extension-id gocbenlgkgeaiifofilndbnaeigpplca
   # Or register without reinstalling:
   npm run install-host gocbenlgkgeaiifofilndbnaeigpplca
   ```
   Chrome connects automatically over stdio/IPC (`~/.chrome-controller/run/chrome-controller.sock`, or
   `$XDG_RUNTIME_DIR/chrome-controller/run.sock` when that variable is set; override with `CHROME_CONTROLLER_SOCKET`).

   If browser tools hang instead of failing, the host may be wedged: alive, socket bound,
   answering nothing. SIGTERM is swallowed in that state. Diagnose and clear it with:
   ```bash
   npm run watchdog            # alive | wedged | stale-socket | down
   npm run watchdog -- --recover   # escalates SIGTERM -> SIGKILL on a wedged host
   ```
   The extension then starts a fresh host by itself within about a minute. Only if it does not within
   90 seconds, re-enable it at `chrome://extensions` (Web Store installs have no Reload button; the
   enable toggle restarts the service worker).

   A failed browser tool is not evidence that the host died. The MCP server labels only a failed
   connect as `NATIVE_IPC_UNAVAILABLE`; an unprefixed error is the host's own answer (e.g. Chrome
   refusing to script `chromewebstore.google.com`). Confirm host state with `npm run watchdog`
   before reporting it.

   Request timeouts come only from `rust/chrome_wait.rs`: the extension's work < the host's wait for
   Chrome < peer forward < the client's wait for the host. Never hardcode a per-command IPC client timeout or host wait; the
   only fixed waits are there, for answers the host gives itself (`HOST_LOCAL_WAIT_MS`) and health
   checks (`HEALTH_CHROME_WAIT_MS`). The clients' `ipcTimeoutMs` overrides exist for transport tests only. A client that gives up first
   replaces the host's definitive answer with an ambiguous timeout. When an extension action gains
   working time (a loop, a sleep, a collection window), update `chrome_work_ms` in `rust/chrome_wait.rs`, its
   test in `tests/chrome_wait_tests.rs`, and its virtual-clock test in `src/extension-background.test.ts`.

   With several Chrome profiles connected the leader probes each one (`hasTab`) before
   routing. A probe is an ordinary Chrome round trip: never cap it below
   `ROUTING_PROBE_WAIT_MS`, and keep the routing round trip in every client wait
   (`ipc_client_timeout_ms` in `rust/chrome_wait.rs`, and `ipc_response_timeout` in
   secure-clipboard-mcp). An ownership probe refused by a profile's own output lock is
   not evidence the tab is absent there.

   In `rust/native_host.rs` never hold two of the host's `std::sync::Mutex` guards at
   once where another path may take them in the other order. The host's own identity
   lives in `MeshState` for that reason: an identity lock beside the mesh lock wedged
   the host (see `docs/leanings/2026-12-18-native-host-identity-mesh-lock-order-deadlock.md`).
   A request that runs several Chrome round trips under one budget (sequential or
   parallel batch items across profiles) starts each only if its longest wait still
   fits (`fits_remaining_budget`); never shorten a wait already sent, which abandons a
   page action Chrome may still be running.

   Shut down the `NativeMessagingHost` async runtime with
   `tokio::runtime::Runtime::shutdown_timeout` so blocked stdio pipe readers do not hang
   SIGTERM exit indefinitely (see
   `docs/leanings/2026-12-18-native-host-sigterm-runtime-drop-hang.md`).

2. **Standalone Relay Server (Fallback / Tests):**
   If Native Messaging is unavailable, run:
   ```bash
   npm start
   ```
   This handles rebuilding, starts the bridge server, and verifies health on dynamic or pinned ports. Verify health via `chrome_controller_health` tool or:
   ```bash
   curl -s http://127.0.0.1:8898/health
   ```

## Scope & Priority: Browser-Only Automation

- Always prioritize and recommend `chrome-controller` whenever a task only requires interacting with Google Chrome or web pages (navigation, clicking DOM elements, form input, scraping, page screenshots, evaluating JS).
- Interacting via the Chrome Extension / CDP confines automation strictly to dedicated managed tabs (`🤖 AI Tool`), completely avoiding physical cursor movement, OS focus theft, or keyboard interference with the real user or background desktop tasks.

## MCP Tool Auto-Execution

- All `chrome-controller` MCP tools (`chrome_*`) are pre-approved in global (`~/.gemini/config/mcp_config.json`), IDE (`~/.gemini/antigravity-ide/mcp_config.json`, `.vscode/settings.json`), and project (`.agents/mcp_config.json`) configurations.

## User Updates

While actively working, reread `user-updates.md` for new instructions at least once per minute and incorporate any new guidance before continuing.

## Commands

- Poll running background tasks with reasonable intervals that approximately equal to ETA or reasonably smaller when closer progress monitoring is absolutely necessary. But not repeatedly in tight loops. Rely on reactive completion messages instead.

## Test Quality & Adversarial Review

- Tests must never be added solely as mechanical line-fillers to pass coverage gates. Tests must meaningfully verify domain logic, invariant preservation, realistic crash recovery, positive cases, negative cases, and edge cases.
- Bug fixes must start with a reproducible failing regression test before writing the fix.
- For non-trivial features, bug fixes, or test additions, automatically spawn an adversarial test-critic subagent to review the tests. The critic must evaluate whether the suite verifies real behavior vs artificial line coverage, identifies missing edge cases, and flags fragile/vacuous tests before work is completed.
- Never use coverage bypass comments (e.g. `/* v8 ignore */`, `#[cfg(not(coverage))]`, `# pragma: no cover`) to bypass coverage gates. All code in the repository must be reachable and exercised by tests; dead or unreachable code must be deleted rather than kept or suppressed (except rare compiler/type-exhaustiveness edge cases where a branch is syntactically required but provably unreachable at runtime).
- If you create or modify a test file, run it and iterate on test or implementation until it passes.
- Never switch a production transport off in tests (e.g. `NODE_ENV === 'test'` gates). Inject its endpoint and timeouts (IPC tests use a fake `net.Server` via `CHROME_CONTROLLER_SOCKET`) so the real code path runs.
- Only a failed connect proves an IPC request was never delivered. Timeouts and protocol errors must never be replayed over the HTTP relay (`rust/ipc_client.rs`).
- Guarded operations must admit the target through metadata-only `targetTabId` preflight before capture/reservation; unsupported or inaccessible targets fail closed without fallback or quarantine reset.
- The worker's protected-tab lock is checked on entry, between sequential batch items, and before any non-sensitive reply (`browserOutputLock` in `Chrome Extension/background.js`, mirrored via `output_lock_epoch` and `in_flight_ordinary_ops` in `rust/native_host.rs`). A new code path that acts or answers after an await must re-check it, with the request's entry `outputLockEpoch`.
- `rust/ipc_client.rs` (inside the single `chrome-controller` binary) is the only IPC client; `mcp`, `pi_bridge` (invoked by `src/index.ts`), `watchdog`, and peer routing all reuse it. Do not add another copy: a transport fix landed in one copy and not the other.
- Never rest-destructure (`const { ...params } = parsed`) the result of `JSON.parse` before verifying `parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)` (or `Value::Object` in Rust `serde_json`): spreading a JSON string or array enumerates every indexed character or element.
- When converting a `right`- or `bottom`-anchored DOM element into `left`/`top` coordinates on `mousedown` for dragging, disable CSS transitions before calling `getBoundingClientRect()` so mid-transition dimensions cannot corrupt the drag origin.
- Every MCP tool `inputSchema` in `rust/mcp.rs` must stay within Gemini's OpenAPI schema subset (every `type: 'array'` declares `items`, every nested `type: 'object'` declares non-empty `properties`, `required` keys exist in `properties`, and no unsupported JSON Schema keywords are used), as enforced by the recursive `tools/list` regression test in `tests/mcp_tests.rs`.

## Chrome Web Store

- Listing text and Privacy practices answers live in `docs/chrome-web-store-listing.md`; publish them and the package with `npm run store:publish` (see `docs/store-publishing.md`). Never type listing text only into the console: it is lost the next time the listing is replaced.
- The API credentials live in the macOS login Keychain, service `chrome-controller-store-api` (`client_id`, `client_secret`, `refresh_token`). `npm run store:publish -- --authorize` renews the refresh token through a loopback consent flow. Never route the client secret through a web form such as the OAuth Playground, or through a store that forgets it (the secure-clipboard vault is in-memory, at most 24 hours).

## Issues and PRs

When creating PRs:

- Always include a `## Bug Fixes` section in the PR description detailing any bugs uncovered and resolved during the task, with references to their regression tests.

## Refactoring Guidelines (LSP/MCP)

Before executing any semantic refactoring (TypeScript/JavaScript, HTML, Rust), the agent must:

1. Run diagnostics for the target file/project to verify baseline state.
2. Use symbol tools (`definition`, `references`, `hover`, `workspace symbols`) to explore impact.
3. Prefer LSP rename/code-action tools over manual text/regex edits wherever possible.
   - For TS/JS: Use `ts-js-lsp` (`typescript-language-server`).
   - For HTML: Use `html-lsp` (`vscode-html-language-server`).
   - For Rust: Use `rust-lsp` (`rust-analyzer`) and/or `rust-analyzer-native` (`rust-analyzer-mcp`).
4. After making edits, run compiler/validation checks:
   - TS/JS: `npm test`, `npm run typecheck`, `npm run lint` (if available).
   - Rust: `cargo fmt`, `cargo clippy`, `cargo test`.
5. Never perform large cross-module or architectural refactors without creating a plan first.

## Mandatory Learning Log

- Maintain the repository-wide append-only learning collection in `docs/leanings/`.
- Create exactly one Markdown file per learning in the same change whenever work reveals a resolved bug or regression, failed or misleading experiment, unexpected behavior, setup or environment trap, non-obvious constraint, important workaround, or rejected approach with reusable rationale.
- Routine successful work does not need an entry unless it produces a reusable insight.
- Follow the filename convention and exact entry structure documented in `docs/leanings/README.md`. Include the task/context, observation or failure, evidence, approaches tried and their outcomes, root cause, resolution, verification, prevention or follow-up, and the reusable learning.
- Mark uncertainty honestly. If root cause or resolution is incomplete, record the entry as `Partial` or `Open` and state what evidence is still missing.
- Keep learning files append-only by default: do not delete or rewrite older files merely to make the history cleaner. Put later discoveries in a new file that links the earlier learning.
- Exception for confirmed falsehoods: when authoritative evidence proves that an entry itself was fabricated, hallucinated, or factually false, correct or remove the false content so future agents do not reuse it.
- A confirmed-falsehood correction must never be silent. Mark the affected file `Corrected` and add a dated correction note stating what was wrong, the authoritative evidence used, and what was changed. Do not repeat removed sensitive content.
- If the evidence is incomplete or disputed, do not rewrite the original file; add a dated `Partial` or `Open` learning file that links it.
- Link relevant issues, commits, logs, or regression tests when safe and useful.
- Never place credentials, tokens, private keys, customer data, sensitive payloads, or unsanitized production evidence in learning files.

<!-- destinationworks-universal-agent-baseline:v1 -->
## Universal Delivery Baseline (v1)

These rules are the portable minimum for Destination Works repositories. Repository-specific instructions may strengthen them or name concrete commands, but must not silently weaken them.

### Evidence, scope, and decisions

- Read the repository instructions and relevant canonical docs before changing files. Check available cross-session memory when prior decisions or recurring failures may affect the work.
- While actively working, reread a repository-root `user_updates.md` at least once per minute when it exists. Treat new entries as user instructions, handle them before continuing, remove only entries that were fully handled, and never delete the file itself.
- Establish the live baseline before diagnosing or claiming completion. Prefer direct evidence from current code, tests, CI, deployed artifacts, or authenticated system state over comments, stale reports, or agent summaries.
- Preserve unrelated and user-owned changes. Use an isolated branch/worktree for broad work, stage intentionally, and never reset, clean, delete, or rewrite unrelated state to simplify a task.
- For non-trivial changes, compare 2-3 viable approaches and record the decisive tradeoffs. Proof-test material assumptions with a focused reproduction or authoritative source before committing to the design.
- Test scripted replacements and bulk mechanical edits on a disposable copy of one representative file before applying them broadly; inspect the result for collateral changes.
- Keep implementation, user/setup documentation, architecture/runtime contracts, and operator guidance synchronized in the same change.
- Store closed, well-compressible logs and temporary evidence with Brotli quality 6 when practical. Never compress an actively appended log as one stream: rotate or close it into chunks first, then compress each completed chunk. Use a format better suited to append, random access, or unsupported tooling when required, and record the reason for that exception.

### Durable learning capture

- Maintain `docs/leanings/` as the repository-wide learning collection. Create exactly one Markdown file per material resolved bug/regression, failed or misleading experiment, unexpected behavior, setup/environment trap, non-obvious constraint, important workaround, or rejected approach with reusable rationale; routine successful work needs no learning file.
- Follow the filename convention and exact entry structure in `docs/leanings/README.md`. Record the task/context, observable symptom, sanitized decisive evidence, approaches tried and why each worked or failed, root cause or honest uncertainty, resolution, verification, prevention/follow-up, reusable rule, and safe references. Use `Resolved`, `Partial`, or `Open` status truthfully.
- Keep published learning files append-only by default. Correct prior understanding with a new dated file that links the earlier learning rather than rewriting history.
- Exception: when authoritative evidence proves an existing statement was fabricated, hallucinated, or factually false, correct or remove the false content so it cannot mislead future work. Mark the affected file `Corrected` and add a dated note stating what was wrong, the authoritative evidence, and what changed; never use this exception for disputed interpretation, ordinary staleness, or changed external conditions.
- Promote the shortest prevention rule into the appropriate canonical instructions, setup guide, architecture contract, or operator runbook in the same change. Do not leave durable knowledge only in chat, commit history, a PR, or the learning collection.
- Never record secrets, credentials, private keys, customer data, sensitive payloads, device codes, or unsanitized production evidence.

### Validation and test quality

- Discover and use the repository's canonical commands; do not invent shared command names where the project does not define them.
- Use a validation ladder: fast targeted feedback while iterating, the repository pre-commit gate before commit, and the full pre-push/release-relevant gate before push. If a named gate does not exist, run the closest repository-native equivalent and document the exact evidence.
- A hook is developer feedback, not the authoritative merge gate. CI must rerun required checks from a clean checkout.
- Never weaken, skip, or replace a failing check merely to make it green. Read the failure, fix the cause, rerun the narrowest relevant test, then rerun the containing gate.
- Validate generated artifacts against their source and canonical generator. Do not hand-edit generated output or accept drift.
- Tests must cover meaningful behavior, negative/error paths, and important boundaries. Coverage is a regression signal, not a reason to add vacuous line-fillers or bypass comments.
- For non-trivial or high-risk changes, obtain an independent adversarial review of assumptions, tests, failure handling, and rollback before publication.
- Process-timeout tests must prove that descendants and inherited pipes are gone, not merely that the direct child received a signal. When an external Unix `kill` command receives a negative process-group operand, terminate option parsing with `--` and cover the Linux path.
- For user-visible UI changes, exercise the changed path in the real browser or installed application after automated tests pass; record the nearest honest evidence if UI automation is unavailable.

### Git, pull requests, and CI enforcement

- Start from current remote truth, keep commits scoped and reviewable, and verify the exact staged diff before committing. Do not mix unrelated work into one PR.
- A local pass, push, or successful agent report is not proof that remote CI passed. Confirm the remote PR head SHA and every required check on that exact revision.
- Self-merge only when branch/ruleset protection actually enforces the required checks and they all pass. If protection is unavailable, checks cannot start, or the head changed after validation, leave the PR open for owner approval.
- CI workflows must use least-privilege permissions, pinned third-party actions, explicit timeouts/concurrency, and repository-owned validation commands.
- Self-hosted workflows must target verified organization runner labels, check prerequisites early, and prefer runner-local/preinstalled toolchains and caches over dynamic marketplace installers or billing-dependent artifact/cache services.
- Prove self-hosted readiness as the runner service account with its real non-interactive `HOME`, `PATH`, permissions, working directory, and any runner-managed persisted environment snapshot; an administrator's shell or manually constructed environment is not equivalent to a real workflow job.
- Prerequisite probes must exercise the concrete subcommands and capabilities the job invokes, not infer support only from a parent runtime's major version.
- Runner services must restart after unexpected failure and terminate the complete job process group; for systemd, use `Restart=on-failure` and `KillMode=control-group`. Bound build/test parallelism to the shared host's measured memory budget and provision recovery swap without treating swap as permission for unbounded concurrency.
- Run unrelated repository or organization runner services under distinct Unix service accounts so user-scoped signals and cleanup cannot cross repository boundaries. After a runner migration, disable superseded services and watchdogs immediately; never leave a deleted registration in an automatic restart loop.
- Containers that bind-mount a reusable self-hosted worktree must write generated files as the runner UID/GID, or normalize ownership before exit even on failure. Prove a subsequent clean checkout can remove prior outputs.
- Scope runner prerequisites to the job's actual contract: native test jobs must not require release-only cross-platform emulation, while every published platform must fail closed unless its build and execution prerequisites are verified.
- PR descriptions must explain why the change was needed, what changed, approaches rejected, exact validation, bugs found/fixed with regression evidence, learning records, risk, and rollback.

### Security and supply chain

- Never store or expose credentials, tokens, private keys, customer data, sensitive payloads, device codes, or unsanitized production evidence in source, logs, fixtures, PRs, or learning records.
- Treat dependency lifecycle scripts, lockfile changes, generated code, binary downloads, workflow actions, and base images as reviewed supply-chain inputs. Pin immutable versions/digests where supported and fail on unreviewed drift.
- When JavaScript is used, prefer `.js` filenames and migrate `.mjs` references unless the user explicitly requires another extension.
- Run repository-appropriate dependency, secret, and static security checks before publication. Waive only a specific reviewed false positive with narrow evidence; never use broad exclusions that hide future findings.
- Security-sensitive configuration and deployment paths must fail closed when required identity, authorization, signing, backup, or runtime prerequisites are missing.

### Release and deployment integrity

- When the repository publishes a deployable artifact, build it once, identify it by immutable digest, and test the exact bytes that will be promoted on every published platform.
- Generate provenance/SBOM, scan, sign, and verify the same immutable artifact before promotion. Promote by digest without rebuilding.
- Separate immutable provenance tags from mutable environment pointers. Publish and verify evidence first, move the smallest mutable production pointer last, verify the live promoted state, and define an exact rollback to the previously recorded digest.
- Do not describe registry publication as runtime deployment. If no external runtime target and verification contract are configured, state that boundary and fail closed rather than claiming production delivery.
- Rehearse backup/restore and rollback through safe isolated commands that produce inspectable evidence; documentation-string checks alone are not operational proof.

<!-- /destinationworks-universal-agent-baseline:v1 -->

## Workflow Guidelines

- **Worktree Cleanup**: Once a pull request is merged, always remove its temporary git worktree (`git worktree remove <path>`) and prune stale tracking (`git worktree prune`) to prevent disk space exhaustion.
