//! CNSA 2.0 authenticated IPC session state machines (server and client).

use crate::error::{PqcError, PqcErrorCode};
use crate::pqc::policy::{
    AntiDowngradeFloor, IpcTransportPolicy, PersistedPolicyFloor, SignedPolicyManifest,
};
use crate::pqc::primitives::{
    aead_id_byte, aes256_gcm_open_raw_blob, aes256_gcm_open_value, aes256_gcm_seal,
    constant_time_equal, encode_encrypted_frame_line, hash_id_byte, hkdf_sha384, hmac_sha384,
    hmac_sha384_verify, hybrid_kem_encapsulate, map_serde_json_pqc_error, parse_byte_array,
    parse_safe_u64, random_bytes, suite_id_byte, CanonicalSha384Hasher, HybridKemCiphertext,
    HybridKemKeypair, HybridKemPublicKey, HybridSignature, HybridSigningKeypair,
    HybridVerifyingKey, RawSealedBlob, SafeJsonU64, SealedBlob, SlhDsaRootVerifyingKey,
    AEAD_PROFILE_AES256_GCM, AES256_KEY_LEN, CRYPTO_SUITE_CNSA2, CURRENT_PROTOCOL_VERSION,
    HASH_PROFILE_SHA384, MAX_JS_SAFE_INT, SHA384_DIGEST_LEN,
};
use crate::pqc::store::ratchet_persisted_floor;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use zeroize::{Zeroize, Zeroizing};

const IPC_HANDSHAKE_DOMAIN: &[u8] = b"secure-clipboard-mcp/ipc-pqc-handshake/v1";
const IPC_KEM_CTX_DOMAIN: &[u8] = b"secure-clipboard-mcp/ipc-pqc-kem-ctx/v1";
const IPC_FINISH_DOMAIN: &[u8] = b"secure-clipboard-mcp/ipc-pqc-finish/v1";
const IPC_FRAME_AAD_DOMAIN: &[u8] = b"secure-clipboard-mcp/ipc-pqc-frame/v1";
const IPC_KDF_C2S_INFO: &[u8] = b"secure-clipboard-mcp/ipc-c2s-aes256gcm/v1";
const IPC_KDF_S2C_INFO: &[u8] = b"secure-clipboard-mcp/ipc-s2c-aes256gcm/v1";
const IPC_KDF_FINISH_INFO: &[u8] = b"secure-clipboard-mcp/ipc-finish-mac/v1";

/// Maximum AES-GCM frame sequence number per session key (NIST SP 800-38D §8.3: `< 2^32`).
pub(crate) const MAX_AEAD_FRAME_SEQ: u64 = u32::MAX as u64;

static ACCEPTED_MANIFEST_SEQ: OnceLock<Mutex<HashMap<[u8; SHA384_DIGEST_LEN], u64>>> =
    OnceLock::new();

fn accepted_manifest_seq_map() -> &'static Mutex<HashMap<[u8; SHA384_DIGEST_LEN], u64>> {
    ACCEPTED_MANIFEST_SEQ.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clears the process-wide high-water policy sequence cache (test isolation helper).
pub fn reset_accepted_manifest_seq_cache_for_tests() {
    let mut guard = accepted_manifest_seq_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.clear();
}

fn check_manifest_seq_not_rolled_back(
    root_vk: &SlhDsaRootVerifyingKey,
    policy_seq: u64,
) -> Result<(), PqcError> {
    let fp = root_vk.fingerprint();
    let guard = accepted_manifest_seq_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(&prev) = guard.get(&fp) {
        if policy_seq < prev {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Policy manifest seq {policy_seq} rolled back below session high-water {prev}"
                ),
            ));
        }
    }
    Ok(())
}

fn check_and_record_manifest_seq(
    root_vk: &SlhDsaRootVerifyingKey,
    policy_seq: u64,
) -> Result<(), PqcError> {
    let fp = root_vk.fingerprint();
    let mut guard = accepted_manifest_seq_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(&prev) = guard.get(&fp) {
        if policy_seq < prev {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Policy manifest seq {policy_seq} rolled back below session high-water {prev}"
                ),
            ));
        }
    }
    guard.insert(fp, policy_seq);
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcClientHello {
    pub protocol_version: u32,
    pub min_protocol_version: u32,
    pub required_suite: String,
    pub aead: String,
    pub hash: String,
    pub client_nonce: Vec<u8>,
    pub client_auth_vk: HybridVerifyingKey,
    pub client_eph_kem_pk: HybridKemPublicKey,
}

