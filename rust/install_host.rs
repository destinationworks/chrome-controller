//! Chrome Native Messaging host manifest installer and PQC pre-provisioning.

use crate::paths::{default_discovery_dir, native_messaging_hosts_dir};
use crate::pqc::primitives::{encode_hex, random_bytes};
use crate::pqc::store::ensure_provisioned_pqc_store;
use serde_json::json;
use std::path::{Path, PathBuf};

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "chrome-controller.exe"
    } else {
        "chrome-controller"
    }
}

fn validate_regular_owned_file(path: &Path) -> Result<bool, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "Failed inspecting launcher {}: {err}",
                path.display()
            ))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Refusing symlinked launcher path: {}",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "Launcher path is not a regular file: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(format!(
                "Refusing launcher not owned by current user ({uid}): {}",
                path.display()
            ));
        }
    }
    Ok(true)
}

fn validate_hosts_dir(hosts_dir: &Path, require_exists: bool) -> Result<(), String> {
    match std::fs::symlink_metadata(hosts_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing symlinked NativeMessagingHosts directory: {}",
                    hosts_dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "NativeMessagingHosts path is not a directory: {}",
                    hosts_dir.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !require_exists => Ok(()),
        Err(err) => Err(format!("Error inspecting {}: {err}", hosts_dir.display())),
    }
}

