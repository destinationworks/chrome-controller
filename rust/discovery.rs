//! Private discovery file management (`~/.chrome-controller/<instance>.json`)
//! for the HTTP/WebSocket relay fallback.

use crate::paths::default_discovery_dir;
use getrandom::SysRng;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MIN_RELAY_KEY_BYTES: usize = 32;
const MAX_DISCOVERY_BYTES: usize = 64 * 1024;

/// Metadata written to `~/.chrome-controller/<instance>.json` by the relay server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryInfo {
    pub http_port: u16,
    pub ws_port: u16,
    pub api_key: String,
    pub pid: u32,
    pub started_at: String,
}

/// Validates and normalizes a relay instance name (`1-64` `[A-Za-z0-9._-]`, starting with alnum).
pub fn normalize_instance_name(instance: &str) -> Result<String, String> {
    let bytes = instance.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(
            "Chrome Controller instance must be 1-64 letters, digits, dots, underscores, or hyphens"
                .to_string(),
        );
    }
    Ok(instance.to_string())
}

/// Generates a 32-byte base64url relay API key using the OS CSPRNG.
pub fn generate_relay_api_key() -> Result<String, String> {
    use base64::Engine;
    use getrandom::rand_core::TryRng;
    let mut bytes = [0u8; MIN_RELAY_KEY_BYTES];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| format!("CSPRNG error generating relay API key: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// Validates that a relay API key is at least [`MIN_RELAY_KEY_BYTES`] UTF-8 bytes.
pub fn validate_relay_api_key(api_key: &str) -> Result<String, String> {
    if api_key.len() < MIN_RELAY_KEY_BYTES {
        return Err(format!(
            "Chrome Controller relay API key must contain at least {MIN_RELAY_KEY_BYTES} bytes"
        ));
    }
    Ok(api_key.to_string())
}

/// Formats the current UTC timestamp in ISO-8601 (`YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn current_iso8601_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil-from-days conversion.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Lightweight validation of ISO-8601 / RFC-style timestamps (`Date.parse` parity for discovery records).
pub fn is_valid_timestamp_string(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() < 10 {
        return false;
    }
    let bytes = trimmed.as_bytes();
    // Accept standard ISO-8601 YYYY-MM-DD[T| ]HH:MM:SS(.fff)?(Z|+HH:MM|-HH:MM)
    let is_digits = |s: &[u8]| s.iter().all(|b| b.is_ascii_digit());
    if !is_digits(&bytes[0..4]) || bytes[4] != b'-' || !is_digits(&bytes[5..7]) || bytes[7] != b'-'
    {
        return false;
    }
    let year: i32 = match trimmed[0..4].parse() {
        Ok(y) => y,
        Err(_) => return false,
    };
    let month: u32 = match trimmed[5..7].parse() {
        Ok(m) if (1..=12).contains(&m) => m,
        _ => return false,
    };
    if !is_digits(&bytes[8..10]) {
        return false;
    }
    let day: u32 = match trimmed[8..10].parse() {
        Ok(d) if (1..=31).contains(&d) => d,
        _ => return false,
    };
    let max_day = match month {
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > max_day {
        return false;
    }
    if bytes.len() == 10 {
        return true;
    }
    if !matches!(bytes[10], b'T' | b't' | b' ') || bytes.len() < 19 {
        return false;
    }
    if !is_digits(&bytes[11..13])
        || bytes[13] != b':'
        || !is_digits(&bytes[14..16])
        || bytes[16] != b':'
        || !is_digits(&bytes[17..19])
    {
        return false;
    }
    let hour: u32 = trimmed[11..13].parse().unwrap_or(99);
    let min: u32 = trimmed[14..16].parse().unwrap_or(99);
    let sec: u32 = trimmed[17..19].parse().unwrap_or(99);
    if hour > 23 || min > 59 || sec > 60 {
        return false;
    }
    let mut pos = 19;
    if pos < bytes.len() && bytes[pos] == b'.' {
        pos += 1;
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == start {
            return false;
        }
    }
    if pos == bytes.len() {
        return true;
    }
    let tz = &trimmed[pos..];
    if tz == "Z" || tz == "z" {
        return true;
    }
    if (tz.starts_with('+') || tz.starts_with('-')) && tz.len() == 6 && tz.as_bytes()[3] == b':' {
        return is_digits(&tz.as_bytes()[1..3]) && is_digits(&tz.as_bytes()[4..6]);
    }
    false
}

fn validate_discovery_info(info: DiscoveryInfo) -> Result<DiscoveryInfo, String> {
    if info.http_port == 0 || info.ws_port == 0 {
        return Err("Chrome Controller discovery ports are invalid".to_string());
    }
    validate_relay_api_key(&info.api_key)?;
    if info.pid == 0 {
        return Err("Chrome Controller discovery PID is invalid".to_string());
    }
    if !is_valid_timestamp_string(&info.started_at) {
        return Err("Chrome Controller discovery start time is invalid".to_string());
    }
    Ok(info)
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn assert_owned_by_current_user(meta: &fs::Metadata, label: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        if meta.uid() != uid {
            return Err(format!("{label} is not owned by the current user"));
        }
    }
    let _ = meta;
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(existing) = fs::symlink_metadata(dir) {
        if is_symlink_or_reparse(&existing) || !existing.file_type().is_dir() {
            return Err("Chrome Controller discovery path must be a real directory".to_string());
        }
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|e| format!("Failed creating discovery dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::os::unix::io::AsRawFd;
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .map_err(|e| {
                format!("Chrome Controller discovery path must be a real directory: {e}")
            })?;
        let meta = dir_file
            .metadata()
            .map_err(|e| format!("Failed inspecting discovery dir: {e}"))?;
        if !meta.file_type().is_dir() {
            return Err("Chrome Controller discovery path must be a real directory".to_string());
        }
        assert_owned_by_current_user(&meta, "Chrome Controller discovery directory")?;
        if (meta.mode() & 0o077) != 0 {
            // SAFETY: `dir_file` is an open directory fd opened with O_DIRECTORY | O_NOFOLLOW.
            let rc = unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) };
            if rc != 0 {
                return Err(format!(
                    "Failed setting discovery dir mode: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(dir)
            .map_err(|e| format!("Failed inspecting discovery dir: {e}"))?;
        if is_symlink_or_reparse(&meta) || !meta.file_type().is_dir() {
            return Err("Chrome Controller discovery path must be a real directory".to_string());
        }
        assert_owned_by_current_user(&meta, "Chrome Controller discovery directory")?;
    }
    Ok(())
}

fn assert_private_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .map_err(|e| {
                format!("Chrome Controller discovery path must be a real directory: {e}")
            })?;
        let meta = dir_file
            .metadata()
            .map_err(|e| format!("Failed inspecting discovery dir: {e}"))?;
        if !meta.file_type().is_dir() {
            return Err("Chrome Controller discovery path must be a real directory".to_string());
        }
        assert_owned_by_current_user(&meta, "Chrome Controller discovery directory")?;
        if (meta.mode() & 0o077) != 0 {
            return Err("Chrome Controller discovery directory is not private".to_string());
        }
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(dir)
            .map_err(|e| format!("Failed inspecting discovery dir: {e}"))?;
        if is_symlink_or_reparse(&meta) || !meta.file_type().is_dir() {
            return Err("Chrome Controller discovery path must be a real directory".to_string());
        }
        assert_owned_by_current_user(&meta, "Chrome Controller discovery directory")?;
    }
    Ok(())
}

fn discovery_path_in(dir: &Path, instance: &str) -> Result<PathBuf, String> {
    let clean = normalize_instance_name(instance)?;
    Ok(dir.join(format!("{clean}.json")))
}

/// Writes `info` atomically with `0600` permissions inside `dir` (defaults to `~/.chrome-controller`).
pub fn write_discovery_in(dir: &Path, instance: &str, info: DiscoveryInfo) -> Result<(), String> {
    let info = validate_discovery_info(info)?;
    let clean = normalize_instance_name(instance)?;
    ensure_private_dir(dir)?;
    let target = discovery_path_in(dir, &clean)?;

    let mut rand_hex = [0u8; 8];
    use getrandom::rand_core::TryRng;
    SysRng
        .try_fill_bytes(&mut rand_hex)
        .map_err(|e| format!("CSPRNG failure: {e}"))?;
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        clean,
        std::process::id(),
        crate::pqc::encode_hex(&rand_hex)
    );
    let tmp = dir.join(tmp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| format!("Failed creating temp discovery file: {e}"))?;

    let res = (|| -> Result<(), String> {
        let mut json = serde_json::to_vec_pretty(&info)
            .map_err(|e| format!("Failed encoding discovery JSON: {e}"))?;
        json.push(b'\n');
        file.write_all(&json)
            .map_err(|e| format!("Failed writing discovery file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("Failed syncing discovery file: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("Failed setting discovery file permissions: {e}"))?;
        }
        drop(file);
        fs::rename(&tmp, &target).map_err(|e| format!("Failed renaming discovery file: {e}"))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Writes discovery info into `~/.chrome-controller/<instance>.json`.
pub fn write_discovery(instance: &str, info: DiscoveryInfo) -> Result<(), String> {
    write_discovery_in(&default_discovery_dir(), instance, info)
}

fn open_private_discovery_file(file: &Path) -> Option<(fs::File, fs::Metadata)> {
    #[cfg(windows)]
    {
        let sym_meta = fs::symlink_metadata(file).ok()?;
        if is_symlink_or_reparse(&sym_meta) || !sym_meta.file_type().is_file() {
            return None;
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let opened = opts.open(file).ok()?;
    let meta = opened.metadata().ok()?;
    if is_symlink_or_reparse(&meta)
        || !meta.file_type().is_file()
        || meta.len() > MAX_DISCOVERY_BYTES as u64
    {
        return None;
    }
    assert_owned_by_current_user(&meta, "Chrome Controller discovery file").ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o077) != 0 {
            return None;
        }
    }
    Some((opened, meta))
}

/// Reads and validates `<dir>/<instance>.json`, returning `None` if absent, insecure, or malformed.
pub fn read_discovery_in(dir: &Path, instance: &str) -> Option<DiscoveryInfo> {
    assert_private_dir(dir).ok()?;
    let file = discovery_path_in(dir, instance).ok()?;
    let (opened, _) = open_private_discovery_file(&file)?;
    let mut buf = Vec::new();
    opened
        .take((MAX_DISCOVERY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_DISCOVERY_BYTES {
        return None;
    }
    let parsed: DiscoveryInfo = serde_json::from_slice(&buf).ok()?;
    validate_discovery_info(parsed).ok()
}

/// Reads and validates `~/.chrome-controller/<instance>.json`.
pub fn read_discovery(instance: &str) -> Option<DiscoveryInfo> {
    read_discovery_in(&default_discovery_dir(), instance)
}

/// Removes `<dir>/<instance>.json` if present, private, and optionally matching `expected`.
pub fn remove_discovery_in(dir: &Path, instance: &str, expected: Option<&DiscoveryInfo>) {
    let Ok(()) = assert_private_dir(dir) else {
        return;
    };
    let Ok(file) = discovery_path_in(dir, instance) else {
        return;
    };
    let Some((opened, opened_meta)) = open_private_discovery_file(&file) else {
        return;
    };
    let mut buf = Vec::new();
    if opened
        .take((MAX_DISCOVERY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() > MAX_DISCOVERY_BYTES
    {
        return;
    }
    let Ok(actual) = serde_json::from_slice::<DiscoveryInfo>(&buf).and_then(|v| {
        validate_discovery_info(v).map_err(|e| serde_json::Error::io(std::io::Error::other(e)))
    }) else {
        return;
    };
    if let Some(exp) = expected {
        if &actual != exp {
            return;
        }
    }
    let Ok(current_meta) = fs::symlink_metadata(&file) else {
        return;
    };
    if is_symlink_or_reparse(&current_meta) || !current_meta.file_type().is_file() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if current_meta.dev() != opened_meta.dev() || current_meta.ino() != opened_meta.ino() {
            return;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if current_meta.creation_time() != opened_meta.creation_time()
            || current_meta.last_write_time() != opened_meta.last_write_time()
            || current_meta.file_size() != opened_meta.file_size()
        {
            return;
        }
    }
    let _ = opened_meta;
    let _ = fs::remove_file(&file);
}

/// Removes `~/.chrome-controller/<instance>.json` if matching `expected`.
pub fn remove_discovery(instance: &str, expected: Option<&DiscoveryInfo>) {
    remove_discovery_in(&default_discovery_dir(), instance, expected);
}