impl IpcClientHello {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::DowngradeRejected, "Invalid IpcClientHello")
        })?;
        let protocol_version = parse_safe_u64(
            obj.get("protocol_version"),
            "clientHello.protocol_version",
            0,
            u32::MAX as u64,
        )? as u32;
        let min_protocol_version = parse_safe_u64(
            obj.get("min_protocol_version"),
            "clientHello.min_protocol_version",
            0,
            u32::MAX as u64,
        )? as u32;
        let required_suite = obj
            .get("required_suite")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let aead = obj
            .get("aead")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let hash = obj
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let client_nonce = parse_byte_array(
            obj.get("client_nonce"),
            Some(32),
            "clientHello.client_nonce",
            32,
        )?;
        let client_auth_vk = obj
            .get("client_auth_vk")
            .map(HybridVerifyingKey::from_value)
            .transpose()?
            .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Missing client_auth_vk"))?;
        let client_eph_kem_pk = obj
            .get("client_eph_kem_pk")
            .map(HybridKemPublicKey::from_value)
            .transpose()?
            .ok_or_else(|| {
                PqcError::new(PqcErrorCode::Serialization, "Missing client_eph_kem_pk")
            })?;
        Ok(Self {
            protocol_version,
            min_protocol_version,
            required_suite,
            aead,
            hash,
            client_nonce,
            client_auth_vk,
            client_eph_kem_pk,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcServerHello {
    pub protocol_version: u32,
    pub selected_suite: String,
    pub aead: String,
    pub hash: String,
    pub server_nonce: Vec<u8>,
    pub server_auth_vk: HybridVerifyingKey,
    pub kem_ciphertext: HybridKemCiphertext,
    pub policy_manifest: Option<SignedPolicyManifest>,
    pub server_signature: HybridSignature,
}

impl IpcServerHello {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Peer did not return a valid CNSA 2.0 ServerHello (possible downgrade attempt)",
            )
        })?;
        let protocol_version = parse_safe_u64(
            obj.get("protocol_version"),
            "serverHello.protocol_version",
            0,
            u32::MAX as u64,
        )? as u32;
        let selected_suite = obj
            .get("selected_suite")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let aead = obj
            .get("aead")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let hash = obj
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let server_nonce = parse_byte_array(
            obj.get("server_nonce"),
            Some(32),
            "serverHello.server_nonce",
            32,
        )?;
        let server_auth_vk = obj
            .get("server_auth_vk")
            .map(HybridVerifyingKey::from_value)
            .transpose()?
            .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Missing server_auth_vk"))?;
        let kem_ciphertext = obj
            .get("kem_ciphertext")
            .map(HybridKemCiphertext::from_value)
            .transpose()?
            .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Missing kem_ciphertext"))?;
        let policy_manifest = match obj.get("policy_manifest") {
            None | Some(Value::Null) => None,
            Some(v) => Some(SignedPolicyManifest::from_value(v)?),
        };
        let server_signature = obj
            .get("server_signature")
            .map(HybridSignature::from_value)
            .transpose()?
            .ok_or_else(|| {
                PqcError::new(PqcErrorCode::Serialization, "Missing server_signature")
            })?;
        Ok(Self {
            protocol_version,
            selected_suite,
            aead,
            hash,
            server_nonce,
            server_auth_vk,
            kem_ciphertext,
            policy_manifest,
            server_signature,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcClientFinish {
    pub transcript_hash: Vec<u8>,
    pub confirmation_mac: Vec<u8>,
    pub client_signature: HybridSignature,
}

impl IpcClientFinish {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw
            .as_object()
            .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Invalid IpcClientFinish"))?;
        let transcript_hash = parse_byte_array(
            obj.get("transcript_hash"),
            Some(SHA384_DIGEST_LEN),
            "clientFinish.transcript_hash",
            SHA384_DIGEST_LEN,
        )?;
        let confirmation_mac = parse_byte_array(
            obj.get("confirmation_mac"),
            Some(SHA384_DIGEST_LEN),
            "clientFinish.confirmation_mac",
            SHA384_DIGEST_LEN,
        )?;
        let client_signature = obj
            .get("client_signature")
            .map(HybridSignature::from_value)
            .transpose()?
            .ok_or_else(|| {
                PqcError::new(PqcErrorCode::Serialization, "Missing client_signature")
            })?;
        Ok(Self {
            transcript_hash,
            confirmation_mac,
            client_signature,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEncryptedFrame {
    pub seq: u64,
    pub blob: SealedBlob,
}

#[derive(Debug, Clone)]
pub struct PqcClientConfig {
    pub policy: IpcTransportPolicy,
    pub floor: AntiDowngradeFloor,
    pub min_policy_seq: u64,
    pub pinned_peer_auth_vk: Option<HybridVerifyingKey>,
    pub pinned_root_vk: Option<SlhDsaRootVerifyingKey>,
    pub client_auth_kp: Option<HybridSigningKeypair>,
    pub floor_file_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PqcServerConfig {
    pub policy: IpcTransportPolicy,
    pub floor: AntiDowngradeFloor,
    pub server_auth_kp: Option<HybridSigningKeypair>,
    pub policy_manifest: Option<SignedPolicyManifest>,
    pub pinned_client_vks: Option<Vec<HybridVerifyingKey>>,
    pub root_vk: Option<SlhDsaRootVerifyingKey>,
}

struct PqcSessionKeys {
    c2s_key: Zeroizing<[u8; AES256_KEY_LEN]>,
    s2c_key: Zeroizing<[u8; AES256_KEY_LEN]>,
    finish_mac_key: Zeroizing<[u8; SHA384_DIGEST_LEN]>,
    transcript_hash: Zeroizing<[u8; SHA384_DIGEST_LEN]>,
}

struct HandshakeTranscriptInputs<'a> {
    client_hello: &'a IpcClientHello,
    server_nonce: &'a [u8],
    server_auth_vk: &'a HybridVerifyingKey,
    selected_version: u32,
    selected_suite: &'a str,
    aead: &'a str,
    hash: &'a str,
    policy_manifest: Option<&'a SignedPolicyManifest>,
}

fn hash_common_transcript_fields(
    inputs: &HandshakeTranscriptInputs<'_>,
    h: &mut CanonicalSha384Hasher,
) {
    h.push_u32(inputs.selected_version);
    h.push_u8(suite_id_byte(inputs.selected_suite));
    h.push_u8(aead_id_byte(inputs.aead));
    h.push_u8(hash_id_byte(inputs.hash));

    h.push_u32(inputs.client_hello.protocol_version);
    h.push_u32(inputs.client_hello.min_protocol_version);
    h.push_u8(suite_id_byte(&inputs.client_hello.required_suite));
    h.push_u8(aead_id_byte(&inputs.client_hello.aead));
    h.push_u8(hash_id_byte(&inputs.client_hello.hash));
    h.push_bytes(&inputs.client_hello.client_nonce);
    inputs.client_hello.client_auth_vk.push_canonical(h);
    inputs.client_hello.client_eph_kem_pk.push_canonical(h);

    h.push_bytes(inputs.server_nonce);
    inputs.server_auth_vk.push_canonical(h);
}

fn hash_manifest_for_transcript(
    manifest: Option<&SignedPolicyManifest>,
    h: &mut CanonicalSha384Hasher,
) {
    if let Some(m) = manifest {
        h.push_u8(1);
        m.push_canonical(h);
    } else {
        h.push_u8(0);
    }
}

fn kem_binding_context(inputs: &HandshakeTranscriptInputs<'_>) -> [u8; SHA384_DIGEST_LEN] {
    let mut h = CanonicalSha384Hasher::new(IPC_KEM_CTX_DOMAIN);
    hash_common_transcript_fields(inputs, &mut h);
    hash_manifest_for_transcript(inputs.policy_manifest, &mut h);
    h.finalize()
}

fn compute_handshake_transcript(
    inputs: &HandshakeTranscriptInputs<'_>,
    kem_ct: &HybridKemCiphertext,
) -> [u8; SHA384_DIGEST_LEN] {
    let mut h = CanonicalSha384Hasher::new(IPC_HANDSHAKE_DOMAIN);
    hash_common_transcript_fields(inputs, &mut h);
    kem_ct.push_canonical(&mut h);
    hash_manifest_for_transcript(inputs.policy_manifest, &mut h);
    h.finalize()
}

fn derive_ipc_session_keys(
    shared_secret: &[u8],
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
) -> Result<PqcSessionKeys, PqcError> {
    let c2s_vec = hkdf_sha384(
        transcript_hash,
        shared_secret,
        IPC_KDF_C2S_INFO,
        AES256_KEY_LEN,
    )?;
    let s2c_vec = hkdf_sha384(
        transcript_hash,
        shared_secret,
        IPC_KDF_S2C_INFO,
        AES256_KEY_LEN,
    )?;
    let finish_vec = hkdf_sha384(
        transcript_hash,
        shared_secret,
        IPC_KDF_FINISH_INFO,
        SHA384_DIGEST_LEN,
    )?;

    let mut c2s_key = Zeroizing::new([0u8; AES256_KEY_LEN]);
    c2s_key.copy_from_slice(&c2s_vec);
    let mut s2c_key = Zeroizing::new([0u8; AES256_KEY_LEN]);
    s2c_key.copy_from_slice(&s2c_vec);
    let mut finish_mac_key = Zeroizing::new([0u8; SHA384_DIGEST_LEN]);
    finish_mac_key.copy_from_slice(&finish_vec);
    let th = Zeroizing::new(*transcript_hash);

    Ok(PqcSessionKeys {
        c2s_key,
        s2c_key,
        finish_mac_key,
        transcript_hash: th,
    })
}

#[derive(Clone, Copy)]
enum Direction {
    C2s,
    S2c,
}

impl Direction {
    fn as_bytes(self) -> &'static [u8] {
        match self {
            Direction::C2s => b"c2s",
            Direction::S2c => b"s2c",
        }
    }
}

fn ipc_frame_aad(
    direction: Direction,
    seq: u64,
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(IPC_FRAME_AAD_DOMAIN.len() + 3 + 8 + SHA384_DIGEST_LEN);
    out.extend_from_slice(IPC_FRAME_AAD_DOMAIN);
    out.extend_from_slice(direction.as_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(transcript_hash);
    out
}

#[derive(Deserialize)]
struct RawEncryptedFrame {
    #[serde(default)]
    seq: Option<SafeJsonU64>,
    #[serde(default)]
    blob: Option<RawSealedBlob>,
}

fn validate_frame_seq_and_aad(
    seq: u64,
    expected_recv_seq: u64,
    direction: Direction,
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
) -> Result<(u64, Vec<u8>), PqcError> {
    if !(1..=MAX_JS_SAFE_INT).contains(&seq) {
        return Err(PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid frame.seq: expected safe integer in [1, {MAX_JS_SAFE_INT}]"),
        ));
    }
    if seq > MAX_AEAD_FRAME_SEQ {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("IPC AES-GCM frame sequence limit reached (max {MAX_AEAD_FRAME_SEQ})"),
        ));
    }
    if seq != expected_recv_seq {
        return Err(PqcError::new(
            PqcErrorCode::SequenceMismatch,
            format!(
                "IPC sequence mismatch (expected {expected_recv_seq}, got {seq}): possible replay or drop"
            ),
        ));
    }
    let next_seq = expected_recv_seq
        .checked_add(1)
        .ok_or_else(|| PqcError::new(PqcErrorCode::PolicyViolation, "IPC sequence overflow"))?;
    let aad = ipc_frame_aad(direction, seq, transcript_hash);
    Ok((next_seq, aad))
}

#[cfg(test)]
pub(super) fn validate_frame_seq_and_aad_for_test(
    seq: u64,
    expected_recv_seq: u64,
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
) -> Result<(u64, Vec<u8>), PqcError> {
    validate_frame_seq_and_aad(seq, expected_recv_seq, Direction::C2s, transcript_hash)
}

fn parse_decrypted_frame_object(plaintext: &[u8]) -> Result<Map<String, Value>, PqcError> {
    let parsed: Value = serde_json::from_slice(plaintext).map_err(|_| {
        PqcError::new(
            PqcErrorCode::Serialization,
            "Decrypted IPC frame is not valid JSON",
        )
    })?;
    let Value::Object(map) = parsed else {
        return Err(PqcError::new(
            PqcErrorCode::Serialization,
            "Decrypted IPC frame must be a JSON object",
        ));
    };
    Ok(map)
}

fn open_frame_with_key(
    recv_key: &[u8],
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
    direction: Direction,
    expected_recv_seq: u64,
    raw: &Value,
) -> Result<(Map<String, Value>, u64), PqcError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Invalid IpcEncryptedFrame"))?;
    let seq = parse_safe_u64(obj.get("seq"), "frame.seq", 1, MAX_JS_SAFE_INT)?;
    let (next_seq, aad) =
        validate_frame_seq_and_aad(seq, expected_recv_seq, direction, transcript_hash)?;
    let blob = obj
        .get("blob")
        .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Missing frame.blob"))?;
    let plaintext = aes256_gcm_open_value(recv_key, &aad, blob)?;
    let map = parse_decrypted_frame_object(&plaintext)?;
    Ok((map, next_seq))
}

fn open_frame_bytes_with_key(
    recv_key: &[u8],
    transcript_hash: &[u8; SHA384_DIGEST_LEN],
    direction: Direction,
    expected_recv_seq: u64,
    line_bytes: &[u8],
) -> Result<(Map<String, Value>, u64), PqcError> {
    let frame: RawEncryptedFrame =
        serde_json::from_slice(line_bytes).map_err(map_serde_json_pqc_error)?;
    let seq = frame.seq.map(|s| s.0).ok_or_else(|| {
        PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid frame.seq: expected safe integer in [1, {MAX_JS_SAFE_INT}]"),
        )
    })?;
    let (next_seq, aad) =
        validate_frame_seq_and_aad(seq, expected_recv_seq, direction, transcript_hash)?;
    let blob = frame
        .blob
        .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Missing frame.blob"))?;
    let plaintext = aes256_gcm_open_raw_blob(recv_key, &aad, blob)?;
    let map = parse_decrypted_frame_object(&plaintext)?;
    Ok((map, next_seq))
}

