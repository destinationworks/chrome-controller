//! Single-binary CLI entrypoint for `chrome-controller`.
//!
//! Subcommands:
//! - `native-host` (also auto-selected when Chrome launches with `chrome-extension://<id>/`)
//! - `mcp`
//! - `watchdog`
//! - `pqc-setup`
//! - `relay` / `server`
//! - `install-host`
//! - `call`

use chrome_controller::constants::{SERVER_NAME, SERVER_VERSION};
use chrome_controller::install_host::run_install_host;
use chrome_controller::mcp::run_mcp_stdio_server;
use chrome_controller::native_host::run_native_host_cli;
use chrome_controller::pi_bridge::run_pi_call_cli;
use chrome_controller::pqc_cli::run_pqc_cli;
use chrome_controller::relay_server::run_relay_server_cli;
use chrome_controller::watchdog::run_watchdog_cli;
use std::path::Path;
use std::process::ExitCode;

fn print_help() {
    println!(
        "{SERVER_NAME} {SERVER_VERSION}

Usage: chrome-controller <subcommand> [args...]

Subcommands:
  native-host       Run the Chrome Native Messaging host (stdio + PQC IPC mesh)
  mcp               Run the MCP stdio JSON-RPC 2.0 server
  watchdog          Probe the native host (`hostPing`) and optionally `--recover`
  pqc-setup         Manage CNSA 2.0 PQC keys and pins (`init`, `status`, `authorize-client`)
  relay | server    Run the loopback HTTP + WebSocket fallback relay server
  install-host      Install the Chrome NativeMessagingHosts manifest & provision PQC store
  call              Execute a single Pi bridge command (`--op health|request|...`)

Global options:
  -h, --help        Print help information
  -V, --version     Print version information"
    );
}

fn run_with_runtime<F: std::future::Future<Output = i32>>(
    rt: std::io::Result<tokio::runtime::Runtime>,
    fut: F,
) -> i32 {
    match rt {
        Ok(rt) => {
            let code = rt.block_on(fut);
            // `tokio::io::stdin()` uses an internal `spawn_blocking` thread that stays blocked
            // until EOF. Bound shutdown so `Runtime::drop` does not hang forever when Chrome
            // leaves the Native Messaging stdin pipe open on SIGTERM/SIGINT.
            rt.shutdown_timeout(std::time::Duration::from_millis(250));
            code
        }
        Err(err) => {
            eprintln!("Failed initializing async runtime: {err}");
            1
        }
    }
}

fn run_current_thread<F: std::future::Future<Output = i32>>(fut: F) -> i32 {
    run_with_runtime(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        fut,
    )
}

fn run_multi_thread<F: std::future::Future<Output = i32>>(fut: F, workers: usize) -> i32 {
    run_with_runtime(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build(),
        fut,
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let exe_name = args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");

    // Chrome Native Messaging passes `chrome-extension://<id>/` as argv[1] without subcommands.
    let first_arg = args.get(1).map(String::as_str);
    if exe_name.starts_with("chrome-controller-native-host")
        || first_arg.is_some_and(|a| a.starts_with("chrome-extension://"))
    {
        let code = run_multi_thread(run_native_host_cli(&args[1..]), 2);
        return ExitCode::from(code as u8);
    }

    let Some(subcmd) = first_arg else {
        print_help();
        return ExitCode::from(2);
    };

    let code = match subcmd {
        "-h" | "--help" | "help" => {
            print_help();
            0
        }
        "-V" | "--version" | "version" => {
            println!("{SERVER_NAME} {SERVER_VERSION}");
            0
        }
        "native-host" => run_multi_thread(run_native_host_cli(&args[2..]), 2),
        "mcp" => {
            if args[2..].iter().any(|a| a == "-h" || a == "--help") {
                println!(
                    "{SERVER_NAME} {SERVER_VERSION}\n\nUsage: chrome-controller mcp\n\nRun the MCP stdio JSON-RPC 2.0 server over stdin/stdout."
                );
                0
            } else if let Some(extra) = args.get(2) {
                eprintln!("Unknown option for mcp: {extra}\nUsage: chrome-controller mcp");
                2
            } else {
                run_current_thread(run_mcp_stdio_server())
            }
        }
        "watchdog" => run_current_thread(run_watchdog_cli(&args[2..])),
        "pqc-setup" => run_pqc_cli(&args[2..]),
        "relay" | "server" => {
            if args[2..].iter().any(|a| a == "-h" || a == "--help") {
                println!(
                    "{SERVER_NAME} {SERVER_VERSION}\n\nUsage: chrome-controller {subcmd}\n\nRun the loopback HTTP + WebSocket fallback relay server (configured via HTTP_PORT, WS_PORT, API_KEY, CHROME_CONTROLLER_INSTANCE)."
                );
                0
            } else if let Some(extra) = args.get(2) {
                eprintln!(
                    "Unknown option for {subcmd}: {extra}\nUsage: chrome-controller {subcmd}"
                );
                2
            } else {
                run_multi_thread(run_relay_server_cli(), 2)
            }
        }
        "install-host" => run_install_host(&args[2..], None),
        "call" => run_current_thread(run_pi_call_cli(&args[2..])),
        other => {
            eprintln!("Unknown subcommand: {other}\n");
            print_help();
            2
        }
    };

    ExitCode::from(code as u8)
}
