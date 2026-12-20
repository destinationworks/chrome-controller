//! Shared protocol constants and action allowlists.
//!
//! Kept in one place so the MCP schemas, Native Messaging host, and relay server
//! never drift.

/// Actions permitted inside a `batch` request (must match `Chrome Extension/background.js`).
pub const ALLOWED_BATCH_ACTIONS: &[&str] = &[
    "createTab",
    "queryTabs",
    "selectTab",
    "removeTab",
    "updateTab",
    "executeScript",
    "clickSelector",
    "fillSelector",
    "selectOption",
    "snapshotElements",
    "getPageErrors",
    "captureScreenshot",
    "captureVideo",
    "releaseTab",
    "ensureDebugger",
    "attachDebugger",
    "detachDebugger",
    "visualizeAction",
    "evaluateOnPage",
    "getConsoleLogs",
    "cleanupManagedTabs",
    "setOverlayHidden",
    "getOverlayState",
    "sendCommand",
];

/// Raw CDP methods allowed inside batch `sendCommand` items (must match `Chrome Extension/background.js`).
pub const BATCH_CDP_METHODS: &[&str] = &["Input.insertText", "Input.dispatchMouseEvent"];

/// Actions that target a specific Chrome tab ID and therefore trigger unique tab routing across profiles.
pub const TAB_TARGETED_ACTIONS: &[&str] = &[
    "selectTab",
    "releaseTab",
    "removeTab",
    "updateTab",
    "executeScript",
    "clickSelector",
    "fillSelector",
    "selectOption",
    "snapshotElements",
    "getPageErrors",
    "attachDebugger",
    "ensureDebugger",
    "detachDebugger",
    "sendCommand",
    "visualizeAction",
    "captureScreenshot",
    "screenshot",
    "captureVideo",
    "evaluateOnPage",
    "getConsoleLogs",
    "extractSecretGuarded",
    "injectSecretGuarded",
    "hasTab",
];

/// Supported MCP JSON-RPC protocol revisions (newest first).
pub const SUPPORTED_MCP_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

/// Package/server version advertised in MCP `initialize` and CLI `--version`.
pub const SERVER_NAME: &str = "chrome-controller";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum line size accepted on the local IPC socket before auth (10 MiB).
pub const MAX_IPC_LINE_BYTES: usize = 10 * 1024 * 1024;

/// Maximum unauthenticated CNSA 2.0 handshake line size (1 MiB).
pub const MAX_IPC_HANDSHAKE_LINE_BYTES: usize = 1024 * 1024;

/// Maximum Chrome Native Messaging stdio frame size (Extension -> Host, 64 MiB).
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum Chrome Native Messaging stdio frame size (Host -> Extension, 1 MiB).
pub const MAX_HOST_TO_EXTENSION_BYTES: usize = 1024 * 1024;

/// Maximum number of actions permitted in one `batch` request (must match `Chrome Extension/background.js`).
pub const MAX_BATCH_ACTIONS: usize = 50;

/// Privacy-sensitive or destructive CDP methods blocked on top-level `sendCommand` (must match `Chrome Extension/background.js`).
pub const DISALLOWED_CDP_METHODS: &[&str] = &[
    "Network.getAllCookies",
    "Network.getCookies",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Network.clearBrowserCookies",
    "Storage.getCookies",
    "Storage.setCookies",
    "Storage.clearCookies",
    "DOM.setFileInputFiles",
    "Browser.close",
    "Browser.crash",
];

/// Maximum stdio line buffer size for the MCP server (64 MiB).
pub const MAX_MCP_STDIN_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// Returns whether `action` is in [`ALLOWED_BATCH_ACTIONS`].
pub fn is_allowed_batch_action(action: &str) -> bool {
    ALLOWED_BATCH_ACTIONS.contains(&action)
}

/// Returns whether `method` is in [`BATCH_CDP_METHODS`].
pub fn is_allowed_batch_cdp_method(method: &str) -> bool {
    BATCH_CDP_METHODS.contains(&method)
}

/// Returns whether `method` is blocked on top-level `sendCommand`.
pub fn is_disallowed_top_level_cdp_method(method: &str) -> bool {
    DISALLOWED_CDP_METHODS.contains(&method)
}

/// Returns whether `action` targets a single tab ID across profiles.
pub fn is_tab_targeted_action(action: &str) -> bool {
    TAB_TARGETED_ACTIONS.contains(&action)
}