fn direction_recv_key(keys: &PqcSessionKeys, direction: Direction) -> &[u8] {
    match direction {
        Direction::C2s => &keys.c2s_key[..],
        Direction::S2c => &keys.s2c_key[..],
    }
}

fn open_authenticated_frame(
    keys: &PqcSessionKeys,
    direction: Direction,
    expected_recv_seq: u64,
    raw: &Value,
) -> Result<(Map<String, Value>, u64), PqcError> {
    open_frame_with_key(
        direction_recv_key(keys, direction),
        &keys.transcript_hash,
        direction,
        expected_recv_seq,
        raw,
    )
}

fn open_authenticated_frame_bytes(
    keys: &PqcSessionKeys,
    direction: Direction,
    expected_recv_seq: u64,
    line_bytes: &[u8],
) -> Result<(Map<String, Value>, u64), PqcError> {
    open_frame_bytes_with_key(
        direction_recv_key(keys, direction),
        &keys.transcript_hash,
        direction,
        expected_recv_seq,
        line_bytes,
    )
}

fn serialize_object_payload_zeroizing(payload: &Value) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    if !payload.is_object() {
        return Err(PqcError::new(
            PqcErrorCode::Serialization,
            "IPC payload must be a JSON object",
        ));
    }
    serde_json::to_vec(payload)
        .map(Zeroizing::new)
        .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))
}

