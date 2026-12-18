# 2026-12-15 — Single-binary Rust migration, CNSA 2.0 wire parity, and MCP startup latency

- **Status:** Resolved
- **Task/context:** Ported the `chrome-controller` Native Messaging host, CNSA 2.0 PQC IPC transport/store, multi-profile leader-peer mesh, guarded secret extraction/injection, MCP stdio server, watchdog, HTTP/WS relay server, and CLI tooling from TypeScript/Node.js into a single pure-Rust binary (`chrome-controller`), retaining only a thin TypeScript Pi extension wrapper (`src/index.ts`).
- **Unexpected observation or failure:**
  1. Initial Node.js MCP servers suffered multi-hundred-millisecond cold starts and heavy RSS due to `@modelcontextprotocol/sdk` + `@noble/*` module initialization on every startup.
  2. When migrating PQC and Native Messaging to Rust under parallel verification and integration tests, several subtle cross-language and OS traps surfaced:
     - **PQC writer race & store TOCTOU:** Concurrent outbound PQC frames sharing mutable TX sequence state or unserialized `.provision.lock` checks risked non-monotonic sequence numbers or overwriting store keys.
     - **Zombie PID `kill(pid, 0)` on Unix:** An exited child not yet reaped via `waitpid` stays alive to `kill(pid, 0)` (`Z` state), causing `process_alive` to misclassify dead processes as still needing `SIGKILL`.
     - **Same-process `execFileSync` event-loop deadlock in Node tests:** Invoking `chrome-controller call` synchronously while the same Node process hosted the mock HTTP relay / fake Chrome responder starved the Node event loop until the 15s Chrome timeout.
     - **Stale `target/release` shadowing `target/debug`:** Preferring `target/release` unconditionally over `target/debug` causes `cargo test`-only edits to run stale release binaries from TS wrappers unless mtimes or build order are aligned.
     - **Relay CLI port hint mismatch:** `RelayServerConfig::default()` initialized `http_port: 0, ws_port: 0` even for CLI `chrome-controller relay`, ignoring `HTTP_PORT=8898` and `WS_PORT=8899`.
- **Evidence:**
  - Release `mcp` benchmark (`target/release/chrome-controller mcp`): cold `initialize` ~8 ms (`~2.9 MB` RSS); 12-way parallel `initialize` max RSS `< 3 MB`.
  - Cross-language test vectors (`tests/fixtures/pqc_ts_vectors.json`) verified SHA-384 transcripts, HKDF-SHA384, HMAC-SHA384, AES-256-GCM AAD, hybrid X25519+ML-KEM-1024 KEM, Ed25519+ML-DSA-87 signatures, and SLH-DSA-SHA2-256f signed policy manifests bit-for-bit against the prior TypeScript implementation.
- **Approaches tried:**
  - **Attempt:** Dual-language daemon (Node orchestrating a helper) vs single Rust binary with pure-Rust RustCrypto/Dalek crates (`ml-kem`, `ml-dsa`, `slh-dsa`, `ed25519-dalek`, `x25519-dalek`, `aes-gcm`, `tokio`, `hyper`, `tokio-tungstenite`).
    - **Outcome:** Worked cleanly with zero C build dependencies, single-source protocol constants/budgets, and sub-10ms cold startup for `mcp`/`watchdog`/`call` using a current-thread Tokio runtime (deferring PQC disk I/O past `initialize` / `tools/list`).
  - **Attempt:** Keeping naive `O(N)` line scanning or unconditionally capping PQC frames at `10 MiB` (`MAX_IPC_LINE_BYTES`).
    - **Outcome:** Fixed via incremental cursor scanning (`IncrementalLineReader`), capping unauthenticated handshake lines at `10 MiB` and raising authenticated PQC lines to `260 MiB` (`MAX_IPC_RESPONSE_LINE_BYTES`) to accommodate ~4x JSON byte-array ciphertext expansion of 64 MiB Chrome frames.
- **Root cause:** Cross-language divergence arises whenever timeouts, schemas, PQC serialization, and lock epochs live in two implementations; meanwhile, async/OS edge cases (`Z` zombie processes, pre-auth signature mutation, PQC blocking on current-thread executors, and `mtime` binary resolution) only surface under adversarial integration testing.
- **Resolution:**
  - Consolidated all protocol logic into modular `rust/*` crates behind `target/release/chrome-controller` (`native-host`, `mcp`, `watchdog`, `pqc-setup`, `relay`, `install-host`, `call`), keeping `src/index.ts` as a thin async `spawn` bridge.
  - Serialized PQC store provisioning/floor/allowlist mutations under PID-aware locks, verified peer signatures before mutating sequence/floor state, rechecked `output_lock_epoch` + `in_flight_ordinary_ops` after `.await` in `native_host.rs`, added zombie `Z` stat checks in `watchdog::process_alive`, and selected newer binary mtime in `scripts/binary-path.js` / `src/index.ts`.
  - Documented `[profile.dev] debug = "line-tables-only"` in `Cargo.toml` to stay well inside tight macOS disk budgets during debug + LTO release builds.
- **Verification:** `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo build --release`, `npm run typecheck`, `npm run lint`, and `npm test` (all Rust unit/integration suites + kept Playwright/extension/store/Pi TypeScript tests) plus live release CLI/MCP benchmarks and live Chrome checks.
- **Prevention/follow-up:**
  - Run `cargo build --release` before TS tests in CI and releases (`npm run build`), keep `Cargo.lock` committed, and isolate all PQC/socket/instance environment variables via RAII guards in every test.
- **Reusable learning:** When consolidating a multi-transport protocol stack into one Rust binary with a thin scripting wrapper, eliminate dual copies immediately once parity is proven, defer heavy crypto/disk init past `mcp` `initialize`/`tools/list`, offload blocking PQC ops from current-thread runtimes via `spawn_blocking`, and resolve binaries by mtime so debug test runs never exercise stale release artifacts.
- **References:** `Cargo.toml`, `rust/main.rs`, `rust/pqc/`, `rust/native_host.rs`, `rust/mcp.rs`, `rust/chrome_wait.rs`, `rust/watchdog.rs`, `src/index.ts`, `.github/workflows/ci.yml`.
