//! Unit, security, and cross-language TypeScript-to-Rust CNSA 2.0 test suite.

use super::*;
use crate::error::PqcErrorCode;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use tempfile::TempDir;

static PQC_GLOBAL_LOCK: Mutex<()> = Mutex::new(());

const PQC_ENV_VARS: &[&str] = &[
    "CHROME_CONTROLLER_IPC_POLICY",
    "CHROME_CONTROLLER_ROOT_VK",
    "CHROME_CONTROLLER_PEER_AUTH_VK",
    "CHROME_CONTROLLER_MIN_POLICY_SEQ",
    "CHROME_CONTROLLER_POLICY_FLOOR_FILE",
    "CHROME_CONTROLLER_POLICY_MANIFEST",
    "CHROME_CONTROLLER_CLIENT_KEY_FILE",
    "CHROME_CONTROLLER_SERVER_KEY_FILE",
    "CHROME_CONTROLLER_PINNED_CLIENT_VKS",
    "CHROME_CONTROLLER_PQC_DIR",
    "XDG_RUNTIME_DIR",
];

struct PqcEnvReset(Vec<(&'static str, Option<String>)>);

impl PqcEnvReset {
    fn clear_and_set(pairs: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(PQC_ENV_VARS.len());
        for &k in PQC_ENV_VARS {
            saved.push((k, std::env::var(k).ok()));
            std::env::remove_var(k);
        }
        for &(k, v) in pairs {
            std::env::set_var(k, v);
        }
        Self(saved)
    }
}

impl Drop for PqcEnvReset {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..) {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        reset_accepted_manifest_seq_cache_for_tests();
    }
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn load_ts_vectors() -> Value {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir.join("tests/fixtures/pqc_ts_vectors.json");
    let raw = fs::read_to_string(&path).expect("pqc_ts_vectors.json must exist");
    serde_json::from_str(&raw).expect("pqc_ts_vectors.json must parse")
}

#[test]
fn ts_cross_check_hashes_hkdf_hmac_aead_signatures_and_manifest() {
    let v = load_ts_vectors();
    let domain = b"test-domain/v1";
    let msg = b"hello-cnsa2-vector";

    // SHA-384 domain-separated hash
    let hash_hex = encode_hex(&sha384_domain(domain, &[msg, &[1, 2, 3]]));
    assert_eq!(hash_hex, v["hashVec"].as_str().unwrap());

    // HKDF-SHA384 (non-empty and empty salt)
    let hkdf_non_empty = hkdf_sha384(b"salt-123", b"ikm-456", b"info-789", 32).unwrap();
    assert_eq!(
        encode_hex(&hkdf_non_empty),
        v["hkdfNonEmpty"].as_str().unwrap()
    );
    let hkdf_empty = hkdf_sha384(&[], b"ikm-456", b"info-789", 48).unwrap();
    assert_eq!(
        encode_hex(&hkdf_empty),
        v["hkdfEmptySalt"].as_str().unwrap()
    );

    // HMAC-SHA384
    let hmac_mac = hmac_sha384(b"hmac-key-material", msg).unwrap();
    assert_eq!(encode_hex(&*hmac_mac), v["hmacVec"].as_str().unwrap());
    hmac_sha384_verify(b"hmac-key-material", msg, &*hmac_mac).unwrap();
    let err = hmac_sha384_verify(b"hmac-key-material", b"tampered", &*hmac_mac).unwrap_err();
    assert_eq!(err.code, PqcErrorCode::SignatureInvalid);

    // AES-256-GCM SealedBlob produced by TypeScript
    let aead_key = decode_hex(v["aeadKeyHex"].as_str().unwrap(), Some(32)).unwrap();
    let aead_aad = v["aeadAad"].as_str().unwrap().as_bytes();
    let pt = aes256_gcm_open_value(&aead_key, aead_aad, &v["sealedBlob"]).unwrap();
    assert_eq!(std::str::from_utf8(&pt).unwrap(), "{\"hello\":\"world\"}");
    let bad_aad = aes256_gcm_open_value(&aead_key, b"wrong-aad", &v["sealedBlob"]).unwrap_err();
    assert_eq!(bad_aad.code, PqcErrorCode::DecryptFailed);

    // HybridSigningKeypair from TS seed -> exact VK, fingerprint, verifies TS signature
    let op_kp = HybridSigningKeypair::from_seed_value(&v["opSeed"]).unwrap();
    let op_vk = op_kp.verifying_key();
    assert_eq!(op_vk, HybridVerifyingKey::from_value(&v["opVk"]).unwrap());
    assert_eq!(
        encode_hex(&op_vk.fingerprint()),
        v["opVkFp"].as_str().unwrap()
    );
    let ts_op_sig = HybridSignature::from_value(&v["opSig"]).unwrap();
    op_vk.verify(domain, msg, &ts_op_sig).unwrap();

    // Flipping either ML-DSA-87 or Ed25519 signature half must fail
    let mut corrupted_mldsa = ts_op_sig.clone();
    corrupted_mldsa.ml_dsa_sig[10] ^= 0x01;
    assert_eq!(
        op_vk
            .verify(domain, msg, &corrupted_mldsa)
            .unwrap_err()
            .code,
        PqcErrorCode::SignatureInvalid
    );
    let mut corrupted_ed = ts_op_sig;
    corrupted_ed.ed25519_sig[5] ^= 0x01;
    assert_eq!(
        op_vk.verify(domain, msg, &corrupted_ed).unwrap_err().code,
        PqcErrorCode::SignatureInvalid
    );

    // SLH-DSA-SHA2-256f from TS seed -> exact VK, fingerprint, verifies TS root signature
    let root_kp = SlhDsaRootKeypair::from_seed_hex(v["rootSeedHex"].as_str().unwrap()).unwrap();
    let root_vk = root_kp.verifying_key();
    assert_eq!(root_vk.to_hex(), v["rootVkHex"].as_str().unwrap());
    assert_eq!(
        encode_hex(&root_vk.fingerprint()),
        v["rootVkFp"].as_str().unwrap()
    );
    let ts_root_sig = SlhDsaRootSignature {
        profile: SLH_DSA_PROFILE_256F.to_string(),
        sig_bytes: decode_hex(
            v["rootSigHex"].as_str().unwrap(),
            Some(SLHDSA_SHA2_256F_SIG_LEN),
        )
        .unwrap(),
    };
    root_vk.verify(domain, msg, &ts_root_sig).unwrap();

    // SignedPolicyManifest generated & signed by TypeScript -> exact canonical digest + full verify
    let manifest = SignedPolicyManifest::from_value(&v["signedManifest"]).unwrap();
    assert_eq!(
        encode_hex(&manifest.body.canonical_digest()),
        v["manifestDigestHex"].as_str().unwrap()
    );
    manifest
        .verify(&cnsa2_strict_floor(3), &root_vk, 7)
        .unwrap();
    // Rollback below seq=7 must fail
    let rollback = manifest
        .verify(&cnsa2_strict_floor(3), &root_vk, 8)
        .unwrap_err();
    assert_eq!(rollback.code, PqcErrorCode::DowngradeRejected);
}

#[test]
fn hybrid_kem_roundtrip_and_context_binding() {
    let kp = HybridKemKeypair::generate().unwrap();
    let pk = kp.public_key();
    let (ct, ss_enc) = hybrid_kem_encapsulate(b"ctx-a", &pk).unwrap();
    let ss_dec = kp.decapsulate(b"ctx-a", &ct).unwrap();
    assert_eq!(&*ss_enc, &*ss_dec);

    // Different binding context must yield a distinct shared secret
    let ss_wrong_ctx = kp.decapsulate(b"ctx-b", &ct).unwrap();
    assert_ne!(&*ss_enc, &*ss_wrong_ctx);

    // All-zero X25519 key must be rejected
    let mut bad_pk = pk.clone();
    bad_pk.x25519_pk.fill(0);
    let err = hybrid_kem_encapsulate(b"ctx-a", &bad_pk).unwrap_err();
    assert_eq!(err.code, PqcErrorCode::InvalidKey);
}

#[test]
fn full_pqc_session_handshake_split_frames_and_security_rejections() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_accepted_manifest_seq_cache_for_tests();
    let tmp = TempDir::new().unwrap();
    let pqc_dir = tmp.path().join("pqc");
    #[cfg(unix)]
    {
        std::fs::create_dir_all(&pqc_dir).unwrap();
        std::fs::set_permissions(&pqc_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();
    let floor_file = pqc_dir.join("floor.json");

    let manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 5,
            issued_at_ms: 1_735_000_000_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(5),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();

    let mut server = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(5),
        Some(vec![client_kp.verifying_key()]),
        Some(manifest),
    );
    let mut client = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: Some(root_kp.verifying_key()),
            client_auth_kp: Some(client_kp.clone()),
            floor_file_path: Some(floor_file.clone()),
        },
        None,
    )
    .unwrap();

    let hello = client.start_handshake().unwrap();
    let server_hello = server
        .handle_handshake_object(&serde_json::to_value(&hello).unwrap())
        .unwrap()
        .expect("server must emit ServerHello");
    let finish = client.process_server_hello(&server_hello).unwrap();
    assert!(client.is_authenticated());
    let done = server
        .handle_handshake_object(&serde_json::to_value(&finish).unwrap())
        .unwrap();
    assert!(done.is_none());
    assert!(server.is_authenticated());

    // Split into full-duplex readers/writers and exchange directional encrypted frames
    let (mut srv_rx, mut srv_tx) = server.into_split_authenticated().unwrap();
    let (mut cli_rx, mut cli_tx) = client.into_split_authenticated().unwrap();

    let c2s_line = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 1, "action": "hostPing" }))
        .unwrap();
    let c2s_val: Value = serde_json::from_slice(&c2s_line).unwrap();
    // Feeding c2s frame to client's s2c reader must fail due to directional key/AAD separation
    let wrong_dir = cli_rx.decrypt_incoming_frame(&c2s_val).unwrap_err();
    assert_eq!(wrong_dir.code, PqcErrorCode::DecryptFailed);

    let decoded_req = srv_rx.decrypt_incoming_frame(&c2s_val).unwrap();
    assert_eq!(
        decoded_req.get("action").and_then(Value::as_str),
        Some("hostPing")
    );

    // Replay of seq=1 on server must be rejected as sequence_mismatch (expected 2)
    let replay_err = srv_rx.decrypt_incoming_frame(&c2s_val).unwrap_err();
    assert_eq!(replay_err.code, PqcErrorCode::SequenceMismatch);

    let s2c_line = srv_tx
        .encrypt_outgoing_frame_line(
            &json!({ "id": 1, "success": true, "result": { "pong": true } }),
        )
        .unwrap();
    let s2c_val: Value = serde_json::from_slice(&s2c_line).unwrap();
    let decoded_resp = cli_rx.decrypt_incoming_frame(&s2c_val).unwrap();
    assert_eq!(
        decoded_resp.get("success").and_then(Value::as_bool),
        Some(true)
    );

    // Rollback detection via process-wide cache: policy_seq=4 < high-water 5 must fail!
    let older_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 4,
            issued_at_ms: 1_735_000_000_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(4),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();
    let mut srv_old = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(4),
        None,
        Some(older_manifest),
    );
    let mut cli_old = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: Some(root_kp.verifying_key()),
            client_auth_kp: Some(client_kp),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let h2 = cli_old.start_handshake().unwrap();
    let sh2 = srv_old
        .handle_handshake_object(&serde_json::to_value(&h2).unwrap())
        .unwrap()
        .unwrap();
    let rollback_err = cli_old.process_server_hello(&sh2).unwrap_err();
    assert_eq!(rollback_err.code, PqcErrorCode::DowngradeRejected);
    reset_accepted_manifest_seq_cache_for_tests();
}