fn seal_authenticated_frame(
    keys: &PqcSessionKeys,
    direction: Direction,
    seq: u64,
    payload: &Value,
) -> Result<IpcEncryptedFrame, PqcError> {
    if seq == 0 || seq > MAX_AEAD_FRAME_SEQ || seq.checked_add(1).is_none() {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("IPC AES-GCM frame sequence limit exceeded (max {MAX_AEAD_FRAME_SEQ})"),
        ));
    }
    let key = match direction {
        Direction::C2s => &keys.c2s_key[..],
        Direction::S2c => &keys.s2c_key[..],
    };
    let aad = ipc_frame_aad(direction, seq, &keys.transcript_hash);
    let plaintext = serialize_object_payload_zeroizing(payload)?;
    let blob = aes256_gcm_seal(key, &aad, &plaintext)?;
    Ok(IpcEncryptedFrame { seq, blob })
}

fn seal_authenticated_frame_line(
    keys: &PqcSessionKeys,
    direction: Direction,
    seq: u64,
    payload: &Value,
) -> Result<Vec<u8>, PqcError> {
    if seq == 0 || seq > MAX_AEAD_FRAME_SEQ || seq.checked_add(1).is_none() {
        return Err(PqcError::new(
            PqcErrorCode::PolicyViolation,
            format!("IPC AES-GCM frame sequence limit exceeded (max {MAX_AEAD_FRAME_SEQ})"),
        ));
    }
    let key = match direction {
        Direction::C2s => &keys.c2s_key[..],
        Direction::S2c => &keys.s2c_key[..],
    };
    let aad = ipc_frame_aad(direction, seq, &keys.transcript_hash);
    let plaintext = serialize_object_payload_zeroizing(payload)?;
    encode_encrypted_frame_line(seq, key, &aad, &plaintext)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerState {
    AwaitingClientHello,
    AwaitingClientFinish,
    Authenticated,
    Closed,
}

/// Server-side CNSA 2.0 PQC IPC session state machine over line-delimited JSON.
pub struct PqcIpcServerSession {
    server_auth_kp: HybridSigningKeypair,
    floor: AntiDowngradeFloor,
    pinned_client_vks: Option<Vec<HybridVerifyingKey>>,
    policy_manifest: Option<SignedPolicyManifest>,
    state: ServerState,
    pending_client_auth_vk: Option<HybridVerifyingKey>,
    keys: Option<PqcSessionKeys>,
    next_send_seq: u64,
    expected_recv_seq: u64,
}

impl PqcIpcServerSession {
    pub fn new(
        server_auth_kp: HybridSigningKeypair,
        floor: AntiDowngradeFloor,
        pinned_client_vks: Option<Vec<HybridVerifyingKey>>,
        policy_manifest: Option<SignedPolicyManifest>,
    ) -> Self {
        Self {
            server_auth_kp,
            floor,
            pinned_client_vks,
            policy_manifest,
            state: ServerState::AwaitingClientHello,
            pending_client_auth_vk: None,
            keys: None,
            next_send_seq: 1,
            expected_recv_seq: 1,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.state == ServerState::Authenticated
    }

    /// Processes one handshake JSON object and returns an optional ServerHello response value.
    pub fn handle_handshake_object(&mut self, raw: &Value) -> Result<Option<Value>, PqcError> {
        let res = match self.state {
            ServerState::AwaitingClientHello => (|| -> Result<Option<Value>, PqcError> {
                let client_hello = IpcClientHello::from_value(raw)?;
                self.floor.validate_suite(
                    client_hello.protocol_version,
                    &client_hello.required_suite,
                    &client_hello.aead,
                    &client_hello.hash,
                )?;
                if client_hello.min_protocol_version > CURRENT_PROTOCOL_VERSION {
                    return Err(PqcError::new(
                        PqcErrorCode::DowngradeRejected,
                        "Client min_protocol_version exceeds server version",
                    ));
                }
                if let Some(pinned) = &self.pinned_client_vks {
                    if !pinned
                        .iter()
                        .any(|vk| vk.constant_time_eq(&client_hello.client_auth_vk))
                    {
                        return Err(PqcError::new(
                            PqcErrorCode::SignatureInvalid,
                            "Client auth verifying key rejected",
                        ));
                    }
                }

                let server_nonce = random_bytes::<32>()?;
                let server_auth_vk = self.server_auth_kp.verifying_key();
                let transcript_inputs = HandshakeTranscriptInputs {
                    client_hello: &client_hello,
                    server_nonce: &*server_nonce,
                    server_auth_vk: &server_auth_vk,
                    selected_version: CURRENT_PROTOCOL_VERSION,
                    selected_suite: CRYPTO_SUITE_CNSA2,
                    aead: AEAD_PROFILE_AES256_GCM,
                    hash: HASH_PROFILE_SHA384,
                    policy_manifest: self.policy_manifest.as_ref(),
                };
                let kem_ctx = kem_binding_context(&transcript_inputs);
                let (kem_ciphertext, shared_secret) =
                    hybrid_kem_encapsulate(&kem_ctx, &client_hello.client_eph_kem_pk)?;
                let transcript = compute_handshake_transcript(&transcript_inputs, &kem_ciphertext);
                let server_signature = self
                    .server_auth_kp
                    .sign(IPC_HANDSHAKE_DOMAIN, &transcript)?;
                let keys = derive_ipc_session_keys(&*shared_secret, &transcript)?;

                let server_hello = IpcServerHello {
                    protocol_version: CURRENT_PROTOCOL_VERSION,
                    selected_suite: CRYPTO_SUITE_CNSA2.to_string(),
                    aead: AEAD_PROFILE_AES256_GCM.to_string(),
                    hash: HASH_PROFILE_SHA384.to_string(),
                    server_nonce: server_nonce.to_vec(),
                    server_auth_vk,
                    kem_ciphertext,
                    policy_manifest: self.policy_manifest.clone(),
                    server_signature,
                };
                let response_val = serde_json::to_value(&server_hello)
                    .map_err(|e| PqcError::new(PqcErrorCode::Serialization, e.to_string()))?;

                self.keys = Some(keys);
                self.pending_client_auth_vk = Some(client_hello.client_auth_vk);
                self.state = ServerState::AwaitingClientFinish;
                Ok(Some(response_val))
            })(),
            ServerState::AwaitingClientFinish => {
                let finish_res = (|| -> Result<Option<Value>, PqcError> {
                    let finish = IpcClientFinish::from_value(raw)?;
                    let Some(keys) = self.keys.as_mut() else {
                        return Err(PqcError::new(
                            PqcErrorCode::PolicyViolation,
                            "Handshake state missing session keys",
                        ));
                    };
                    let Some(pending_vk) = self.pending_client_auth_vk.as_ref() else {
                        return Err(PqcError::new(
                            PqcErrorCode::PolicyViolation,
                            "Handshake state missing session keys",
                        ));
                    };
                    if !constant_time_equal(&finish.transcript_hash, &keys.transcript_hash[..]) {
                        return Err(PqcError::new(
                            PqcErrorCode::SignatureInvalid,
                            "Client transcript hash mismatch",
                        ));
                    }
                    hmac_sha384_verify(
                        &keys.finish_mac_key[..],
                        &keys.transcript_hash[..],
                        &finish.confirmation_mac,
                    )?;
                    pending_vk.verify(
                        IPC_FINISH_DOMAIN,
                        &keys.transcript_hash[..],
                        &finish.client_signature,
                    )?;
                    keys.finish_mac_key.zeroize();
                    Ok(None)
                })();
                if finish_res.is_ok() {
                    self.state = ServerState::Authenticated;
                }
                finish_res
            }
            ServerState::Authenticated => Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Unexpected handshake frame in state authenticated",
            )),
            ServerState::Closed => Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Unexpected handshake frame in state closed",
            )),
        };
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn decrypt_incoming_frame(&mut self, raw: &Value) -> Result<Map<String, Value>, PqcError> {
        let res = (|| -> Result<Map<String, Value>, PqcError> {
            if self.state != ServerState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                )
            })?;
            let (payload, next_seq) =
                open_authenticated_frame(keys, Direction::C2s, self.expected_recv_seq, raw)?;
            self.expected_recv_seq = next_seq;
            Ok(payload)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn decrypt_incoming_frame_bytes(
        &mut self,
        line_bytes: &[u8],
    ) -> Result<Map<String, Value>, PqcError> {
        let res = (|| -> Result<Map<String, Value>, PqcError> {
            if self.state != ServerState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                )
            })?;
            let (payload, next_seq) = open_authenticated_frame_bytes(
                keys,
                Direction::C2s,
                self.expected_recv_seq,
                line_bytes,
            )?;
            self.expected_recv_seq = next_seq;
            Ok(payload)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn encrypt_outgoing_object(
        &mut self,
        payload: &Value,
    ) -> Result<IpcEncryptedFrame, PqcError> {
        let res = (|| -> Result<IpcEncryptedFrame, PqcError> {
            if self.state != ServerState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                )
            })?;
            let frame =
                seal_authenticated_frame(keys, Direction::S2c, self.next_send_seq, payload)?;
            self.next_send_seq += 1;
            Ok(frame)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn encrypt_outgoing_frame_line(&mut self, payload: &Value) -> Result<Vec<u8>, PqcError> {
        let res = (|| -> Result<Vec<u8>, PqcError> {
            if self.state != ServerState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                )
            })?;
            let line =
                seal_authenticated_frame_line(keys, Direction::S2c, self.next_send_seq, payload)?;
            self.next_send_seq += 1;
            Ok(line)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    /// Splits an authenticated server session into independent read/write frame encryptors.
    pub fn into_split_authenticated(
        mut self,
    ) -> Result<(PqcFrameReader, PqcFrameWriter), PqcError> {
        if self.state != ServerState::Authenticated {
            self.destroy();
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot split server session before authentication completes",
            ));
        }
        let Some(keys) = self.keys.take() else {
            self.destroy();
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot split server session without session keys",
            ));
        };
        Ok(split_session_keys(
            keys,
            Direction::C2s,
            Direction::S2c,
            self.expected_recv_seq,
            self.next_send_seq,
        ))
    }

    pub fn destroy(&mut self) {
        self.state = ServerState::Closed;
        self.keys = None;
        self.pending_client_auth_vk = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientState {
    Init,
    AwaitingServerHello,
    Authenticated,
    Closed,
}

/// Client-side CNSA 2.0 PQC IPC session state machine over line-delimited JSON.
pub struct PqcIpcClientSession {
    config: PqcClientConfig,
    client_auth_kp: HybridSigningKeypair,
    eph_kem_kp: Option<HybridKemKeypair>,
    client_hello: Option<IpcClientHello>,
    keys: Option<PqcSessionKeys>,
    state: ClientState,
    next_send_seq: u64,
    expected_recv_seq: u64,
}

impl PqcIpcClientSession {
    pub fn new(
        config: PqcClientConfig,
        client_auth_kp_override: Option<HybridSigningKeypair>,
    ) -> Result<Self, PqcError> {
        if config.policy != IpcTransportPolicy::Cnsa2Strict {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "PqcIpcClientSession requires cnsa2_strict policy",
            ));
        }
        let kp = client_auth_kp_override
            .or_else(|| config.client_auth_kp.clone())
            .ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "PqcIpcClientSession requires a client signing keypair",
                )
            })?;
        Ok(Self {
            config,
            client_auth_kp: kp,
            eph_kem_kp: None,
            client_hello: None,
            keys: None,
            state: ClientState::Init,
            next_send_seq: 1,
            expected_recv_seq: 1,
        })
    }

    pub fn is_authenticated(&self) -> bool {
        self.state == ClientState::Authenticated
    }

    pub fn transcript_hash(&self) -> Option<&[u8; SHA384_DIGEST_LEN]> {
        self.keys.as_ref().map(|k| &*k.transcript_hash)
    }

    pub fn start_handshake(&mut self) -> Result<IpcClientHello, PqcError> {
        let res = (|| -> Result<IpcClientHello, PqcError> {
            if self.state != ClientState::Init {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Handshake already started",
                ));
            }
            let eph_kem_kp = HybridKemKeypair::generate()?;
            let client_nonce = random_bytes::<32>()?;
            let hello = IpcClientHello {
                protocol_version: CURRENT_PROTOCOL_VERSION,
                min_protocol_version: self.config.floor.min_protocol_version,
                required_suite: CRYPTO_SUITE_CNSA2.to_string(),
                aead: AEAD_PROFILE_AES256_GCM.to_string(),
                hash: HASH_PROFILE_SHA384.to_string(),
                client_nonce: client_nonce.to_vec(),
                client_auth_vk: self.client_auth_kp.verifying_key(),
                client_eph_kem_pk: eph_kem_kp.public_key(),
            };
            self.eph_kem_kp = Some(eph_kem_kp);
            self.client_hello = Some(hello.clone());
            self.state = ClientState::AwaitingServerHello;
            Ok(hello)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn process_server_hello(&mut self, raw: &Value) -> Result<IpcClientFinish, PqcError> {
        let res = (|| -> Result<IpcClientFinish, PqcError> {
            if self.state != ClientState::AwaitingServerHello {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Unexpected ServerHello in current handshake state",
                ));
            }
            let Some(client_hello) = self.client_hello.as_ref() else {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Unexpected ServerHello in current handshake state",
                ));
            };
            if self.eph_kem_kp.is_none() {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Unexpected ServerHello in current handshake state",
                ));
            }

            let server_hello = IpcServerHello::from_value(raw)?;
            self.config.floor.validate_suite(
                server_hello.protocol_version,
                &server_hello.selected_suite,
                &server_hello.aead,
                &server_hello.hash,
            )?;
            if server_hello.protocol_version < client_hello.min_protocol_version {
                return Err(PqcError::new(
                    PqcErrorCode::DowngradeRejected,
                    "Server selected protocol version below client minimum",
                ));
            }

            let mut validated_manifest_seq: Option<(SlhDsaRootVerifyingKey, SignedPolicyManifest)> =
                None;
            if let Some(manifest) = server_hello.policy_manifest.as_ref() {
                let Some(pinned_root) = self.config.pinned_root_vk.as_ref() else {
                    return Err(PqcError::new(
                        PqcErrorCode::DowngradeRejected,
                        "Server sent policy_manifest without an explicitly pinned SLH-DSA root key",
                    ));
                };
                manifest.verify(&self.config.floor, pinned_root, self.config.min_policy_seq)?;
                if manifest.body.ipc_policy != IpcTransportPolicy::Cnsa2Strict {
                    return Err(PqcError::new(
                        PqcErrorCode::DowngradeRejected,
                        "Server manifest attempted to downgrade IPC transport policy",
                    ));
                }
                if let Some(pinned_pk) = manifest.body.pinned_peer_auth_pk.as_ref() {
                    if !pinned_pk.constant_time_eq(&server_hello.server_auth_vk) {
                        return Err(PqcError::new(
                            PqcErrorCode::SignatureInvalid,
                            "Server auth key does not match SLH-DSA-signed policy manifest",
                        ));
                    }
                } else if self.config.pinned_peer_auth_vk.is_none() {
                    return Err(PqcError::new(
                        PqcErrorCode::DowngradeRejected,
                        "Signed manifest lacks pinned_peer_auth_pk and no pinnedPeerAuthVk is configured",
                    ));
                }
                validated_manifest_seq = Some((pinned_root.clone(), manifest.clone()));
            } else if self.config.pinned_root_vk.is_some() {
                return Err(PqcError::new(
                    PqcErrorCode::DowngradeRejected,
                    "SLH-DSA root key pinned but server omitted signed policy manifest",
                ));
            } else if self.config.pinned_peer_auth_vk.is_none() {
                return Err(PqcError::new(
                    PqcErrorCode::DowngradeRejected,
                    "Cnsa2Strict IPC requires pinned server identity (pinnedRootVk or pinnedPeerAuthVk)",
                ));
            }

            if let Some(pinned_peer) = self.config.pinned_peer_auth_vk.as_ref() {
                if !server_hello.server_auth_vk.constant_time_eq(pinned_peer) {
                    return Err(PqcError::new(
                        PqcErrorCode::SignatureInvalid,
                        "Server auth verifying key does not match pinned peer key",
                    ));
                }
            }

            let transcript_inputs = HandshakeTranscriptInputs {
                client_hello,
                server_nonce: &server_hello.server_nonce,
                server_auth_vk: &server_hello.server_auth_vk,
                selected_version: server_hello.protocol_version,
                selected_suite: &server_hello.selected_suite,
                aead: &server_hello.aead,
                hash: &server_hello.hash,
                policy_manifest: server_hello.policy_manifest.as_ref(),
            };
            let transcript =
                compute_handshake_transcript(&transcript_inputs, &server_hello.kem_ciphertext);
            server_hello.server_auth_vk.verify(
                IPC_HANDSHAKE_DOMAIN,
                &transcript,
                &server_hello.server_signature,
            )?;

            let kem_ctx = kem_binding_context(&transcript_inputs);
            let eph_kem_kp = self.eph_kem_kp.take().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Unexpected ServerHello in current handshake state",
                )
            })?;
            let shared_secret = eph_kem_kp.decapsulate(&kem_ctx, &server_hello.kem_ciphertext)?;
            let mut keys = derive_ipc_session_keys(&*shared_secret, &transcript)?;
            let confirmation_mac = hmac_sha384(&keys.finish_mac_key[..], &transcript)?;
            keys.finish_mac_key.zeroize();
            let client_signature = self.client_auth_kp.sign(IPC_FINISH_DOMAIN, &transcript)?;

            if let Some((pinned_root, manifest)) = validated_manifest_seq {
                check_manifest_seq_not_rolled_back(&pinned_root, manifest.body.policy_seq)?;
                if let Some(floor_path) = self.config.floor_file_path.as_ref() {
                    ratchet_persisted_floor(
                        floor_path,
                        &PersistedPolicyFloor {
                            min_protocol_version: manifest.body.floor.min_protocol_version,
                            min_policy_seq: manifest.body.policy_seq,
                            ipc_policy: manifest.body.ipc_policy,
                        },
                    )?;
                }
                check_and_record_manifest_seq(&pinned_root, manifest.body.policy_seq)?;
            }

            self.keys = Some(keys);
            self.state = ClientState::Authenticated;
            Ok(IpcClientFinish {
                transcript_hash: transcript.to_vec(),
                confirmation_mac: confirmation_mac.to_vec(),
                client_signature,
            })
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn encrypt_outgoing_object(
        &mut self,
        payload: &Value,
    ) -> Result<IpcEncryptedFrame, PqcError> {
        let res = (|| -> Result<IpcEncryptedFrame, PqcError> {
            if self.state != ClientState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                )
            })?;
            let frame =
                seal_authenticated_frame(keys, Direction::C2s, self.next_send_seq, payload)?;
            self.next_send_seq += 1;
            Ok(frame)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn encrypt_outgoing_frame_line(&mut self, payload: &Value) -> Result<Vec<u8>, PqcError> {
        let res = (|| -> Result<Vec<u8>, PqcError> {
            if self.state != ClientState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot encrypt frame before authentication completes",
                )
            })?;
            let line =
                seal_authenticated_frame_line(keys, Direction::C2s, self.next_send_seq, payload)?;
            self.next_send_seq += 1;
            Ok(line)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn decrypt_incoming_frame(&mut self, raw: &Value) -> Result<Map<String, Value>, PqcError> {
        let res = (|| -> Result<Map<String, Value>, PqcError> {
            if self.state != ClientState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                )
            })?;
            let (payload, next_seq) =
                open_authenticated_frame(keys, Direction::S2c, self.expected_recv_seq, raw)?;
            self.expected_recv_seq = next_seq;
            Ok(payload)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    pub fn decrypt_incoming_frame_bytes(
        &mut self,
        line_bytes: &[u8],
    ) -> Result<Map<String, Value>, PqcError> {
        let res = (|| -> Result<Map<String, Value>, PqcError> {
            if self.state != ClientState::Authenticated {
                return Err(PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                ));
            }
            let keys = self.keys.as_ref().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::PolicyViolation,
                    "Cannot decrypt frame before authentication completes",
                )
            })?;
            let (payload, next_seq) = open_authenticated_frame_bytes(
                keys,
                Direction::S2c,
                self.expected_recv_seq,
                line_bytes,
            )?;
            self.expected_recv_seq = next_seq;
            Ok(payload)
        })();
        if res.is_err() {
            self.destroy();
        }
        res
    }

    /// Splits an authenticated client session into independent read/write frame encryptors.
    pub fn into_split_authenticated(
        mut self,
    ) -> Result<(PqcFrameReader, PqcFrameWriter), PqcError> {
        if self.state != ClientState::Authenticated {
            self.destroy();
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot split client session before authentication completes",
            ));
        }
        let Some(keys) = self.keys.take() else {
            self.destroy();
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot split client session without session keys",
            ));
        };
        Ok(split_session_keys(
            keys,
            Direction::S2c,
            Direction::C2s,
            self.expected_recv_seq,
            self.next_send_seq,
        ))
    }

    pub fn destroy(&mut self) {
        self.state = ClientState::Closed;
        self.client_hello = None;
        self.eph_kem_kp = None;
        self.keys = None;
    }
}

