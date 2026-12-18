//! Single-binary Rust core for `chrome-controller`:
//! Native Messaging host, MCP stdio server, watchdog, PQC IPC, relay, and CLI bridge.

pub mod chrome_wait;
pub mod constants;
pub mod discovery;
pub mod error;
pub mod guarded;
pub mod install_host;
pub mod ipc_client;
pub mod mcp;
pub mod native_host;
pub mod paths;
pub mod pi_bridge;
pub mod pqc;
pub mod pqc_cli;
pub mod relay_client;
pub mod relay_server;
pub mod tool_helpers;
pub mod watchdog;
