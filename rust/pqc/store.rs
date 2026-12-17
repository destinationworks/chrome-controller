//! Private PQC directory, key/manifest persistence, locking, and policy resolution.

use crate::error::{PqcError, PqcErrorCode};
use crate::paths::default_pqc_dir;
use crate::pqc::policy::{
    cnsa2_strict_floor, validate_ipc_policy_floor, IpcTransportPolicy, PersistedPolicyFloor,
    PolicyManifestBody, SignedPolicyManifest,
};
use crate::pqc::primitives::{
    encode_hex, parse_safe_u64, random_bytes, HybridSigningKeypair, HybridVerifyingKey,
    SlhDsaRootKeypair, SlhDsaRootVerifyingKey, AEAD_PROFILE_AES256_GCM, CRYPTO_SUITE_CNSA2,
    CURRENT_PROTOCOL_VERSION, HASH_PROFILE_SHA384, MAX_KEY_FILE_BYTES, MAX_POLICY_FILE_BYTES,
};
use crate::pqc::session::{PqcClientConfig, PqcServerConfig};
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and always returns the real UID of the process.
    unsafe { libc::getuid() }
}

pub fn assert_private_dir(dir: &Path) -> Result<(), PqcError> {
    let check_single = |target: &Path, label: &str| -> Result<(), PqcError> {
        let meta = fs::symlink_metadata(target).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Cannot inspect {label} {}: {e}", target.display()),
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("{label} must be a real directory: {}", target.display()),
            ));
        }
        #[cfg(unix)]
        {
            if meta.uid() != current_uid() {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("{label} is not owned by current user: {}", target.display()),
                ));
            }
            if (meta.mode() & 0o077) != 0 {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("{label} has insecure permissions: {}", target.display()),
                ));
            }
        }
        Ok(())
    };
    check_single(dir, "PQC directory")?;
    if let Some(parent) = dir.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some(".chrome-controller") {
            check_single(parent, "Chrome Controller base directory")?;
        }
    }
    Ok(())
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), PqcError> {
    if let Some(parent) = dir.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some(".chrome-controller") {
            let mut pb = fs::DirBuilder::new();
            pb.recursive(true);
            #[cfg(unix)]
            pb.mode(0o700);
            pb.create(parent).map_err(|e| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Failed to create base directory {}: {e}", parent.display()),
                )
            })?;
        }
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Failed to create PQC directory {}: {e}", dir.display()),
        )
    })?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Failed to chmod PQC directory {}: {e}", dir.display()),
        )
    })?;
    assert_private_dir(dir)
}

/// Reads a bounded regular file after rejecting symlinks, wrong ownership, and loose permissions.
pub fn read_bounded_private_file(
    file_path: &Path,
    max_bytes: usize,
    require_private_mode: bool,
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    let meta = fs::symlink_metadata(file_path).map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Cannot inspect file {}: {e}", file_path.display()),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!(
                "Refusing symlink or non-regular file at {}",
                file_path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        if meta.uid() != current_uid() {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("File {} is not owned by current user", file_path.display()),
            ));
        }
        if require_private_mode && (meta.mode() & 0o077) != 0 {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("File {} has insecure permissions", file_path.display()),
            ));
        }
    }
    let _ = require_private_mode;
    if meta.len() > max_bytes as u64 {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!(
                "File {} exceeds {max_bytes} byte limit",
                file_path.display()
            ),
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let file = opts.open(file_path).map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Cannot open file {}: {e}", file_path.display()),
        )
    })?;
    let fmeta = file.metadata().map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Failed post-open stat for {}: {e}", file_path.display()),
        )
    })?;
    if !fmeta.is_file() || fmeta.len() > max_bytes as u64 {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("File {} failed post-open bounds check", file_path.display()),
        ));
    }
    #[cfg(unix)]
    if fmeta.uid() != current_uid() {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("File {} ownership changed during open", file_path.display()),
        ));
    }

    let mut buf = Zeroizing::new(Vec::with_capacity((fmeta.len() as usize).min(max_bytes)));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Failed reading {}: {e}", file_path.display()),
            )
        })?;
    if buf.len() > max_bytes {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!(
                "File {} exceeds {max_bytes} byte limit",
                file_path.display()
            ),
        ));
    }
    Ok(buf)
}