#[test]
fn unauthorized_client_key_empty_allowlist_and_closed_after_bad_finish() {
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let allowed_client = HybridSigningKeypair::generate().unwrap();
    let rogue_client = HybridSigningKeypair::generate().unwrap();

    // Empty allowlist (Some(vec![])) must fail closed, never allow-all.
    let mut empty_pin_srv =
        PqcIpcServerSession::new(server_kp.clone(), cnsa2_strict_floor(1), Some(vec![]), None);
    let mut allowed_cli = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(allowed_client.clone()),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let h_allowed = allowed_cli.start_handshake().unwrap();
    let deny_empty = empty_pin_srv
        .handle_handshake_object(&serde_json::to_value(&h_allowed).unwrap())
        .unwrap_err();
    assert_eq!(deny_empty.code, PqcErrorCode::SignatureInvalid);

    let mut server = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(1),
        Some(vec![allowed_client.verifying_key()]),
        None,
    );
    let mut rogue = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(rogue_client),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let rogue_hello = rogue.start_handshake().unwrap();
    let err = server
        .handle_handshake_object(&serde_json::to_value(&rogue_hello).unwrap())
        .unwrap_err();
    assert_eq!(err.code, PqcErrorCode::SignatureInvalid);

    // Failed ClientFinish must transition server permanently to Closed (not retryable).
    let mut cli_good = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(allowed_client.clone()),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let h_good = cli_good.start_handshake().unwrap();
    let sh_good = server
        .handle_handshake_object(&serde_json::to_value(&h_good).unwrap())
        .unwrap()
        .unwrap();
    let mut fin_bad = cli_good.process_server_hello(&sh_good).unwrap();
    fin_bad.confirmation_mac[0] ^= 0xFF;
    let bad_fin_err = server
        .handle_handshake_object(&serde_json::to_value(&fin_bad).unwrap())
        .unwrap_err();
    assert_eq!(bad_fin_err.code, PqcErrorCode::SignatureInvalid);
    let retry_err = server
        .handle_handshake_object(&serde_json::to_value(&fin_bad).unwrap())
        .unwrap_err();
    assert!(retry_err.message.contains("closed"));

    // Client without any pinned root OR pinned server VK must reject strict handshake
    let mut unpinned_client = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: None,
            pinned_root_vk: None,
            client_auth_kp: Some(allowed_client),
            floor_file_path: None,
        },
        None,
    )
    .unwrap();
    let mut open_server = PqcIpcServerSession::new(server_kp, cnsa2_strict_floor(1), None, None);
    let h = unpinned_client.start_handshake().unwrap();
    let sh = open_server
        .handle_handshake_object(&serde_json::to_value(&h).unwrap())
        .unwrap()
        .unwrap();
    let pin_err = unpinned_client.process_server_hello(&sh).unwrap_err();
    assert_eq!(pin_err.code, PqcErrorCode::DowngradeRejected);
}