/// Decrypts incoming frames for an authenticated PQC IPC connection.
pub struct PqcFrameReader {
    recv_key: Zeroizing<[u8; AES256_KEY_LEN]>,
    transcript_hash: Zeroizing<[u8; SHA384_DIGEST_LEN]>,
    direction: Direction,
    expected_recv_seq: u64,
    closed: bool,
}

/// Encrypts outgoing frames for an authenticated PQC IPC connection.
pub struct PqcFrameWriter {
    send_key: Zeroizing<[u8; AES256_KEY_LEN]>,
    transcript_hash: Zeroizing<[u8; SHA384_DIGEST_LEN]>,
    direction: Direction,
    next_send_seq: u64,
    closed: bool,
}

fn split_session_keys(
    keys: PqcSessionKeys,
    recv_dir: Direction,
    send_dir: Direction,
    expected_recv_seq: u64,
    next_send_seq: u64,
) -> (PqcFrameReader, PqcFrameWriter) {
    let (recv_key, send_key) = match (recv_dir, send_dir) {
        (Direction::C2s, Direction::S2c) => (keys.c2s_key, keys.s2c_key),
        (Direction::S2c, Direction::C2s) => (keys.s2c_key, keys.c2s_key),
        _ => unreachable!(),
    };
    let reader = PqcFrameReader {
        recv_key,
        transcript_hash: keys.transcript_hash.clone(),
        direction: recv_dir,
        expected_recv_seq,
        closed: false,
    };
    let writer = PqcFrameWriter {
        send_key,
        transcript_hash: keys.transcript_hash,
        direction: send_dir,
        next_send_seq,
        closed: false,
    };
    (reader, writer)
}