/// Atomically writes sensitive file contents with `0600` mode, refusing existing symlinks.
pub fn write_private_file_atomic(file_path: &Path, data: &[u8]) -> Result<(), PqcError> {
    match fs::symlink_metadata(file_path) {
        Ok(existing) => {
            if existing.file_type().is_symlink() {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Refusing to overwrite symlink at {}", file_path.display()),
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Cannot inspect target {}: {err}", file_path.display()),
            ));
        }
    }

    let parent = match file_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    ensure_private_dir(parent)?;
    let base = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pqc");
    let suffix = random_bytes::<8>()?;
    let tmp_path = parent.join(format!(
        ".{base}.tmp.{}.{}",
        std::process::id(),
        encode_hex(&*suffix)
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    let write_res: Result<(), PqcError> = (|| {
        let mut file = opts.open(&tmp_path).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Failed creating temp file {}: {e}", tmp_path.display()),
            )
        })?;
        file.write_all(data).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Failed writing temp file {}: {e}", tmp_path.display()),
            )
        })?;
        file.sync_all().map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Failed syncing temp file {}: {e}", tmp_path.display()),
            )
        })?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Failed setting 0600 on {}: {e}", tmp_path.display()),
                )
            })?;
        drop(file);
        fs::rename(&tmp_path, file_path).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!(
                    "Failed renaming {} -> {}: {e}",
                    tmp_path.display(),
                    file_path.display()
                ),
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

pub fn init_or_load_hybrid_signing_key_file(
    file_path: &Path,
) -> Result<HybridSigningKeypair, PqcError> {
    match fs::symlink_metadata(file_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!(
                        "Refusing symlinked or non-regular key file {}",
                        file_path.display()
                    ),
                ));
            }
            let raw = read_bounded_private_file(file_path, MAX_KEY_FILE_BYTES, true)?;
            let text = std::str::from_utf8(&raw).map_err(|_| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Key file {} is not valid UTF-8", file_path.display()),
                )
            })?;
            let parsed: Value = serde_json::from_str(text).map_err(|e| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Failed parsing key file {}: {e}", file_path.display()),
                )
            })?;
            HybridSigningKeypair::from_seed_value(&parsed)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let kp = HybridSigningKeypair::generate()?;
            let encoded = Zeroizing::new(
                serde_json::to_vec(&kp.export_seed_bundle())
                    .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?,
            );
            write_private_file_atomic(file_path, &encoded)?;
            Ok(kp)
        }
        Err(err) => Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("Failed reading key file {}: {err}", file_path.display()),
        )),
    }
}

pub(crate) fn parse_persisted_floor_if_exists(
    file_path: &Path,
) -> Result<Option<PersistedPolicyFloor>, PqcError> {
    match fs::symlink_metadata(file_path) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Cannot inspect policy floor {}: {err}", file_path.display()),
            ));
        }
    }
    let raw = read_bounded_private_file(file_path, MAX_POLICY_FILE_BYTES, true)?;
    let parsed: Value = serde_json::from_slice(&raw).map_err(|e| {
        PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!(
                "Corrupt persisted policy floor {}: {e}",
                file_path.display()
            ),
        )
    })?;
    PersistedPolicyFloor::from_value(&parsed).map(Some)
}

pub(crate) fn ratchet_persisted_floor(
    file_path: &Path,
    candidate: &PersistedPolicyFloor,
) -> Result<(), PqcError> {
    let lock_path = companion_lock_path(file_path, "floor");
    let _lock = acquire_private_lock(&lock_path, Duration::from_secs(10))?;
    if let Some(prev) = parse_persisted_floor_if_exists(file_path)? {
        validate_ipc_policy_floor(prev.ipc_policy, candidate.ipc_policy)?;
        if candidate.min_policy_seq <= prev.min_policy_seq
            && candidate.min_protocol_version <= prev.min_protocol_version
            && candidate.ipc_policy.rank() <= prev.ipc_policy.rank()
        {
            return Ok(());
        }
        let merged = PersistedPolicyFloor {
            min_protocol_version: prev
                .min_protocol_version
                .max(candidate.min_protocol_version),
            min_policy_seq: prev.min_policy_seq.max(candidate.min_policy_seq),
            ipc_policy: if candidate.ipc_policy.rank() >= prev.ipc_policy.rank() {
                candidate.ipc_policy
            } else {
                prev.ipc_policy
            },
        };
        let mut buf = serde_json::to_vec_pretty(&merged)
            .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
        buf.push(b'\n');
        return write_private_file_atomic(file_path, &buf);
    }
    let mut buf = serde_json::to_vec_pretty(candidate)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
    buf.push(b'\n');
    write_private_file_atomic(file_path, &buf)
}

