//! Cross-platform path resolution for IPC sockets, PID files, discovery records, and PQC stores.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
fn unix_passwd_home_dir() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: `getuid` has no preconditions.
    let uid = unsafe { libc::getuid() };
    let mut buf_len = 4096usize;
    loop {
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut buf = vec![0u8; buf_len];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `result` are valid writable pointers for the duration of the call.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 1024 * 1024 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: `rc == 0` and non-null `result` mean `pwd` is initialized.
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_dir.is_null() {
            return None;
        }
        let dir_bytes = unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes();
        if dir_bytes.is_empty() {
            return None;
        }
        return Some(PathBuf::from(OsStr::from_bytes(dir_bytes)));
    }
}

/// Returns the user's home directory, checking `HOME` / `getpwuid_r` (Unix) and `USERPROFILE` (Windows).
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
            .or_else(unix_passwd_home_dir)
    }
}

/// Returns `~/.chrome-controller` (never falling back to cwd `"."` on Unix).
pub fn default_discovery_dir() -> PathBuf {
    #[cfg(windows)]
    let fallback = || PathBuf::from(r"C:\nonexistent-chrome-controller-home");
    #[cfg(not(windows))]
    let fallback = || PathBuf::from("/nonexistent-chrome-controller-home");
    home_dir()
        .unwrap_or_else(fallback)
        .join(".chrome-controller")
}

/// Resolves the Native Messaging IPC socket / Windows named pipe path.
///
/// Precedence:
/// 1. `CHROME_CONTROLLER_SOCKET` (trimmed, when non-empty; honored on Unix and Windows)
/// 2. Unix: `$XDG_RUNTIME_DIR/chrome-controller/run.sock` (trimmed, absolute only)
/// 3. Unix: `~/.chrome-controller/run/chrome-controller.sock` / Windows: `\\.\pipe\chrome-controller-ipc`
pub fn get_socket_path() -> PathBuf {
    if let Ok(custom) = std::env::var("CHROME_CONTROLLER_SOCKET") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\chrome-controller-ipc")
    }
    #[cfg(not(windows))]
    {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = runtime_dir.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
                return PathBuf::from(trimmed)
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
        let default_pipe = r"\\.\pipe\chrome-controller-ipc";
        let raw = socket_path.to_string_lossy();
        if raw.eq_ignore_ascii_case(default_pipe) {
            return default_discovery_dir()
                .join("run")
                .join("chrome-controller.pid");
        }
        let digest = crate::pqc::primitives::sha384_domain(
            b"chrome-controller/windows-pid-path/v1",
            &[raw.to_ascii_lowercase().as_bytes()],
        );
        let suffix = &crate::pqc::primitives::encode_hex(&digest)[..16];
        default_discovery_dir()
            .join("run")
            .join(format!("chrome-controller-{suffix}.pid"))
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
    use std::io::Read;
    let pid_path = pid_file_path_for_socket(socket_path);
    #[cfg(unix)]
    let raw = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = opts.open(&pid_path).ok()?;
        let meta = file.metadata().ok()?;
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        if !meta.is_file() || meta.uid() != uid || (meta.mode() & 0o022) != 0 || meta.len() > 64 {
            return None;
        }
        let mut buf = String::new();
        file.take(65).read_to_string(&mut buf).ok()?;
        if buf.len() > 64 {
            return None;
        }
        buf
    };
    #[cfg(not(unix))]
    let raw = {
        let meta = fs::symlink_metadata(&pid_path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 64 {
            return None;
        }
        let file = fs::OpenOptions::new().read(true).open(&pid_path).ok()?;
        let mut buf = String::new();
        file.take(65).read_to_string(&mut buf).ok()?;
        if buf.len() > 64 {
            return None;
        }
        buf
    };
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
