//! Cross-platform path resolution for IPC sockets, PID files, discovery records, and PQC stores.

use std::fs;
use std::path::{Path, PathBuf};

/// Returns the user's home directory, checking `HOME` (Unix) and `USERPROFILE` (Windows).
pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Returns `~/.chrome-controller`.
pub fn default_discovery_dir() -> PathBuf {
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".chrome-controller")
}

/// Resolves the Native Messaging IPC socket / Windows named pipe path.
///
/// Precedence on Unix:
/// 1. `CHROME_CONTROLLER_SOCKET` (when non-empty)
/// 2. `$XDG_RUNTIME_DIR/chrome-controller/run.sock` (when non-empty)
/// 3. `~/.chrome-controller/run/chrome-controller.sock`
pub fn get_socket_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\chrome-controller-ipc")
    }
    #[cfg(not(windows))]
    {
        if let Ok(custom) = std::env::var("CHROME_CONTROLLER_SOCKET") {
            if !custom.is_empty() {
                return PathBuf::from(custom);
            }
        }
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            if !runtime_dir.is_empty() {
                return PathBuf::from(runtime_dir)
                    .join("chrome-controller")
                    .join("run.sock");
            }
        }
        default_discovery_dir()
            .join("run")
            .join("chrome-controller.sock")
    }
}

/// Returns the PID file path associated with `socket_path`.
pub fn pid_file_path_for_socket(socket_path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = socket_path;
        default_discovery_dir()
            .join("run")
            .join("chrome-controller.pid")
    }
    #[cfg(not(windows))]
    {
        socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("chrome-controller.pid")
    }
}

/// Reads and validates the positive integer PID stored for `socket_path`, returning `None` if missing or invalid.
pub fn read_host_pid(socket_path: &Path) -> Option<u32> {
    let pid_path = pid_file_path_for_socket(socket_path);
    #[cfg(unix)]
    let raw = {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut opts = fs::OpenOptions::new();
        opts.read(true).custom_flags(libc::O_NOFOLLOW);
        let mut file = opts.open(&pid_path).ok()?;
        let meta = file.metadata().ok()?;
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        if !meta.is_file() || meta.uid() != uid || meta.len() > 64 {
            return None;
        }
        let mut buf = String::new();
        file.read_to_string(&mut buf).ok()?;
        buf
    };
    #[cfg(not(unix))]
    let raw = fs::read_to_string(&pid_path).ok()?;
    let pid: u32 = raw.trim().parse().ok()?;
    if pid > 0 {
        Some(pid)
    } else {
        None
    }
}

/// Resolves the CNSA 2.0 PQC store directory (`CHROME_CONTROLLER_PQC_DIR` or `~/.chrome-controller/pqc`).
pub fn default_pqc_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("CHROME_CONTROLLER_PQC_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_discovery_dir().join("pqc")
}

/// Returns the Chrome Native MessagingHosts manifest directory for the current platform.
pub fn native_messaging_hosts_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        Err(
            "Chrome on Windows registers Native Messaging manifests via the Windows Registry \
             (HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.dst.chrome_controller), \
             not a per-user directory"
                .to_string(),
        )
    }
    #[cfg(not(windows))]
    {
        let home = home_dir().ok_or_else(|| "Cannot determine user home directory".to_string())?;
        #[cfg(target_os = "macos")]
        {
            Ok(home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                let xdg_path = PathBuf::from(&xdg);
                if xdg_path.is_absolute() {
                    return Ok(xdg_path.join("google-chrome/NativeMessagingHosts"));
                }
            }
            Ok(home.join(".config/google-chrome/NativeMessagingHosts"))
        }
    }
}