#[derive(Debug, Clone)]
pub struct ProvisionedPqcStore {
    pub pqc_dir: PathBuf,
    pub root_vk: SlhDsaRootVerifyingKey,
    pub server_auth_vk: HybridVerifyingKey,
    pub client_auth_vk: HybridVerifyingKey,
    pub manifest: SignedPolicyManifest,
    pub created: bool,
}

struct LockFileGuard {
    path: PathBuf,
}

impl Drop for LockFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn companion_lock_path(target: &Path, kind: &str) -> PathBuf {
    let fname = target.file_name().and_then(|s| s.to_str()).unwrap_or("pqc");
    target.with_file_name(format!(".{fname}.{kind}.lock"))
}

fn try_reap_stale_lock(lock_path: &Path) {
    let Ok(meta) = fs::symlink_metadata(lock_path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let mut is_stale = false;
    if let Ok(raw) = fs::read_to_string(lock_path) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if pid > 0 && !crate::watchdog::process_alive(pid) {
                is_stale = true;
            }
        }
    }
    if !is_stale {
        if let Ok(modified) = meta.modified() {
            if SystemTime::now()
                .duration_since(modified)
                .is_ok_and(|age| age > Duration::from_secs(30))
            {
                is_stale = true;
            }
        }
    }
    if is_stale {
        let _ = fs::remove_file(lock_path);
    }
}

fn acquire_private_lock(lock_path: &Path, timeout: Duration) -> Result<LockFileGuard, PqcError> {
    if let Some(parent) = lock_path.parent() {
        ensure_private_dir(parent)?;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(lock_path) {
            Ok(mut file) => {
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.sync_all();
                return Ok(LockFileGuard {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                try_reap_stale_lock(lock_path);
                if Instant::now() >= deadline {
                    return Err(PqcError::new(
                        PqcErrorCode::PolicyViolation,
                        format!("Timed out waiting for PQC lock at {}", lock_path.display()),
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!("Failed locking PQC state at {}: {err}", lock_path.display()),
                ));
            }
        }
    }
}

/// Provisions a complete `0700`/`0600` CNSA 2.0 PQC key and signed manifest store in `pqc_dir`
/// if it does not yet exist; never overwrites an existing store.
pub fn ensure_provisioned_pqc_store(
    pqc_dir: Option<&Path>,
) -> Result<ProvisionedPqcStore, PqcError> {
    let dir = match pqc_dir {
        Some(p) => p.to_path_buf(),
        None => default_pqc_dir(),
    };
    let root_key_path = dir.join("root-key.json");
    let root_vk_path = dir.join("root-vk.hex");
    let server_key_path = dir.join("server-auth-key.json");
    let server_vk_path = dir.join("server-auth-vk.json");
    let manifest_path = dir.join("policy-manifest.json");
    let client_key_path = dir.join("client-auth-key.json");
    let floor_path = dir.join("policy-floor.json");

    ensure_private_dir(&dir)?;
    let _lock_guard = acquire_private_lock(&dir.join(".provision.lock"), Duration::from_secs(15))?;

    let existing_flags = [
        manifest_path.exists(),
        root_vk_path.exists(),
        server_key_path.exists(),
        client_key_path.exists(),
        root_key_path.exists(),
    ];
    if existing_flags.iter().any(|&b| b) {
        if !manifest_path.exists()
            || !root_vk_path.exists()
            || !server_key_path.exists()
            || !client_key_path.exists()
        {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!(
                    "Incomplete or corrupted PQC store at {}; refusing to overwrite existing artifacts",
                    dir.display()
                ),
            ));
        }
        assert_private_dir(&dir)?;
        let root_vk_raw = read_bounded_private_file(&root_vk_path, MAX_KEY_FILE_BYTES, false)?;
        let root_vk_hex = std::str::from_utf8(&root_vk_raw).map_err(|_| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                "root-vk.hex is not valid UTF-8",
            )
        })?;
        let root_vk = SlhDsaRootVerifyingKey::from_hex(root_vk_hex)?;
        let server_kp = init_or_load_hybrid_signing_key_file(&server_key_path)?;
        let client_kp = init_or_load_hybrid_signing_key_file(&client_key_path)?;
        let manifest_raw = read_bounded_private_file(&manifest_path, MAX_POLICY_FILE_BYTES, true)?;
        let manifest_val: Value = serde_json::from_slice(&manifest_raw).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Failed parsing manifest {}: {e}", manifest_path.display()),
            )
        })?;
        let manifest = SignedPolicyManifest::from_value(&manifest_val)?;
        manifest.verify(&cnsa2_strict_floor(1), &root_vk, 1)?;
        return Ok(ProvisionedPqcStore {
            pqc_dir: dir,
            root_vk,
            server_auth_vk: server_kp.verifying_key(),
            client_auth_vk: client_kp.verifying_key(),
            manifest,
            created: false,
        });
    }

    let root_kp = SlhDsaRootKeypair::generate()?;
    let server_kp = HybridSigningKeypair::generate()?;
    let client_kp = HybridSigningKeypair::generate()?;

    let root_vk = root_kp.verifying_key();
    let server_auth_vk = server_kp.verifying_key();
    let client_auth_vk = client_kp.verifying_key();
    let floor = cnsa2_strict_floor(1);
    let issued_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 1,
            issued_at_ms,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor,
            operational_signer: server_auth_vk.clone(),
            slh_dsa_root: root_vk.clone(),
            pinned_peer_auth_pk: Some(server_auth_vk.clone()),
        },
        &server_kp,
        &root_kp,
    )?;

    let mut root_seed_json = Zeroizing::new(
        serde_json::to_vec(&root_kp.export_seed_bundle())
            .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?,
    );
    root_seed_json.push(b'\n');
    write_private_file_atomic(&root_key_path, &root_seed_json)?;

    let root_vk_hex = format!("{}\n", root_vk.to_hex());
    write_private_file_atomic(&root_vk_path, root_vk_hex.as_bytes())?;

    let mut server_seed_json = Zeroizing::new(
        serde_json::to_vec(&server_kp.export_seed_bundle())
            .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?,
    );
    server_seed_json.push(b'\n');
    write_private_file_atomic(&server_key_path, &server_seed_json)?;

    let mut server_vk_json = serde_json::to_vec_pretty(&server_auth_vk)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
    server_vk_json.push(b'\n');
    write_private_file_atomic(&server_vk_path, &server_vk_json)?;

    let mut manifest_json = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
    manifest_json.push(b'\n');
    write_private_file_atomic(&manifest_path, &manifest_json)?;

    let mut client_seed_json = Zeroizing::new(
        serde_json::to_vec(&client_kp.export_seed_bundle())
            .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?,
    );
    client_seed_json.push(b'\n');
    write_private_file_atomic(&client_key_path, &client_seed_json)?;

    ratchet_persisted_floor(
        &floor_path,
        &PersistedPolicyFloor {
            min_protocol_version: CURRENT_PROTOCOL_VERSION,
            min_policy_seq: 1,
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
        },
    )?;

    Ok(ProvisionedPqcStore {
        pqc_dir: dir,
        root_vk,
        server_auth_vk,
        client_auth_vk,
        manifest,
        created: true,
    })
}

