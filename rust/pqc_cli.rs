//! CLI for inspecting and provisioning CNSA 2.0 PQC IPC identity & pins.

use crate::paths::default_pqc_dir;
use crate::pqc::primitives::{encode_hex, HybridVerifyingKey, MAX_POLICY_FILE_BYTES};
use crate::pqc::store::{
    authorize_client_verifying_key, ensure_provisioned_pqc_store, inspect_pqc_client_config,
    inspect_pqc_server_config, path_present_no_follow, read_bounded_private_file,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn print_usage() {
    eprintln!(
        "Usage:\n  \
chrome-controller pqc-setup init [--pqc-dir <dir>]\n  \
chrome-controller pqc-setup status [--pqc-dir <dir>]\n  \
chrome-controller pqc-setup authorize-client <client-vk.json> [--pqc-dir <dir>]"
    );
}

/// Runs the PQC setup CLI (`init`, `status`, `authorize-client`) and returns the process exit code.
pub fn run_pqc_cli(argv: &[String]) -> i32 {
    let mut args: Vec<String> = Vec::with_capacity(argv.len());
    let mut pqc_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--pqc-dir" {
            let Some(val) = argv.get(i + 1).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                eprintln!("--pqc-dir requires a path");
                return 2;
            };
            pqc_dir = Some(PathBuf::from(val));
            i += 2;
            continue;
        }
        args.push(argv[i].clone());
        i += 1;
    }

    let cmd = args.first().map(String::as_str).unwrap_or("status");
    if cmd == "--help" || cmd == "-h" {
        print_usage();
        return 0;
    }

    match cmd {
        "init" => {
            let resolved_dir = pqc_dir.unwrap_or_else(default_pqc_dir);
            match ensure_provisioned_pqc_store(Some(&resolved_dir)) {
                Ok(store) => {
                    let out = json!({
                        "ok": true,
                        "created": store.created,
                        "pqcDir": store.pqc_dir,
                        "policySeq": store.manifest.body.policy_seq,
                        "ipcPolicy": store.manifest.body.ipc_policy.cli_string(),
                        "rootVkPath": store.pqc_dir.join("root-vk.hex"),
                        "rootVkFingerprintPrefix": &encode_hex(&store.root_vk.fingerprint())[..24],
                        "serverAuthFingerprintPrefix": &encode_hex(&store.server_auth_vk.fingerprint())[..24],
                    });
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    0
                }
                Err(err) => {
                    eprintln!("Failed provisioning PQC store: {err}");
                    1
                }
            }
        }
        "status" => {
            let resolved_dir = pqc_dir.unwrap_or_else(default_pqc_dir);
            let pqc_dir_exists = match path_present_no_follow(&resolved_dir) {
                Ok(exists) => exists,
                Err(err) => {
                    eprintln!("Failed inspecting PQC directory: {err}");
                    return 1;
                }
            };
            let client_cfg = match inspect_pqc_client_config(Some(&resolved_dir)) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("Failed loading PQC client config: {err}");
                    return 1;
                }
            };
            let server_cfg = match inspect_pqc_server_config(Some(&resolved_dir)) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("Failed loading PQC server config: {err}");
                    return 1;
                }
            };
            let root_fp_prefix = client_cfg
                .pinned_root_vk
                .as_ref()
                .map(|vk| encode_hex(&vk.fingerprint())[..24].to_string());
            let out = json!({
                "pqcDir": resolved_dir,
                "pqcDirExists": pqc_dir_exists,
                "clientPolicy": client_cfg.policy.cli_string(),
                "serverPolicy": server_cfg.policy.cli_string(),
                "minProtocolVersion": client_cfg.floor.min_protocol_version,
                "minPolicySeq": client_cfg.min_policy_seq,
                "hasPinnedRootVk": client_cfg.pinned_root_vk.is_some(),
                "hasPinnedPeerAuthVk": client_cfg.pinned_peer_auth_vk.is_some(),
                "hasPolicyManifest": server_cfg.policy_manifest.is_some(),
                "pinnedClientCount": server_cfg.pinned_client_vks.as_ref().map_or(0, Vec::len),
                "rootVkFingerprintPrefix": root_fp_prefix,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            0
        }
        "authorize-client" => {
            let Some(vk_path_str) = args.get(1) else {
                print_usage();
                return 2;
            };
            let raw = match read_bounded_private_file(
                Path::new(vk_path_str),
                MAX_POLICY_FILE_BYTES,
                false,
            ) {
                Ok(bytes) => bytes,
                Err(err) => {
                    eprintln!("Failed reading client verifying key: {err}");
                    return 1;
                }
            };
            let val: Value = match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("Invalid client verifying key JSON: {err}");
                    return 1;
                }
            };
            let vk = match HybridVerifyingKey::from_value(&val) {
                Ok(k) => k,
                Err(err) => {
                    eprintln!("Invalid client verifying key: {err}");
                    return 1;
                }
            };
            let resolved_dir = pqc_dir.unwrap_or_else(default_pqc_dir);
            if let Err(err) = authorize_client_verifying_key(&resolved_dir, &vk) {
                eprintln!("Failed authorizing client key: {err}");
                return 1;
            }
            let out = json!({
                "ok": true,
                "pqcDir": resolved_dir,
                "authorizedClientFingerprintPrefix": &encode_hex(&vk.fingerprint())[..24],
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            0
        }
        _ => {
            print_usage();
            2
        }
    }
}