#[test]
fn sequence_gap_and_invalid_server_sig_never_ratchet_floor() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let floor_file = tmp.path().join("policy-floor.json");
    let _env = PqcEnvReset::clear_and_set(&[]);

    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let rogue_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();

    // Construct a forged ServerHello with a high policy_seq manifest but wrong server_signature
    let high_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 99,
            issued_at_ms: 99_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(99),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();
    let mut bad_srv =
        PqcIpcServerSession::new(rogue_kp, cnsa2_strict_floor(1), None, Some(high_manifest));
    let mut forged_cli = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: Some(root_kp.verifying_key()),
            client_auth_kp: Some(client_kp.clone()),
            floor_file_path: Some(floor_file.clone()),
        },
        None,
    )
    .unwrap();
    let h_forged = forged_cli.start_handshake().unwrap();
    let sh_rogue = bad_srv
        .handle_handshake_object(&serde_json::to_value(&h_forged).unwrap())
        .unwrap()
        .unwrap();
    // Spoof server_auth_vk to server_kp so pinned check passes while server_signature stays rogue's
    let mut sh_spoofed = sh_rogue;
    sh_spoofed["server_auth_vk"] = serde_json::to_value(server_kp.verifying_key()).unwrap();
    let sig_err = forged_cli.process_server_hello(&sh_spoofed).unwrap_err();
    assert_eq!(sig_err.code, PqcErrorCode::SignatureInvalid);
    assert!(
        !floor_file.exists(),
        "floor file must NOT be ratcheted by an unverified ServerHello signature"
    );

    // Valid seq=1 manifest must STILL succeed afterward (ACCEPTED_MANIFEST_SEQ not poisoned)
    let m1 = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 1,
            issued_at_ms: 1_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();
    let mut srv =
        PqcIpcServerSession::new(server_kp.clone(), cnsa2_strict_floor(1), None, Some(m1));
    let mut cli = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: Some(root_kp.verifying_key()),
            client_auth_kp: Some(client_kp),
            floor_file_path: Some(floor_file),
        },
        None,
    )
    .unwrap();
    let h = cli.start_handshake().unwrap();
    let sh = srv
        .handle_handshake_object(&serde_json::to_value(&h).unwrap())
        .unwrap()
        .unwrap();
    let fin = cli.process_server_hello(&sh).unwrap();
    srv.handle_handshake_object(&serde_json::to_value(&fin).unwrap())
        .unwrap();
    let (mut cli_rx, mut cli_tx) = cli.into_split_authenticated().unwrap();
    let (mut srv_rx, mut srv_tx) = srv.into_split_authenticated().unwrap();

    // Non-replay forward sequence gap (expect 1, send seq=2) & s2c replay
    let f1 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 1 }))
        .unwrap();
    let f2 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 2 }))
        .unwrap();
    let f2_val: Value = serde_json::from_slice(&f2).unwrap();
    let gap_err = srv_rx.decrypt_incoming_frame(&f2_val).unwrap_err();
    assert_eq!(gap_err.code, PqcErrorCode::SequenceMismatch);
    let f1_val: Value = serde_json::from_slice(&f1).unwrap();
    assert_eq!(
        srv_rx.decrypt_incoming_frame(&f1_val).unwrap()["id"],
        json!(1)
    );

    let sf1_line = srv_tx
        .encrypt_outgoing_frame_line(&json!({ "ok": true }))
        .unwrap();
    let sf1_val: Value = serde_json::from_slice(&sf1_line).unwrap();
    assert_eq!(
        cli_rx.decrypt_incoming_frame(&sf1_val).unwrap()["ok"],
        json!(true)
    );
    let s2c_replay = cli_rx.decrypt_incoming_frame(&sf1_val).unwrap_err();
    assert_eq!(s2c_replay.code, PqcErrorCode::SequenceMismatch);
}