/// Adds a client `HybridVerifyingKey` to `pqc_dir/authorized-clients.json` (`0600`) so the
/// native host enforces client-identity pinning in `Cnsa2Strict` mode.
pub fn authorize_client_verifying_key(
    pqc_dir: &Path,
    client_vk: &HybridVerifyingKey,
) -> Result<(), PqcError> {
    let parsed_val = serde_json::to_value(client_vk)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
    let parsed_vk = HybridVerifyingKey::from_value(&parsed_val)?;
    ensure_private_dir(pqc_dir)?;
    let auth_file = pqc_dir.join("authorized-clients.json");
    let _auth_lock =
        acquire_private_lock(&pqc_dir.join(".auth-clients.lock"), Duration::from_secs(10))?;
    let mut existing: Vec<HybridVerifyingKey> = Vec::new();
    if auth_file.exists() {
        let raw = read_bounded_private_file(&auth_file, MAX_POLICY_FILE_BYTES, true)?;
        let decoded: Value = serde_json::from_slice(&raw).map_err(|_| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Invalid authorized-clients.json at {}", auth_file.display()),
            )
        })?;
        let Some(items) = decoded.as_array() else {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Invalid authorized-clients.json at {}", auth_file.display()),
            ));
        };
        for item in items {
            existing.push(HybridVerifyingKey::from_value(item)?);
        }
    }
    if !existing.iter().any(|vk| vk.constant_time_eq(&parsed_vk)) {
        existing.push(parsed_vk);
    }
    let mut encoded = serde_json::to_vec_pretty(&existing)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;
    encoded.push(b'\n');
    write_private_file_atomic(&auth_file, &encoded)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn load_pinned_client_vks(
    pqc_dir: Option<&Path>,
) -> Result<Option<Vec<HybridVerifyingKey>>, PqcError> {
    if let Some(env_raw) = non_empty_env("CHROME_CONTROLLER_PINNED_CLIENT_VKS") {
        let parsed: Value = serde_json::from_str(&env_raw).map_err(|_| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Invalid CHROME_CONTROLLER_PINNED_CLIENT_VKS JSON",
            )
        })?;
        let list: Vec<&Value> = match parsed.as_array() {
            Some(arr) => arr.iter().collect(),
            None => vec![&parsed],
        };
        if list.is_empty() {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "CHROME_CONTROLLER_PINNED_CLIENT_VKS cannot be empty",
            ));
        }
        return list
            .into_iter()
            .map(HybridVerifyingKey::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Some);
    }

    if let Some(dir) = pqc_dir {
        let auth_file = dir.join("authorized-clients.json");
        if auth_file.exists() {
            let raw = read_bounded_private_file(&auth_file, MAX_POLICY_FILE_BYTES, true)?;
            let decoded: Value = serde_json::from_slice(&raw).map_err(|_| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!(
                        "Invalid or empty authorized-clients.json at {}",
                        auth_file.display()
                    ),
                )
            })?;
            let Some(arr) = decoded.as_array() else {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!(
                        "Invalid or empty authorized-clients.json at {}",
                        auth_file.display()
                    ),
                ));
            };
            if arr.is_empty() {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    format!(
                        "Invalid or empty authorized-clients.json at {}",
                        auth_file.display()
                    ),
                ));
            }
            return arr
                .iter()
                .map(HybridVerifyingKey::from_value)
                .collect::<Result<Vec<_>, _>>()
                .map(Some);
        }
    }
    Ok(None)
}

