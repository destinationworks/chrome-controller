# Chrome Controller — Comprehensive User & Developer Guide

`chrome-controller` is a local bridge and Chrome extension (`p agent extension`) that lets AI agents (Pi, Claude Desktop, Antigravity, Cursor, OpenCode, etc.) interact with browser tabs cleanly and securely without stealing your mouse cursor or keyboard focus.

---

## Table of Contents

1. [Architecture & How It Works](#architecture--how-it-works)
2. [Prerequisites](#prerequisites)
3. [Path A: Chrome Web Store Installation (Recommended for Users)](#path-a-chrome-web-store-installation-recommended-for-users)
4. [Path B: Self-Development & Local Build (For Developers)](#path-b-self-development--local-build-for-developers)
5. [AI Agent & MCP Configuration](#ai-agent--mcp-configuration)
   - [Claude Desktop](#claude-desktop)
   - [Antigravity / Gemini CLI](#antigravity--gemini-cli)
   - [Cursor & Windsurf](#cursor--windsurf)
   - [Pi Coding Agent](#pi-coding-agent)
6. [Operational Modes](#operational-modes)
   - [Mode 1: Native Messaging (Primary — Zero Open Ports)](#mode-1-native-messaging-primary--zero-open-ports)
   - [Mode 2: Standalone Relay Server (HTTP/WebSocket Fallback)](#mode-2-standalone-relay-server-httpwebsocket-fallback)
7. [Visual Safety & Tab Isolation](#visual-safety--tab-isolation)
8. [Troubleshooting & FAQs](#troubleshooting--faqs)

---

## Architecture & How It Works

Traditional browser automation tools (like Puppeteer or remote CDP ports) often require opening debug ports across your network or launching isolated, separate browser windows that don't share your login sessions.

Chrome Controller takes a different approach:
- **Zero Open Network Ports**: Uses Chrome's built-in **Native Messaging** API (`stdio`) and a local Unix domain socket (`~/.chrome-controller/run/chrome-controller.sock`) restricted to your user account (`0600`).
- **Tab Isolation**: Every tab controlled by the agent is automatically moved into a dedicated, visible tab group named **`AI Tool`**. Your personal tabs are never touched or monitored.
- **On-Page HUD**: The controlled page displays an unobtrusive status overlay and visual action badges showing exact click coordinates and current agent operations.
- **No Background Spying**: The extension does **not** request access to browser history or stored cookies.

```
┌────────────────────────────────────────────────────────┐
│                      AI Agent                          │
│     (Claude Desktop / Antigravity / Cursor / Pi)       │
└──────────────────────────┬─────────────────────────────┘
                           │ (MCP / Stdio or TS API)
                           ▼
┌────────────────────────────────────────────────────────┐
│            chrome-controller MCP Bridge                │
│             (~/.chrome-controller/run/chrome-controller.sock)             │
└──────────────────────────┬─────────────────────────────┘
                           │ (Unix IPC / Stdio Framing)
                           ▼
┌────────────────────────────────────────────────────────┐
│           Chrome Native Messaging Host                 │
│         (com.dst.chrome_controller.json)               │
└──────────────────────────┬─────────────────────────────┘
                           │ (Chrome Native Messaging API)
                           ▼
┌────────────────────────────────────────────────────────┐
│           "p agent extension" (MV3)                    │
│      - AI Tool Tab Group  - Live Action HUD            │
│      - DOM Selectors      - CDP Remote Debugger        │
└────────────────────────────────────────────────────────┘
```

---

## Prerequisites

- **Google Chrome** (or Chromium-based browser with Native Messaging support).
- **Rust toolchain** (`cargo` / `rustc` stable) to build the single native binary (`chrome-controller`).
- **Node.js** v22.19.0 or higher for repository installation, Pi extension loading, and store/browser tests (the pinned development Pi SDK requires this version).
- **macOS** or **Linux** (Windows supported via WSL / native Rust target).

---

## Path A: Chrome Web Store Installation (Recommended for Users)

If you just want to use Chrome Controller with your AI agent without modifying the extension source code:

### Step 1: Install the Extension
Install **p agent extension** directly from the [Chrome Web Store](https://chromewebstore.google.com/detail/p-agent-extension/gocbenlgkgeaiifofilndbnaeigpplca).

- Extension ID: `gocbenlgkgeaiifofilndbnaeigpplca`

### Step 2: Clone and Install Dependencies
In your terminal, clone this repository and install JS tooling dependencies (optional if only building the Rust binary):

```bash
git clone https://github.com/destinationworks/chrome-controller.git
cd chrome-controller
npm install
```

### Step 3: Build, Install & Register the Native Messaging Host
Run the reinstall script to build the Rust release binary, install it to `~/.chrome-controller/bin/chrome-controller`, clean Cargo's `target/` directory (`--keep-target` skips cleanup), and register the Web Store Extension ID:

```bash
npm run reinstall -- --extension-id gocbenlgkgeaiifofilndbnaeigpplca
```

(Alternatively, run `npm run build && npm run install-host gocbenlgkgeaiifofilndbnaeigpplca`.)

This installs the binary to `~/.chrome-controller/bin/chrome-controller` (keeping `chrome-controller.previous` for rollback via `--binary ~/.chrome-controller/bin/chrome-controller.previous`) and writes the Native Messaging manifest to:
- **macOS**: `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.dst.chrome_controller.json`
- **Linux**: `~/.config/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json`

### Step 4: Verify the Setup
1. Click the **p agent extension** icon in your Chrome toolbar.
2. The popup will display:
   - **Extension ID**: `gocbenlgkgeaiifofilndbnaeigpplca`
   - **Local Host Setup Command**: shows `npm run reinstall -- --extension-id gocbenlgkgeaiifofilndbnaeigpplca`.
   - **Bridge Status**: Shows whether the native host is connected.

---

## Path B: Self-Development & Local Build (For Developers)

If you are developing features, hacking on the extension, or modifying the controller:

### Step 1: Clone and Build
```bash
git clone https://github.com/destinationworks/chrome-controller.git
cd chrome-controller
npm install
npm run build
```

### Step 2: Load the Unpacked Extension in Chrome
1. Open Chrome and navigate to `chrome://extensions`.
2. Turn on the **Developer mode** toggle in the top-right corner.
3. Click the **Load unpacked** button.
4. Select the `Chrome Extension` folder inside your cloned repository:
   `/path/to/chrome-controller/Chrome Extension`
5. Chrome will assign a local 32-character Extension ID (e.g. `abcdefghijklmnop...`).

### Step 3: Register the Native Host for Your Local ID
Copy the Extension ID shown on your `chrome://extensions` card or click the extension's popup icon to see it, then run:

```bash
npm run reinstall -- --extension-id <YOUR_LOCAL_EXTENSION_ID>
# Or register an in-repo build without reinstalling/cleaning:
# npm run install-host <YOUR_LOCAL_EXTENSION_ID>
```

For example:
```bash
npm run reinstall -- --extension-id abcdabcdabcdabcdabcdabcdabcdabcd
```

### Step 4: Developer Workflow & Scripts
- **Build, smoke-test, install to `~/.chrome-controller/bin/` & clean `target/`**: `npm run reinstall` (`scripts/install.sh`; pass `--keep-target` to preserve `target/`, or `--binary ~/.chrome-controller/bin/chrome-controller.previous` to roll back)
- **Rebuild Rust release binary + thin TS wrapper**: `npm run build` (`cargo build --release && tsc`) or `npm run typecheck`
- **Run Tests**: `npm test` (`cargo test` + TS/extension/store suites)
- **Run Linter / Rust Checks**: `npm run lint`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo fmt --all --check`
- **Package for Web Store**: `npm run package` (produces `dist/chrome-extension-v<version>.zip`)
- **Regenerate Store Artwork & Screenshot**: `npm run generate-store-assets`
- **Reloading the Extension**: After editing files in `Chrome Extension/`, click the reload (🔄) icon on `chrome://extensions`.

---

## AI Agent & MCP Configuration

Chrome Controller provides an MCP (Model Context Protocol) server compiled into the single Rust binary (`~/.chrome-controller/bin/chrome-controller mcp` after `npm run reinstall`, or `npm run --silent mcp` to keep npm banners off stdio JSON-RPC).

### Claude Desktop

Edit your Claude Desktop configuration file:
- **macOS**: `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Windows**: `%APPDATA%\Claude\claude_desktop_config.json`

```json
{
  "mcpServers": {
    "chrome-controller": {
      "command": "/Users/YOU/.chrome-controller/bin/chrome-controller",
      "args": ["mcp"]
    }
  }
}
```

### Antigravity / Gemini CLI

In `~/.gemini/antigravity/mcp_config.json` (or workspace `.agents/mcp_config.json`):

```json
{
  "mcpServers": {
    "chrome-controller": {
      "command": "/Users/YOU/.chrome-controller/bin/chrome-controller",
      "args": ["mcp"]
    }
  }
}
```

### Cursor & Windsurf

In `.cursor/mcp.json` or global Cursor settings:

```json
{
  "mcpServers": {
    "chrome-controller": {
      "command": "/Users/YOU/.chrome-controller/bin/chrome-controller",
      "args": ["mcp"]
    }
  }
}
```

### Pi Coding Agent

If you use Pi, Chrome Controller is a native extension:
```bash
pi -e /path/to/chrome-controller/src/index.ts
```

The Pi tools talk to the native host over the IPC socket first. Their errors say which side failed,
and only an unreachable socket may fall back to the HTTP relay (when `CHROME_CONTROLLER_ALLOW_RELAY=1`,
`CHROME_CONTROLLER_URL`, or `HTTP_PORT` is set; `CHROME_CONTROLLER_URL` skips IPC entirely):

- `NATIVE_IPC_UNAVAILABLE`: the socket could not be opened (no host, or a stale socket). The request
  never reached the host. With relay permission the request goes to the relay instead.
- `NATIVE_IPC_TIMEOUT`: the host accepted the request but missed its own deadline for it (see the
  timeout budget below). A healthy host waiting on a slow Chrome answers `Native Messaging request
  timed out after <N>ms` instead, so suspect a wedged host and run `npm run watchdog`.
- `NATIVE_IPC_PROTOCOL_ERROR`: the host closed or broke the connection, or sent an unreadable answer.
- A host answer with `success: false` is returned to the agent unchanged. The host is healthy; the
  command itself failed.

Timeouts and protocol errors are never replayed over the relay, because the host may already have
clicked, filled, or opened a tab. An aborted tool call is never sent to the relay either.
`chrome_controller_health` follows the same rule: when the host answers but refuses the `queryTabs`
probe, it reports `{ "success": false, "mode": "NativeMessagingIPC", "error": "..." }` instead of
consulting the relay, plus the host's own view from `hostPing` when available: `extensionConnected`,
`sensitiveExtractionInProgress`, and `browserOutputQuarantined`.

---

## Operational Modes

### Mode 1: Native Messaging (Primary — Zero Open Ports)
- **Security**: Chrome spawns `~/.chrome-controller/bin/chrome-controller native-host` directly via standard I/O (`stdio`) after `npm run reinstall -- --extension-id <ID>` (or `scripts/native-host-launcher.sh` when registered via `npm run install-host` without a prior reinstall).
- If Chrome Controller commands hang rather than fail, the native host may be wedged: the process is
  alive and its socket still accepts connections, but it answers nothing, and SIGTERM will not stop it.
  Run `npm run watchdog` to identify the state and `npm run watchdog -- --recover` to clear it. The
  extension then starts a fresh host by itself within about a minute.
- From 1.4.2 the extension connects when Chrome starts and tries again every minute while it has no host,
  so `No native host is running` normally clears by itself. If it does not (or with an older extension),
  open any http(s) page and wait up to 90 seconds. Toggle the extension off and on at
  `chrome://extensions` only when that does not help.
- MCP tool errors say which side failed. Only `NATIVE_IPC_UNAVAILABLE` means the socket could not be
  reached (no host, or a stale socket), and only that error may fall back to the HTTP relay when
  `CHROME_CONTROLLER_ALLOW_RELAY=1`:
  - `NATIVE_IPC_UNAVAILABLE`: the connection could not be opened. The request never reached the host.
  - `NATIVE_IPC_TIMEOUT`: the host accepted the request but missed its own deadline for it (see the
    timeout budget below). A healthy host waiting on a slow Chrome answers `Native Messaging request
    timed out after <N>ms` instead, so suspect a wedged host and run `npm run watchdog`.
  - `NATIVE_IPC_PROTOCOL_ERROR`: the host closed or broke the connection, or sent an unreadable answer.
  - Any other message (for example `The extensions gallery cannot be scripted.`) is the host's own
    answer, passed through unchanged. The host is healthy; the command itself failed.

  Timeouts and protocol errors are never retried automatically, because the command may already have
  run in Chrome.
- Every request's timeouts come from one budget (`rust/chrome_wait.rs`). The host waits 15 s for Chrome,
  plus the action's own working time (a recording's frames, a console-collection window, animated typing),
  up to 120 s. Agent clients wait 2 s longer than the host. So `Native Messaging request timed out after
  <N>ms` means the host is fine and Chrome did not answer, while `NATIVE_IPC_TIMEOUT` means the host itself
  missed its deadline: run `npm run watchdog`. A request that cannot finish within 120 s even on
  an instant Chrome (a longer console window, very long typing) is refused at once; split it instead.
  Set a request's wait explicitly with `requestTimeoutMs`. On `getConsoleLogs`, `timeoutMs` is the
  collection window, not a wait.
- Communication with agent processes occurs over the user-isolated Unix socket `~/.chrome-controller/run/chrome-controller.sock` (or `$XDG_RUNTIME_DIR/chrome-controller/run.sock` when that variable is set), in a directory created with mode `0700` and verified to be owned by the current user.
- No listening TCP ports are opened, preventing any local network sniffing or unauthorized local access.

### Mode 2: Standalone Relay Server (HTTP/WebSocket Fallback)
For environments where Native Messaging manifests cannot be installed (e.g. some CI pipelines, sandboxes):

```bash
npm start
```

This starts:
- HTTP API: `http://127.0.0.1:8898`
- WebSocket Server: `ws://127.0.0.1:8899`

Check health:
```bash
curl http://127.0.0.1:8898/health
```

The extension connects to the WebSocket relay only after the current browser session has received per-instance credentials through Native Messaging. If a cold session cannot complete that pairing, fallback stays disabled rather than using a shared public key.

---

## Visual Safety & Tab Isolation

1. **AI Tool Tab Group**: All tabs opened or attached by the agent are placed in a colored Chrome Tab Group labeled **`AI Tool`**.
2. **Page Title Prefix**: Controlled tab page titles are prefixed with `🤖 `.
3. **On-Page HUD**: An action bar at the top of the webpage displays current actions in real-time.
4. **Cleanup Tabs Command**: Use `chrome_cleanup_ai_tabs` to release markers, or pass `closeTabs: true` to close all managed tabs. The relay key remains in private discovery/session state and must not be copied into shell history.

---

## Troubleshooting & FAQs

### Guarded target admission and quarantine

Guarded extraction and injection first ask the connected worker to acknowledge the
requested tab ID using metadata only. This preflight does not read page content,
reserve a protected tab, or send a value/expression. A missing tab (or one this
browser profile cannot see), malformed acknowledgment, or older worker refuses the
operation without closing any tab or quarantining the host. A tab that exists but
cannot be scripted (for example `chrome://` pages or the Chrome Web Store) is still
admitted; the page operation then fails and the host closes that tab. The preflight
uses `targetTabId`, rather than
`tabId`, so an older worker cannot reserve a guard for an unsupported action.
Native host and extension support must both be deployed before guarded transfer
works; there is no fallback to the legacy secret operation. IPC clients must
budget the routing round trip and all three ordinary round trips (admission, page
operation, recovery close) plus their response margin; a client timeout may
otherwise conceal the host's definitive fail-closed answer.

### Several Chrome profiles: routing and `profileId`

With more than one Chrome profile connected, the leader host first asks every
profile whether it owns the tab (`hasTab`), then forwards the request to the owner.
Each probe is an ordinary Chrome round trip and waits up to `ROUTING_PROBE_WAIT_MS`
(15 s, `rust/chrome_wait.rs`); on a heavily loaded machine these round trips take
several seconds, so the probes are never capped below one. An ordinary action
proceeds `ROUTING_COLLISION_GRACE_MS` (800 ms) after one profile claims the tab, so
a silent profile delays it by at most that. IPC clients budget one routing round
trip on top of each request's own wait.

A guarded action waits for every profile to answer. A profile that holds a
protected tab refuses `hasTab` through its output lock; for a guarded action the
host then asks that profile for metadata-only target admission instead, so a
second guarded action in the same profile still routes. A locked profile that does
not own the tab cannot prove it, so an unqualified guarded action fails closed with
`Cannot verify unique tabId ...; pass profileId explicitly`. A tab no profile
claims fails with `Guarded target routing failed: ...; no secret operation started`,
which is distinct from an admission refusal by the owning profile.

A new tab or window goes to the profile that has the requested window, else to
the best-placed responsive profile (focused window, then any window, then any
tab); routing stops early only on a focused profile. A batch routes all its tab
and createTab items in one routing phase. Ownership probes left running after an
early exit answer only ids and flags, so they never hold a guarded action off.

A batch whose items run on different profiles has one time budget. Each item starts
only if its longest possible wait still fits what is left (its Chrome wait here, or
the forward wait on another profile). An item that does not fit is reported as
`Not started: this item may need N ms but only M ms of the batch's time budget is
left`; nothing is sent for it, and the batch still answers inside the client's wait.
Send such items again as a new request. Batches whose items' worst cases exceed the
120 s cap (long animated typing or video across profiles) can therefore report late
items as not started even when they would have finished in time; split them.

Pass `profileId` (reported by `chrome_query_tabs` and `chrome_create_tab`) whenever
more than one profile is connected: the request then goes straight to that profile
with no probing. secure-clipboard-mcp's browser tools accept it as `profile_id`.

### Concurrent clients in one profile

Send independent page commands to different tabs. The extension reserves each
target tab for the lifetime of the request it receives, across Native Messaging
and the relay. A batch delivered together reserves all of its tabs before the
first item runs. Its own sequential or parallel mode still applies. When the
host splits a batch across profiles, each worker sees separate requests.

If another request holds a target, the worker replies
`Not started: tab is busy with another request`. Wait for the owner to finish,
verify the target again, and retry only the refused request or item. Never
replay an entire split batch or a timed-out action on this basis. Managed-tab
cleanup excludes page commands across the profile. Routing probes, explicit
release, shared console listeners and protected operations keep their existing
rules. This is per-request exclusion, not ownership across a series of calls.
Use a sequential batch for ordered input on one tab.

A tab can still disappear or navigate after admission. An uncertain failure once
the actual secret operation begins retains the existing close-or-quarantine
behavior. Admission proves target existence in the connected profile at that
instant; it does not pin an origin or recover an already quarantined process.
Never clear quarantine or restart an active host based only on `pending=0`.
Follow the guard-history and expiry requirements below and preserve unrelated tabs.

### Runtime update checklist

1. Record the source revision and package version, then run `npm ci --ignore-scripts`,
   `npm run typecheck`, `npm run lint`, `npm test`, `npm run build`, and `npm audit --audit-level=low`.
   On macOS, use a short private `TMPDIR` for tests so generated Unix socket paths fit.
   Verify CI on the merged commit before updating the runtime. Advisory data can change
   between a passing pull request and the build on `main`, even with an identical lockfile.
   The Pi CLI is a pinned development dependency and an optional runtime peer. MCP-only
   installations can omit development dependencies after building; they do not need Pi.
2. Run `npm run watchdog` and record the running host PID. A build changes files on disk,
   not code already loaded by that PID. Inspect the extension's version and source at
   `chrome://extensions`; repository, bridge and Web Store versions can differ.
3. Before disabling, reloading or updating the extension, finish concurrent controller
   requests and let secret guards expire. Chrome clears extension session storage on
   reload/disable/update; native-host exit also clears its in-memory redaction guards.
   Older `hostPing` responses expose pending requests, extraction and quarantine state,
   but do not prove that every redaction guard expired. Establish recent guarded-operation
   history before restarting; an idle health response alone is insufficient.
4. Preserve the native-host manifest before testing an unpacked extension. The installer
   replaces its allowlist with one supplied ID. Keep the Store installation available for
   rollback, register only the exact intended origins, and enable only one extension
   against a given IPC socket. Do not restart Chrome or clear profiles, cookies or tabs.
5. Prove the resulting version using a disposable localhost page: Unicode input through
   `chrome_type_text`, selection, click, DOM readback and screenshot through Pi. Basic DOM
   fill/click success does not prove that the input CDP batch path works. Never run global
   managed-tab cleanup in a shared browser; close only the test's recorded tab IDs.

### DOM command acknowledgements and batches

`clickSelector`, `fillSelector`, `selectOption`, `snapshotElements` and `getPageErrors`
require a positive safe integer `tabId` and an explicit successful content-script reply.
A missing receiver, selector failure or malformed reply produces a generic error; failed
page payloads are not returned. Optional HUD delivery remains best effort so a page that
cannot display the HUD can still accept an independent CDP command.

Every batch item supplies its own `action` and required `tabId`; a top-level batch target
is not inherited. Invalid DOM targets reject the whole batch before any item starts in
either mode. A valid target whose content handler fails marks that item unsuccessful:
sequential mode stops by default, while `stopOnError: false` continues and keeps the
aggregate result unsuccessful. This acknowledgement proves handler completion; verify
the actual input value, selection or click effect separately when checking a workflow.

Manual verification: on a disposable localhost form, enter Unicode through Pi's
`chrome_type_text`, select an option, click and inspect the resulting DOM state. Then
click a missing selector and send a batch with a missing DOM `tabId`; both must fail,
and an earlier item in the invalid batch must not mutate the page. Keep a pending Web
Store revision intact when testing a newer unpacked candidate locally.


### Q: Popup says "Disconnected / Local bridge not running"
1. Verify you ran `npm run reinstall -- --extension-id <EXTENSION_ID>` (or `npm run build && npm run install-host <EXTENSION_ID>`) with your exact Extension ID.
2. Confirm `~/.chrome-controller/bin/chrome-controller` exists and is executable (or, if using the in-repo launcher fallback, make sure `scripts/native-host-launcher.sh` is executable):
   ```bash
   chmod +x ~/.chrome-controller/bin/chrome-controller
   ```

### Q: What is the Web Store Extension ID?
The Chrome Web Store extension ID is:
`gocbenlgkgeaiifofilndbnaeigpplca`

### Q: Where is the Native Messaging manifest stored?
- **macOS**:
  `~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.dst.chrome_controller.json`
- **Linux**:
  `~/.config/google-chrome/NativeMessagingHosts/com.dst.chrome_controller.json`

### Q: Can Chrome Controller read my passwords or bank accounts?
No. The extension does not request permissions for stored cookies or browsing history, and by design it only attaches to tabs created or explicitly selected by the agent inside the `AI Tool` group.