#[test]
fn client_config_rejects_downgrade_manifest_without_policy_env_and_handles_concurrent_init() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let downgrade_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 1,
            issued_at_ms: 1_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::CompatibilityLocalUnix,
            floor: cnsa2_strict_floor(1),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();
    let manifest_path = tmp.path().join("downgrade-manifest.json");
    let root_hex_path = tmp.path().join("root-vk.hex");
    store::write_private_file_atomic(
        &manifest_path,
        serde_json::to_string_pretty(&downgrade_manifest)
            .unwrap()
            .as_bytes(),
    )
    .unwrap();
    store::write_private_file_atomic(&root_hex_path, root_kp.verifying_key().to_hex().as_bytes())
        .unwrap();

    let empty_dir = tmp.path().join("empty-pqc");
    store::ensure_private_dir(&empty_dir).unwrap();
    {
        let root_hex = root_kp.verifying_key().to_hex();
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_PQC_DIR", empty_dir.to_str().unwrap()),
            (
                "CHROME_CONTROLLER_POLICY_MANIFEST",
                manifest_path.to_str().unwrap(),
            ),
            ("CHROME_CONTROLLER_ROOT_VK", &root_hex),
            ("CHROME_CONTROLLER_MIN_POLICY_SEQ", "1"),
        ]);
        // Even with CHROME_CONTROLLER_IPC_POLICY unset, client must reject downgrade manifest
        let err = load_pqc_client_config(Some(&empty_dir)).unwrap_err();
        assert_eq!(err.code, PqcErrorCode::DowngradeRejected);
    }

    // Concurrent store provisioning must yield identical root keys without clobbering
    let conc_dir = tmp.path().join("conc-pqc");
    let p1 = conc_dir.clone();
    let p2 = conc_dir.clone();
    let t1 = std::thread::spawn(move || ensure_provisioned_pqc_store(Some(&p1)).unwrap());
    let t2 = std::thread::spawn(move || ensure_provisioned_pqc_store(Some(&p2)).unwrap());
    let s1 = t1.join().unwrap();
    let s2 = t2.join().unwrap();
    assert!(s1.root_vk.constant_time_eq(&s2.root_vk));
    assert_ne!(s1.created, s2.created);

    // Persisted policy-floor.json across calls blocks compatibility-local-unix fallback
    {
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_PQC_DIR", conc_dir.to_str().unwrap()),
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
        ]);
        assert_eq!(
            load_pqc_client_config(Some(&conc_dir)).unwrap_err().code,
            PqcErrorCode::DowngradeRejected
        );
        assert_eq!(
            load_pqc_server_config(Some(&conc_dir), false)
                .unwrap_err()
                .code,
            PqcErrorCode::DowngradeRejected
        );
    }

    // Incomplete/partial store refuses to overwrite existing key
    let partial_dir = tmp.path().join("partial-pqc");
    store::ensure_private_dir(&partial_dir).unwrap();
    fs::write(partial_dir.join("root-vk.hex"), "00\n").unwrap();
    assert_eq!(
        ensure_provisioned_pqc_store(Some(&partial_dir))
            .unwrap_err()
            .code,
        PqcErrorCode::PolicyViolation
    );
}