/// Resolves effective client PQC IPC configuration from environment and optional local PQC store.
pub fn load_pqc_client_config(
    pqc_dir_override: Option<&Path>,
) -> Result<PqcClientConfig, PqcError> {
    let mut policy = IpcTransportPolicy::Cnsa2Strict;
    let mut explicit_policy: Option<IpcTransportPolicy> = None;
    if let Some(raw_policy) = non_empty_env("CHROME_CONTROLLER_IPC_POLICY") {
        let parsed = IpcTransportPolicy::parse_flag(&raw_policy)?;
        policy = parsed;
        explicit_policy = Some(parsed);
    }

    let mut pinned_root_vk: Option<SlhDsaRootVerifyingKey> =
        if let Some(hex) = non_empty_env("CHROME_CONTROLLER_ROOT_VK") {
            Some(SlhDsaRootVerifyingKey::from_hex(&hex)?)
        } else {
            None
        };

    let mut pinned_peer_auth_vk: Option<HybridVerifyingKey> =
        if let Some(raw_peer) = non_empty_env("CHROME_CONTROLLER_PEER_AUTH_VK") {
            let val: Value = serde_json::from_str(&raw_peer).map_err(|_| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Invalid CHROME_CONTROLLER_PEER_AUTH_VK JSON",
                )
            })?;
            Some(HybridVerifyingKey::from_value(&val)?)
        } else {
            None
        };

    let explicit_min_seq: Option<u64> =
        if let Some(raw_min) = non_empty_env("CHROME_CONTROLLER_MIN_POLICY_SEQ") {
            let parsed = raw_min.parse::<u64>().ok().filter(|&n| n >= 1);
            let Some(seq) = parsed else {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "CHROME_CONTROLLER_MIN_POLICY_SEQ must be an integer >= 1",
                ));
            };
            Some(seq)
        } else {
            None
        };

    let env_floor_path = non_empty_env("CHROME_CONTROLLER_POLICY_FLOOR_FILE").map(PathBuf::from);
    let env_manifest_path = non_empty_env("CHROME_CONTROLLER_POLICY_MANIFEST").map(PathBuf::from);
    let env_client_key_file = non_empty_env("CHROME_CONTROLLER_CLIENT_KEY_FILE").map(PathBuf::from);

    let pqc_dir = match pqc_dir_override {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => default_pqc_dir(),
    };
    let pqc_dir_exists = fs::symlink_metadata(&pqc_dir).is_ok();
    if pqc_dir_exists {
        assert_private_dir(&pqc_dir)?;
        if pinned_root_vk.is_none() {
            let store_root_vk = pqc_dir.join("root-vk.hex");
            if store_root_vk.exists() {
                let raw = read_bounded_private_file(&store_root_vk, MAX_KEY_FILE_BYTES, false)?;
                let text = std::str::from_utf8(&raw).map_err(|_| {
                    PqcError::new(
                        PqcErrorCode::PolicyViolation,
                        "root-vk.hex is not valid UTF-8",
                    )
                })?;
                pinned_root_vk = Some(SlhDsaRootVerifyingKey::from_hex(text)?);
            }
        }
        if pinned_peer_auth_vk.is_none() {
            let store_peer_vk = pqc_dir.join("server-auth-vk.json");
            if store_peer_vk.exists() {
                let raw = read_bounded_private_file(&store_peer_vk, MAX_KEY_FILE_BYTES, false)?;
                let val: Value = serde_json::from_slice(&raw).map_err(|e| {
                    PqcError::new(
                        PqcErrorCode::PolicyViolation,
                        format!("Invalid server-auth-vk.json: {e}"),
                    )
                })?;
                pinned_peer_auth_vk = Some(HybridVerifyingKey::from_value(&val)?);
            }
        }
    }

    let floor_file_path = env_floor_path
        .clone()
        .or_else(|| pqc_dir_exists.then(|| pqc_dir.join("policy-floor.json")));
    let persisted_floor = if let Some(fp) = floor_file_path.as_ref() {
        parse_persisted_floor_if_exists(fp)?
    } else {
        None
    };

    let pqc_controls_configured = pinned_root_vk.is_some()
        || pinned_peer_auth_vk.is_some()
        || explicit_min_seq.is_some()
        || env_manifest_path.is_some()
        || env_floor_path.is_some()
        || env_client_key_file.is_some()
        || persisted_floor
            .as_ref()
            .is_some_and(|pf| pf.ipc_policy == IpcTransportPolicy::Cnsa2Strict);

    if pqc_controls_configured {
        if explicit_policy == Some(IpcTransportPolicy::CompatibilityLocalUnix) {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Cannot select compatibility-local-unix while PQC keys, pins, policy manifest, or strict floor are active",
            ));
        }
        policy = IpcTransportPolicy::Cnsa2Strict;
    }

    let mut min_policy_seq = explicit_min_seq.unwrap_or(1);
    let mut floor = cnsa2_strict_floor(min_policy_seq);
    if let Some(pf) = persisted_floor.as_ref() {
        validate_ipc_policy_floor(pf.ipc_policy, policy)?;
        if pf.ipc_policy == IpcTransportPolicy::Cnsa2Strict {
            policy = IpcTransportPolicy::Cnsa2Strict;
        }
        min_policy_seq = min_policy_seq.max(pf.min_policy_seq);
        floor.min_policy_seq = min_policy_seq;
        floor.min_protocol_version = floor.min_protocol_version.max(pf.min_protocol_version);
    }

    let mut effective_floor = floor.clone();
    if let Some(manifest_path) = env_manifest_path.as_ref() {
        let Some(root_vk) = pinned_root_vk.as_ref() else {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "CHROME_CONTROLLER_POLICY_MANIFEST requires pinned CHROME_CONTROLLER_ROOT_VK",
            ));
        };
        let Some(req_min_seq) = explicit_min_seq else {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "CHROME_CONTROLLER_POLICY_MANIFEST requires explicit CHROME_CONTROLLER_MIN_POLICY_SEQ",
            ));
        };
        let raw = read_bounded_private_file(manifest_path, MAX_POLICY_FILE_BYTES, true)?;
        let val: Value = serde_json::from_slice(&raw).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Invalid policy manifest JSON: {e}"),
            )
        })?;
        let manifest = SignedPolicyManifest::from_value(&val)?;
        manifest.verify(&floor, root_vk, req_min_seq)?;
        if (policy == IpcTransportPolicy::Cnsa2Strict || pqc_controls_configured)
            && manifest.body.ipc_policy != IpcTransportPolicy::Cnsa2Strict
        {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Manifest attempted to downgrade IPC policy from cnsa2-strict",
            ));
        }
        if let Some(pf) = persisted_floor.as_ref() {
            validate_ipc_policy_floor(pf.ipc_policy, manifest.body.ipc_policy)?;
        }
        if let (Some(pinned_peer), Some(manifest_peer)) = (
            pinned_peer_auth_vk.as_ref(),
            manifest.body.pinned_peer_auth_pk.as_ref(),
        ) {
            if !manifest_peer.constant_time_eq(pinned_peer) {
                return Err(PqcError::new(
                    PqcErrorCode::SignatureInvalid,
                    "Manifest pinned_peer_auth_pk mismatches CHROME_CONTROLLER_PEER_AUTH_VK",
                ));
            }
        } else if pinned_peer_auth_vk.is_none() {
            if let Some(manifest_peer) = manifest.body.pinned_peer_auth_pk.clone() {
                pinned_peer_auth_vk = Some(manifest_peer);
            }
        }
        policy = manifest.body.ipc_policy;
        effective_floor = manifest.body.floor;
        min_policy_seq = manifest.body.policy_seq;
    }

    if let Some(fp) = floor_file_path.as_ref() {
        if policy == IpcTransportPolicy::Cnsa2Strict || env_floor_path.is_some() {
            ratchet_persisted_floor(
                fp,
                &PersistedPolicyFloor {
                    min_protocol_version: effective_floor.min_protocol_version,
                    min_policy_seq,
                    ipc_policy: policy,
                },
            )?;
        }
    }

    let client_auth_kp = if policy == IpcTransportPolicy::Cnsa2Strict {
        if let Some(key_file) = env_client_key_file.as_ref() {
            Some(init_or_load_hybrid_signing_key_file(key_file)?)
        } else if pqc_dir_exists && pqc_dir.join("client-auth-key.json").exists() {
            Some(init_or_load_hybrid_signing_key_file(
                &pqc_dir.join("client-auth-key.json"),
            )?)
        } else {
            Some(HybridSigningKeypair::generate()?)
        }
    } else {
        None
    };

    Ok(PqcClientConfig {
        policy,
        floor: effective_floor,
        min_policy_seq,
        pinned_peer_auth_vk,
        pinned_root_vk,
        client_auth_kp,
        floor_file_path,
    })
}