impl PqcFrameReader {
    pub fn transcript_hash(&self) -> &[u8; SHA384_DIGEST_LEN] {
        &self.transcript_hash
    }

    fn close_and_zeroize(&mut self) {
        self.closed = true;
        self.recv_key.zeroize();
        self.transcript_hash.zeroize();
    }

    pub fn decrypt_incoming_frame(&mut self, raw: &Value) -> Result<Map<String, Value>, PqcError> {
        if self.closed {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot decrypt frame on closed PQC frame reader",
            ));
        }
        match open_frame_with_key(
            &self.recv_key[..],
            &self.transcript_hash,
            self.direction,
            self.expected_recv_seq,
            raw,
        ) {
            Ok((payload, next_seq)) => {
                self.expected_recv_seq = next_seq;
                Ok(payload)
            }
            Err(err) => {
                self.close_and_zeroize();
                Err(err)
            }
        }
    }

    pub fn decrypt_incoming_frame_bytes(
        &mut self,
        line_bytes: &[u8],
    ) -> Result<Map<String, Value>, PqcError> {
        if self.closed {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot decrypt frame on closed PQC frame reader",
            ));
        }
        match open_frame_bytes_with_key(
            &self.recv_key[..],
            &self.transcript_hash,
            self.direction,
            self.expected_recv_seq,
            line_bytes,
        ) {
            Ok((payload, next_seq)) => {
                self.expected_recv_seq = next_seq;
                Ok(payload)
            }
            Err(err) => {
                self.close_and_zeroize();
                Err(err)
            }
        }
    }
}