#[test]
fn store_provisioning_permissions_symlinks_and_client_authorization() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = PqcEnvReset::clear_and_set(&[]);
    let tmp = TempDir::new().unwrap();
    let pqc_dir = tmp.path().join("pqc-store");

    let created = ensure_provisioned_pqc_store(Some(&pqc_dir)).unwrap();
    assert!(created.created);
    let loaded = ensure_provisioned_pqc_store(Some(&pqc_dir)).unwrap();
    assert!(!loaded.created);
    assert!(loaded.root_vk.constant_time_eq(&created.root_vk));

    // Authorize an extra client verifying key and confirm load_pqc_server_config picks it up
    let extra_client = HybridSigningKeypair::generate().unwrap();
    authorize_client_verifying_key(&pqc_dir, &extra_client.verifying_key()).unwrap();
    let srv_cfg = load_pqc_server_config(Some(&pqc_dir), false).unwrap();
    assert_eq!(srv_cfg.policy, IpcTransportPolicy::Cnsa2Strict);
    let pinned = srv_cfg
        .pinned_client_vks
        .expect("authorized clients loaded");
    assert_eq!(pinned.len(), 1);
    assert!(pinned[0].constant_time_eq(&extra_client.verifying_key()));

    // Loose permissions on private key file must be rejected
    #[cfg(unix)]
    {
        let auth_file = pqc_dir.join("authorized-clients.json");
        fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_pqc_server_config(Some(&pqc_dir), false).unwrap_err();
        assert_eq!(err.code, PqcErrorCode::PolicyViolation);
        fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked key file must be refused
        let target = pqc_dir.join("real-target.json");
        fs::write(&target, "{}").unwrap();
        let sym = pqc_dir.join("sym-key.json");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        let sym_err = read_bounded_private_file(&sym, 1024, false).unwrap_err();
        assert_eq!(sym_err.code, PqcErrorCode::PolicyViolation);
    }
}