/// Installs `com.dst.chrome_controller.json` pointing to `~/.chrome-controller/bin/chrome-controller`
/// when present (or `scripts/native-host-launcher.sh` / the resolved binary path) and provisions `~/.chrome-controller/pqc`.
pub fn run_install_host(argv: &[String], repo_root_hint: Option<&Path>) -> i32 {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        eprintln!(
            "Usage: chrome-controller install-host <extension-id> [--launcher <path>]\n\
             Example: chrome-controller install-host gocbenlgkgeaiifofilndbnaeigpplca"
        );
        return 0;
    }

    let mut extension_id: Option<String> = None;
    let mut launcher_override: Option<PathBuf> = None;
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--launcher" {
            let Some(p) = argv.get(i + 1).filter(|s| !s.trim().is_empty()) else {
                eprintln!("--launcher requires a non-empty path");
                return 1;
            };
            launcher_override = Some(PathBuf::from(p));
            i += 2;
            continue;
        }
        if let Some(p) = arg.strip_prefix("--launcher=") {
            if p.trim().is_empty() {
                eprintln!("--launcher requires a non-empty path");
                return 1;
            }
            launcher_override = Some(PathBuf::from(p));
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            eprintln!("Unknown option: {arg}");
            return 1;
        }
        if extension_id.is_none() {
            extension_id = Some(arg.clone());
        } else {
            eprintln!("Unexpected extra argument: {arg}");
            return 1;
        }
        i += 1;
    }

    let Some(ext_id) = extension_id
        .as_deref()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p')))
    else {
        eprintln!("Error: You must provide a valid 32-character Chrome extension ID.");
        eprintln!("Usage: chrome-controller install-host <extension-id>");
        eprintln!("Example: chrome-controller install-host gocbenlgkgeaiifofilndbnaeigpplca");
        return 1;
    };

    let hosts_dir = match native_messaging_hosts_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };
    if let Err(err) = validate_hosts_dir(&hosts_dir, false) {
        eprintln!("Error: {err}");
        return 1;
    }
    if let Err(err) = std::fs::create_dir_all(&hosts_dir) {
        eprintln!("Error creating {}: {err}", hosts_dir.display());
        return 1;
    }
    if let Err(err) = validate_hosts_dir(&hosts_dir, true) {
        eprintln!("Error: {err}");
        return 1;
    }

    let launcher_path = match resolve_launcher_path(launcher_override.as_deref(), repo_root_hint) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    };

    match validate_regular_owned_file(&launcher_path) {
        Ok(true) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
                use std::os::unix::io::AsRawFd;
                let mut opts = std::fs::OpenOptions::new();
                opts.read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                match opts.open(&launcher_path) {
                    Ok(file) => {
                        let meta = match file.metadata() {
                            Ok(m) => m,
                            Err(err) => {
                                eprintln!(
                                    "Error: Failed inspecting opened launcher {}: {err}",
                                    launcher_path.display()
                                );
                                return 1;
                            }
                        };
                        // SAFETY: `geteuid` has no preconditions.
                        let uid = unsafe { libc::geteuid() };
                        if !meta.is_file() || meta.uid() != uid {
                            eprintln!(
                                "Error: Refusing invalid or unowned launcher path: {}",
                                launcher_path.display()
                            );
                            return 1;
                        }
                        let new_mode = (meta.mode() & 0o777) | 0o100;
                        if (meta.mode() & 0o777) != new_mode {
                            // SAFETY: `file.as_raw_fd()` is a valid open file descriptor owned by this process.
                            let rc =
                                unsafe { libc::fchmod(file.as_raw_fd(), new_mode as libc::mode_t) };
                            if rc != 0 {
                                let err = std::io::Error::last_os_error();
                                eprintln!(
                                    "Error: Failed setting permissions on {}: {err}",
                                    launcher_path.display()
                                );
                                return 1;
                            }
                        }
                    }
                    Err(err) => {
                        if err.raw_os_error() == Some(libc::ELOOP) {
                            eprintln!(
                                "Error: Refusing symlinked launcher path: {}",
                                launcher_path.display()
                            );
                            return 1;
                        }
                        eprintln!(
                            "Error: Failed opening launcher {}: {err}",
                            launcher_path.display()
                        );
                        return 1;
                    }
                }
            }
        }
        Ok(false) => {
            // An explicit --launcher override in tests may name a launcher yet to be staged;
            // auto-resolved paths are only returned when they exist on disk.
        }
        Err(err) => {
            eprintln!("Error: {err}");
            return 1;
        }
    }

    let target_path = hosts_dir.join("com.dst.chrome_controller.json");
    match std::fs::symlink_metadata(&target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                eprintln!(
                    "Error: Refusing to overwrite symlink or non-regular manifest at {}",
                    target_path.display()
                );
                return 1;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            eprintln!("Error inspecting {}: {err}", target_path.display());
            return 1;
        }
    }

    // Provision/verify the PQC store BEFORE replacing the Native Messaging manifest on disk.
    let store = match ensure_provisioned_pqc_store(None) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Error: Failed provisioning CNSA 2.0 PQC store: {err}");
            return 1;
        }
    };

    let manifest = json!({
        "name": "com.dst.chrome_controller",
        "description": "Chrome Controller Native Messaging Host for AI Agents",
        "path": launcher_path.display().to_string(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{ext_id}/")],
    });

    let serialized = match serde_json::to_string_pretty(&manifest) {
        Ok(s) => format!("{s}\n"),
        Err(err) => {
            eprintln!("Failed serializing manifest: {err}");
            return 1;
        }
    };
    let rand_hex = match random_bytes::<6>() {
        Ok(b) => encode_hex(&*b),
        Err(err) => {
            eprintln!("Error generating temporary manifest filename: {err}");
            return 1;
        }
    };
    let tmp_path = hosts_dir.join(format!(
        ".com.dst.chrome_controller.{}.{rand_hex}.tmp",
        std::process::id()
    ));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&tmp_path)?;
        use std::io::Write;
        f.write_all(serialized.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, &target_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        eprintln!("Failed writing {}: {err}", target_path.display());
        return 1;
    }

    println!(
        "Native Messaging Host manifest installed to:\n  {}",
        target_path.display()
    );
    println!("Allowed extension origin:\n  chrome-extension://{ext_id}/");
    println!("Points to launcher:\n  {}", launcher_path.display());

    let fp_prefix = &encode_hex(&store.root_vk.fingerprint())[..24];
    let status = if store.created {
        "initialized"
    } else {
        "verified"
    };
    println!(
        "CNSA 2.0 PQC store ({status}) at:\n  {}",
        store.pqc_dir.display()
    );
    println!("SLH-DSA root fingerprint prefix:\n  {fp_prefix}");
    0
}

fn resolve_launcher_path(
    override_path: Option<&Path>,
    repo_root_hint: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = override_path {
        if !p.is_absolute() {
            return Err(format!("Launcher path must be absolute: {}", p.display()));
        }
        return Ok(p.to_path_buf());
    }

    let installed_bin = default_discovery_dir().join("bin").join(exe_name());
    if validate_regular_owned_file(&installed_bin)? && installed_bin.is_absolute() {
        return Ok(installed_bin);
    }

    if let Some(root) = repo_root_hint {
        let candidate = root.join("scripts/native-host-launcher.sh");
        if candidate.is_absolute() && validate_regular_owned_file(&candidate)? {
            return Ok(candidate);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(repo_root) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            let candidate = repo_root.join("scripts/native-host-launcher.sh");
            if candidate.is_absolute() && validate_regular_owned_file(&candidate)? {
                return Ok(candidate);
            }
        }
        if exe.is_absolute() {
            return Ok(exe);
        }
    }

    Err(
        "Could not determine an absolute launcher or binary path; pass --launcher <absolute-path>"
            .to_string(),
    )
}