impl PqcFrameWriter {
    pub fn transcript_hash(&self) -> &[u8; SHA384_DIGEST_LEN] {
        &self.transcript_hash
    }

    fn close_and_zeroize(&mut self) {
        self.closed = true;
        self.send_key.zeroize();
        self.transcript_hash.zeroize();
    }

    pub fn encrypt_outgoing_frame_line(&mut self, payload: &Value) -> Result<Vec<u8>, PqcError> {
        if self.closed {
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Cannot encrypt frame on closed PQC frame writer",
            ));
        }
        if self.next_send_seq == 0
            || self.next_send_seq > MAX_AEAD_FRAME_SEQ
            || self.next_send_seq.checked_add(1).is_none()
        {
            self.close_and_zeroize();
            return Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("IPC AES-GCM frame sequence limit exceeded (max {MAX_AEAD_FRAME_SEQ})"),
            ));
        }
        let aad = ipc_frame_aad(self.direction, self.next_send_seq, &self.transcript_hash);
        let plaintext = match serialize_object_payload_zeroizing(payload) {
            Ok(pt) => pt,
            Err(err) => {
                self.close_and_zeroize();
                return Err(err);
            }
        };
        let line = match encode_encrypted_frame_line(
            self.next_send_seq,
            &self.send_key[..],
            &aad,
            &plaintext,
        ) {
            Ok(l) => l,
            Err(err) => {
                self.close_and_zeroize();
                return Err(err);
            }
        };
        self.next_send_seq += 1;
        Ok(line)
    }
}