/// Resolves effective server PQC IPC configuration for the Native Messaging host.
pub fn load_pqc_server_config(
    pqc_dir_override: Option<&Path>,
    auto_provision: bool,
) -> Result<PqcServerConfig, PqcError> {
    let mut policy = IpcTransportPolicy::Cnsa2Strict;
    let mut explicit_policy: Option<IpcTransportPolicy> = None;
    if let Some(raw_policy) = non_empty_env("CHROME_CONTROLLER_IPC_POLICY") {
        let parsed = IpcTransportPolicy::parse_flag(&raw_policy)?;
        policy = parsed;
        explicit_policy = Some(parsed);
    }

    let env_root_vk_hex = non_empty_env("CHROME_CONTROLLER_ROOT_VK");
    let env_server_key_file = non_empty_env("CHROME_CONTROLLER_SERVER_KEY_FILE").map(PathBuf::from);
    let env_manifest_path = non_empty_env("CHROME_CONTROLLER_POLICY_MANIFEST").map(PathBuf::from);
    let env_floor_path = non_empty_env("CHROME_CONTROLLER_POLICY_FLOOR_FILE").map(PathBuf::from);
    let env_min_seq_raw = non_empty_env("CHROME_CONTROLLER_MIN_POLICY_SEQ");

    let mut root_vk: Option<SlhDsaRootVerifyingKey> = env_root_vk_hex
        .as_deref()
        .map(SlhDsaRootVerifyingKey::from_hex)
        .transpose()?;

    let pqc_dir = match pqc_dir_override {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => default_pqc_dir(),
    };
    let has_explicit_server_files = env_server_key_file.is_some() || env_manifest_path.is_some();

    if explicit_policy == Some(IpcTransportPolicy::CompatibilityLocalUnix) {
        let dir_exists = fs::symlink_metadata(&pqc_dir).is_ok();
        let mut server_floor = None;
        if dir_exists {
            assert_private_dir(&pqc_dir)?;
            server_floor = parse_persisted_floor_if_exists(&pqc_dir.join("policy-floor.json"))?;
        }
        let pqc_dir_has_state = dir_exists
            && (server_floor
                .as_ref()
                .is_some_and(|f| f.ipc_policy == IpcTransportPolicy::Cnsa2Strict)
                || pqc_dir.join("root-vk.hex").exists()
                || pqc_dir.join("policy-manifest.json").exists()
                || pqc_dir.join("server-auth-key.json").exists()
                || pqc_dir.join("client-auth-key.json").exists()
                || pqc_dir.join("authorized-clients.json").exists());
        let env_pinned_clients = non_empty_env("CHROME_CONTROLLER_PINNED_CLIENT_VKS").is_some();
        if has_explicit_server_files
            || root_vk.is_some()
            || env_floor_path.is_some()
            || env_min_seq_raw.is_some()
            || env_pinned_clients
            || pqc_dir_has_state
        {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Cannot select compatibility-local-unix while PQC keys, pins, manifests, or floor are configured",
            ));
        }
        return Ok(PqcServerConfig {
            policy: IpcTransportPolicy::CompatibilityLocalUnix,
            floor: cnsa2_strict_floor(1),
            server_auth_kp: None,
            policy_manifest: None,
            pinned_client_vks: None,
            root_vk: None,
        });
    }

    if auto_provision
        && !has_explicit_server_files
        && !pqc_dir.join("server-auth-key.json").exists()
    {
        ensure_provisioned_pqc_store(Some(&pqc_dir))?;
    }

    let pqc_dir_exists = fs::symlink_metadata(&pqc_dir).is_ok();
    if pqc_dir_exists {
        assert_private_dir(&pqc_dir)?;
    }

    if root_vk.is_none() && pqc_dir_exists && pqc_dir.join("root-vk.hex").exists() {
        let raw =
            read_bounded_private_file(&pqc_dir.join("root-vk.hex"), MAX_KEY_FILE_BYTES, false)?;
        let text = std::str::from_utf8(&raw).map_err(|_| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                "root-vk.hex is not valid UTF-8",
            )
        })?;
        root_vk = Some(SlhDsaRootVerifyingKey::from_hex(text)?);
    }

    let server_auth_kp = if let Some(key_file) = env_server_key_file.as_ref() {
        init_or_load_hybrid_signing_key_file(key_file)?
    } else if pqc_dir_exists && pqc_dir.join("server-auth-key.json").exists() {
        init_or_load_hybrid_signing_key_file(&pqc_dir.join("server-auth-key.json"))?
    } else {
        HybridSigningKeypair::generate()?
    };

    let init_seq = match env_min_seq_raw.as_deref() {
        Some(raw) => {
            let v: Value = Value::Number(
                raw.parse::<u64>()
                    .map_err(|_| {
                        PqcError::new(
                            PqcErrorCode::Serialization,
                            "Invalid min_policy_seq: expected safe integer",
                        )
                    })?
                    .into(),
            );
            parse_safe_u64(Some(&v), "min_policy_seq", 1, u64::MAX / 2)?
        }
        None => 1,
    };
    let mut floor = cnsa2_strict_floor(init_seq);
    let floor_path = env_floor_path
        .clone()
        .or_else(|| pqc_dir_exists.then(|| pqc_dir.join("policy-floor.json")));
    if let Some(fp) = floor_path.as_ref() {
        if let Some(pf) = parse_persisted_floor_if_exists(fp)? {
            validate_ipc_policy_floor(pf.ipc_policy, policy)?;
            floor.min_policy_seq = floor.min_policy_seq.max(pf.min_policy_seq);
            floor.min_protocol_version = floor.min_protocol_version.max(pf.min_protocol_version);
        }
    }

    let manifest_path = env_manifest_path.clone().or_else(|| {
        let candidate = pqc_dir.join("policy-manifest.json");
        (pqc_dir_exists && candidate.exists()).then_some(candidate)
    });

    let mut policy_manifest: Option<SignedPolicyManifest> = None;
    if let Some(mpath) = manifest_path.as_ref() {
        let Some(rvk) = root_vk.as_ref() else {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Policy manifest requires pinned root verifying key",
            ));
        };
        let raw = read_bounded_private_file(mpath, MAX_POLICY_FILE_BYTES, true)?;
        let val: Value = serde_json::from_slice(&raw).map_err(|e| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Invalid server policy manifest JSON: {e}"),
            )
        })?;
        let manifest = SignedPolicyManifest::from_value(&val)?;
        manifest.verify(&floor, rvk, floor.min_policy_seq)?;
        if manifest.body.ipc_policy != IpcTransportPolicy::Cnsa2Strict {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Server policy manifest must enforce cnsa2-strict",
            ));
        }
        if let Some(pinned_pk) = manifest.body.pinned_peer_auth_pk.as_ref() {
            if !pinned_pk.constant_time_eq(&server_auth_kp.verifying_key()) {
                return Err(PqcError::new(
                    PqcErrorCode::SignatureInvalid,
                    "Server keypair does not match policy manifest pinned_peer_auth_pk",
                ));
            }
        }
        policy_manifest = Some(manifest);
    }

    if let Some(fp) = floor_path.as_ref() {
        let seq = policy_manifest.as_ref().map_or(floor.min_policy_seq, |m| {
            floor.min_policy_seq.max(m.body.policy_seq)
        });
        ratchet_persisted_floor(
            fp,
            &PersistedPolicyFloor {
                min_protocol_version: floor.min_protocol_version,
                min_policy_seq: seq,
                ipc_policy: policy,
            },
        )?;
    }

    let pinned_client_vks = load_pinned_client_vks(pqc_dir_exists.then_some(pqc_dir.as_path()))?;

    Ok(PqcServerConfig {
        policy,
        floor,
        server_auth_kp: Some(server_auth_kp),
        policy_manifest,
        pinned_client_vks,
        root_vk,
    })
}
