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
    let hkdf_salt = v["hkdfSalt"].as_str().unwrap().as_bytes();
    let hkdf_ikm = v["hkdfIkm"].as_str().unwrap().as_bytes();
    let hkdf_info = v["hkdfInfo"].as_str().unwrap().as_bytes();
    let hkdf_non_empty = hkdf_sha384(hkdf_salt, hkdf_ikm, hkdf_info, 32).unwrap();
    assert_eq!(
        encode_hex(&hkdf_non_empty),
        v["hkdfNonEmpty"].as_str().unwrap()
    );
    let hkdf_empty = hkdf_sha384(&[], hkdf_ikm, hkdf_info, 48).unwrap();
    assert_eq!(
        encode_hex(&hkdf_empty),
        v["hkdfEmptySalt"].as_str().unwrap()
    );

    // HMAC-SHA384
    let hmac_key = v["hmacKey"].as_str().unwrap().as_bytes();
    let hmac_mac = hmac_sha384(hmac_key, msg).unwrap();
    assert_eq!(encode_hex(&*hmac_mac), v["hmacVec"].as_str().unwrap());
    hmac_sha384_verify(hmac_key, msg, &*hmac_mac).unwrap();
    let err = hmac_sha384_verify(hmac_key, b"tampered", &*hmac_mac).unwrap_err();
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
    let (cli_rx, mut cli_tx) = client.into_split_authenticated().unwrap();

    let mut cli_rx = cli_rx;
    let c2s_line = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 1, "action": "hostPing" }))
        .unwrap();
    let c2s_val: Value = serde_json::from_slice(&c2s_line).unwrap();

    let decoded_req = srv_rx.decrypt_incoming_frame(&c2s_val).unwrap();
    assert_eq!(
        decoded_req.get("action").and_then(Value::as_str),
        Some("hostPing")
    );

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

    // Feeding a seq=2 c2s frame to client's s2c reader (expecting seq=2) must fail due to
    // directional key/AAD separation and permanently close & zeroize the reader.
    let c2s_line_2 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 2, "action": "hostPing" }))
        .unwrap();
    let c2s_val_2: Value = serde_json::from_slice(&c2s_line_2).unwrap();
    let wrong_dir = cli_rx.decrypt_incoming_frame(&c2s_val_2).unwrap_err();
    assert_eq!(wrong_dir.code, PqcErrorCode::DecryptFailed);
    let closed_cli_err = cli_rx.decrypt_incoming_frame(&s2c_val).unwrap_err();
    assert_eq!(closed_cli_err.code, PqcErrorCode::PolicyViolation);
    assert!(closed_cli_err.message.contains("closed"));

    // Replay of seq=1 on server must be rejected as sequence_mismatch (expected 2)
    // and permanently close & zeroize the reader.
    let replay_err = srv_rx.decrypt_incoming_frame(&c2s_val).unwrap_err();
    assert_eq!(replay_err.code, PqcErrorCode::SequenceMismatch);
    let closed_srv_err = srv_rx.decrypt_incoming_frame(&c2s_val).unwrap_err();
    assert_eq!(closed_srv_err.code, PqcErrorCode::PolicyViolation);
    assert!(closed_srv_err.message.contains("closed"));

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
    // Any error permanently closes the server session (not reusable).
    let closed_after_rogue = server
        .handle_handshake_object(&serde_json::to_value(&rogue_hello).unwrap())
        .unwrap_err();
    assert!(closed_after_rogue.message.contains("closed"));

    // Fresh server session: failed ClientFinish must also transition permanently to Closed.
    let mut server = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(1),
        Some(vec![allowed_client.verifying_key()]),
        None,
    );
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

    // Non-replay forward sequence gap (expect 1, send seq=2) & s2c replay (each closes reader)
    let f1 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 1 }))
        .unwrap();
    let f2 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 2 }))
        .unwrap();
    let f1_val: Value = serde_json::from_slice(&f1).unwrap();
    let f2_val: Value = serde_json::from_slice(&f2).unwrap();
    assert_eq!(
        srv_rx.decrypt_incoming_frame(&f1_val).unwrap()["id"],
        json!(1)
    );
    // Skip ahead by sending another frame (seq=3) while expecting seq=2 -> SequenceMismatch & closed.
    let f3 = cli_tx
        .encrypt_outgoing_frame_line(&json!({ "id": 3 }))
        .unwrap();
    let f3_val: Value = serde_json::from_slice(&f3).unwrap();
    let gap_err = srv_rx.decrypt_incoming_frame(&f3_val).unwrap_err();
    assert_eq!(gap_err.code, PqcErrorCode::SequenceMismatch);
    let after_gap = srv_rx.decrypt_incoming_frame(&f2_val).unwrap_err();
    assert_eq!(after_gap.code, PqcErrorCode::PolicyViolation);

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
    let after_replay = cli_rx.decrypt_incoming_frame(&sf1_val).unwrap_err();
    assert_eq!(after_replay.code, PqcErrorCode::PolicyViolation);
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
    assert_eq!(pinned.len(), 2);
    assert!(pinned
        .iter()
        .any(|vk| vk.constant_time_eq(&created.client_auth_vk)));
    assert!(pinned
        .iter()
        .any(|vk| vk.constant_time_eq(&extra_client.verifying_key())));
    // Re-authorizing the local client key is deduplicated.
    authorize_client_verifying_key(&pqc_dir, &created.client_auth_vk).unwrap();
    let srv_cfg_dedup = load_pqc_server_config(Some(&pqc_dir), false).unwrap();
    assert_eq!(srv_cfg_dedup.pinned_client_vks.unwrap().len(), 2);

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

#[test]
fn regression_manifest_bounds_self_consistency_and_seq_cap() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let empty_dir = tmp.path().join("empty");
    store::ensure_private_dir(&empty_dir).unwrap();

    // AntiDowngradeFloor::validate_monotonic_floor rejects min_protocol_version 0 and > CURRENT
    let base = cnsa2_strict_floor(1);
    let mut future_floor = base.clone();
    future_floor.min_protocol_version = CURRENT_PROTOCOL_VERSION + 1;
    assert_eq!(
        base.validate_monotonic_floor(&future_floor)
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );
    let mut zero_floor = base.clone();
    zero_floor.min_protocol_version = 0;
    assert_eq!(
        base.validate_monotonic_floor(&zero_floor).unwrap_err().code,
        PqcErrorCode::DowngradeRejected
    );

    // PersistedPolicyFloor::from_value rejects min_protocol_version 0 and > CURRENT
    assert!(PersistedPolicyFloor::from_value(&json!({
        "min_protocol_version": 0,
        "min_policy_seq": 1,
        "ipc_policy": "cnsa2_strict"
    }))
    .is_err());
    assert!(PersistedPolicyFloor::from_value(&json!({
        "min_protocol_version": CURRENT_PROTOCOL_VERSION + 1,
        "min_policy_seq": 1,
        "ipc_policy": "cnsa2_strict"
    }))
    .is_err());

    // SignedPolicyManifest::verify rejects inconsistent embedded floor (seq > body.policy_seq,
    // min_protocol_version > body.protocol_version, or disallowed suite)
    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let bad_seq_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 2,
            issued_at_ms: 1_000,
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
    assert_eq!(
        bad_seq_manifest
            .verify(&cnsa2_strict_floor(1), &root_kp.verifying_key(), 1)
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );

    let mut bad_ver_floor = cnsa2_strict_floor(1);
    bad_ver_floor.min_protocol_version = CURRENT_PROTOCOL_VERSION + 1;
    let bad_ver_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 2,
            issued_at_ms: 1_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: bad_ver_floor,
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();
    assert_eq!(
        bad_ver_manifest
            .verify(&cnsa2_strict_floor(1), &root_kp.verifying_key(), 1)
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );

    // CHROME_CONTROLLER_MIN_POLICY_SEQ > MAX_JS_SAFE_INT rejected uniformly in client, server, ratchet
    let over_safe = "9007199254740992";
    {
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_PQC_DIR", empty_dir.to_str().unwrap()),
            ("CHROME_CONTROLLER_MIN_POLICY_SEQ", over_safe),
        ]);
        assert!(load_pqc_client_config(Some(&empty_dir)).is_err());
        assert!(load_pqc_server_config(Some(&empty_dir), false).is_err());
    }
    let floor_file = empty_dir.join("policy-floor.json");
    assert!(store::ratchet_persisted_floor(
        &floor_file,
        &PersistedPolicyFloor {
            min_protocol_version: CURRENT_PROTOCOL_VERSION,
            min_policy_seq: 9_007_199_254_740_992,
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
        },
    )
    .is_err());
    assert!(store::ratchet_persisted_floor(
        &floor_file,
        &PersistedPolicyFloor {
            min_protocol_version: CURRENT_PROTOCOL_VERSION + 1,
            min_policy_seq: 1,
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
        },
    )
    .is_err());
}

#[test]
fn regression_decapsulate_failure_never_ratchets_floor_or_seq_cache() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_accepted_manifest_seq_cache_for_tests();
    let _env = PqcEnvReset::clear_and_set(&[]);
    let tmp = TempDir::new().unwrap();
    let floor_file = tmp.path().join("policy-floor.json");

    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();

    // Non-zero low-order X25519 point: passes from_value all-zero check, yields all-zero DH secret in decapsulate().
    let low_order_x25519: Vec<u8> = vec![
        0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f, 0xc4,
        0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16, 0x5f, 0x49,
        0xb8, 0x00,
    ];
    let high_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 42,
            issued_at_ms: 42_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(42),
            operational_signer: server_kp.verifying_key(),
            slh_dsa_root: root_kp.verifying_key(),
            pinned_peer_auth_pk: Some(server_kp.verifying_key()),
        },
        &server_kp,
        &root_kp,
    )
    .unwrap();

    let mut cli = PqcIpcClientSession::new(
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
    let hello = cli.start_handshake().unwrap();

    // Build a validly signed ServerHello carrying the low-order X25519 point so signature passes
    // and only decapsulate() fails.
    let mut srv_tmp = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(42),
        None,
        Some(high_manifest.clone()),
    );
    let orig_sh: IpcServerHello = serde_json::from_value(
        srv_tmp
            .handle_handshake_object(&serde_json::to_value(&hello).unwrap())
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let mut forged_ct = orig_sh.kem_ciphertext.clone();
    forged_ct.x25519_ephemeral_pk = low_order_x25519;
    let mut h = CanonicalSha384Hasher::new(b"secure-clipboard-mcp/ipc-pqc-handshake/v1");
    h.push_u32(orig_sh.protocol_version);
    h.push_u8(suite_id_byte(&orig_sh.selected_suite));
    h.push_u8(aead_id_byte(&orig_sh.aead));
    h.push_u8(hash_id_byte(&orig_sh.hash));
    h.push_u32(hello.protocol_version);
    h.push_u32(hello.min_protocol_version);
    h.push_u8(suite_id_byte(&hello.required_suite));
    h.push_u8(aead_id_byte(&hello.aead));
    h.push_u8(hash_id_byte(&hello.hash));
    h.push_bytes(&hello.client_nonce);
    hello.client_auth_vk.push_canonical(&mut h);
    hello.client_eph_kem_pk.push_canonical(&mut h);
    h.push_bytes(&orig_sh.server_nonce);
    orig_sh.server_auth_vk.push_canonical(&mut h);
    forged_ct.push_canonical(&mut h);
    h.push_u8(1);
    high_manifest.push_canonical(&mut h);
    let transcript = h.finalize();
    let sig = server_kp
        .sign(b"secure-clipboard-mcp/ipc-pqc-handshake/v1", &transcript)
        .unwrap();
    let bad_sh = IpcServerHello {
        kem_ciphertext: forged_ct,
        server_signature: sig,
        ..orig_sh
    };
    let dec_err = cli
        .process_server_hello(&serde_json::to_value(&bad_sh).unwrap())
        .unwrap_err();
    assert_eq!(dec_err.code, PqcErrorCode::InvalidKey);
    assert!(
        !floor_file.exists(),
        "policy-floor.json must not be ratcheted when decapsulate() fails"
    );
    // Client session must be closed after failure
    let closed_err = cli
        .process_server_hello(&serde_json::to_value(&bad_sh).unwrap())
        .unwrap_err();
    assert_eq!(closed_err.code, PqcErrorCode::PolicyViolation);

    // A valid seq=1 manifest must still succeed because ACCEPTED_MANIFEST_SEQ was not poisoned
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
    let mut good_srv =
        PqcIpcServerSession::new(server_kp.clone(), cnsa2_strict_floor(1), None, Some(m1));
    let mut good_cli = PqcIpcClientSession::new(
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
    let gh = good_cli.start_handshake().unwrap();
    let gsh = good_srv
        .handle_handshake_object(&serde_json::to_value(&gh).unwrap())
        .unwrap()
        .unwrap();
    good_cli.process_server_hello(&gsh).unwrap();
}

#[test]
fn regression_dangling_symlinks_downgrade_guards_store_verify_and_read_only_status() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = PqcEnvReset::clear_and_set(&[]);
    let tmp = TempDir::new().unwrap();

    // 1. Newly provisioned store writes client-auth-vk.json, leaves authorized-clients.json unseeded,
    //    and does not leave SLH-DSA root-key.json online.
    let fresh_dir = tmp.path().join("fresh");
    let created = ensure_provisioned_pqc_store(Some(&fresh_dir)).unwrap();
    assert!(fresh_dir.join("client-auth-vk.json").exists());
    assert!(!fresh_dir.join("authorized-clients.json").exists());
    assert!(!fresh_dir.join("root-key.json").exists());
    assert!(created.created);

    // 2. Existing-store verification detects manifest pinned_peer_auth_pk mismatch and floor rollback
    let bad_floor = PersistedPolicyFloor {
        min_protocol_version: CURRENT_PROTOCOL_VERSION,
        min_policy_seq: 99,
        ipc_policy: IpcTransportPolicy::Cnsa2Strict,
    };
    store::write_private_file_atomic(
        &fresh_dir.join("policy-floor.json"),
        serde_json::to_string_pretty(&bad_floor).unwrap().as_bytes(),
    )
    .unwrap();
    assert_eq!(
        ensure_provisioned_pqc_store(Some(&fresh_dir))
            .unwrap_err()
            .code,
        PqcErrorCode::DowngradeRejected
    );

    // Partial dir containing only server-auth-vk.json / policy-floor.json / authorized-clients.json fails closed
    for stray in [
        "server-auth-vk.json",
        "policy-floor.json",
        "authorized-clients.json",
        "client-auth-vk.json",
        "root-key.json",
    ] {
        let p = tmp.path().join(format!("partial-{stray}"));
        store::ensure_private_dir(&p).unwrap();
        store::write_private_file_atomic(&p.join(stray), b"{}\n").unwrap();
        assert_eq!(
            ensure_provisioned_pqc_store(Some(&p)).unwrap_err().code,
            PqcErrorCode::PolicyViolation,
            "partial store with {stray} must fail closed"
        );
    }

    // 3. Dangling symlink at authorized-clients.json must fail closed (never silently disable pinning)
    #[cfg(unix)]
    {
        let sym_store = tmp.path().join("sym-auth-store");
        ensure_provisioned_pqc_store(Some(&sym_store)).unwrap();
        std::os::unix::fs::symlink(
            sym_store.join("does-not-exist.json"),
            sym_store.join("authorized-clients.json"),
        )
        .unwrap();
        assert_eq!(
            load_pqc_server_config(Some(&sym_store), false)
                .unwrap_err()
                .code,
            PqcErrorCode::PolicyViolation
        );
        // Symlinked lock path fails fast (< 1s) instead of spinning 15s
        let sym_lock_store = tmp.path().join("sym-lock-store");
        store::ensure_private_dir(&sym_lock_store).unwrap();
        std::os::unix::fs::symlink(
            sym_lock_store.join("missing"),
            sym_lock_store.join(".provision.lock"),
        )
        .unwrap();
        let t0 = std::time::Instant::now();
        assert!(ensure_provisioned_pqc_store(Some(&sym_lock_store)).is_err());
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "symlinked lock path spun too long: {:?}",
            t0.elapsed()
        );
        // ensure_private_dir refuses symlinked dir without chmod'ing target
        let target_dir = tmp.path().join("target-dir");
        fs::create_dir(&target_dir).unwrap();
        fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        std::os::unix::fs::symlink(&target_dir, &sym_dir).unwrap();
        assert!(store::ensure_private_dir(&sym_dir).is_err());
        assert_eq!(
            fs::metadata(&target_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    // 4. Symmetric compatibility-local-unix downgrade guards for all env vars and store files
    let empty_dir = tmp.path().join("empty-dg");
    store::ensure_private_dir(&empty_dir).unwrap();
    for (k, v) in [
        ("CHROME_CONTROLLER_SERVER_KEY_FILE", "/tmp/some-srv.json"),
        ("CHROME_CONTROLLER_PINNED_CLIENT_VKS", "[]"),
        ("CHROME_CONTROLLER_PEER_AUTH_VK", "{}"),
        ("CHROME_CONTROLLER_CLIENT_KEY_FILE", "/tmp/some-cli.json"),
    ] {
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
            ("CHROME_CONTROLLER_PQC_DIR", empty_dir.to_str().unwrap()),
            (k, v),
        ]);
        assert!(
            load_pqc_client_config(Some(&empty_dir)).is_err(),
            "client must reject compatibility-local-unix when {k} is set"
        );
        assert!(
            load_pqc_server_config(Some(&empty_dir), false).is_err(),
            "server must reject compatibility-local-unix when {k} is set"
        );
    }
    for fname in [
        "root-key.json",
        "server-auth-vk.json",
        "client-auth-vk.json",
        "authorized-clients.json",
    ] {
        let d = tmp.path().join(format!("dg-{fname}"));
        store::ensure_private_dir(&d).unwrap();
        store::write_private_file_atomic(&d.join(fname), b"{}\n").unwrap();
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_IPC_POLICY", "compatibility-local-unix"),
            ("CHROME_CONTROLLER_PQC_DIR", d.to_str().unwrap()),
        ]);
        assert!(
            load_pqc_client_config(Some(&d)).is_err(),
            "client must reject compatibility-local-unix when {fname} exists"
        );
        assert!(
            load_pqc_server_config(Some(&d), false).is_err(),
            "server must reject compatibility-local-unix when {fname} exists"
        );
    }

    // 5. Read-only pqc-setup status never writes policy-floor.json, locks, or key files
    let ro_dir = tmp.path().join("ro-status-dir");
    store::ensure_private_dir(&ro_dir).unwrap();
    {
        let _env = PqcEnvReset::clear_and_set(&[
            ("CHROME_CONTROLLER_PQC_DIR", ro_dir.to_str().unwrap()),
            (
                "CHROME_CONTROLLER_POLICY_FLOOR_FILE",
                ro_dir.join("policy-floor.json").to_str().unwrap(),
            ),
        ]);
        assert_eq!(
            crate::pqc_cli::run_pqc_cli(&[
                "status".into(),
                "--pqc-dir".into(),
                ro_dir.to_str().unwrap().into(),
            ]),
            0
        );
    }
    assert!(
        fs::read_dir(&ro_dir).unwrap().next().is_none(),
        "pqc-setup status must not write any files into empty dir"
    );

    // 6. Existing-store verification rejects manifest with wrong pinned_peer_auth_pk and non-strict policy
    let mismatch_dir = tmp.path().join("mismatch-peer");
    let m_store = ensure_provisioned_pqc_store(Some(&mismatch_dir)).unwrap();
    let root_kp2 = SlhDsaRootKeypair::generate().unwrap();
    let srv_kp2 = HybridSigningKeypair::generate().unwrap();
    let wrong_manifest = SignedPolicyManifest::sign(
        PolicyManifestBody {
            protocol_version: CURRENT_PROTOCOL_VERSION,
            policy_seq: 1,
            issued_at_ms: 1_000,
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            aead: AEAD_PROFILE_AES256_GCM.to_string(),
            hash: HASH_PROFILE_SHA384.to_string(),
            ipc_policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            operational_signer: srv_kp2.verifying_key(),
            slh_dsa_root: root_kp2.verifying_key(),
            pinned_peer_auth_pk: Some(srv_kp2.verifying_key()),
        },
        &srv_kp2,
        &root_kp2,
    )
    .unwrap();
    assert!(!m_store
        .server_auth_vk
        .constant_time_eq(&srv_kp2.verifying_key()));
    store::write_private_file_atomic(
        &mismatch_dir.join("root-vk.hex"),
        format!("{}\n", root_kp2.verifying_key().to_hex()).as_bytes(),
    )
    .unwrap();
    store::write_private_file_atomic(
        &mismatch_dir.join("policy-manifest.json"),
        serde_json::to_string_pretty(&wrong_manifest)
            .unwrap()
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(
        ensure_provisioned_pqc_store(Some(&mismatch_dir))
            .unwrap_err()
            .code,
        PqcErrorCode::SignatureInvalid
    );

    // 7. Locking: empty parent fails cleanly, live flock is never reaped by timeout, and FIFO read fails fast
    #[cfg(unix)]
    {
        assert!(
            store::acquire_private_lock_for_test(
                std::path::Path::new(".bare-test.lock"),
                std::time::Duration::from_millis(50)
            )
            .is_err(),
            "lock path without parent must fail cleanly"
        );
        let lock_dir = tmp.path().join("flock-dir");
        store::ensure_private_dir(&lock_dir).unwrap();
        let lock_path = lock_dir.join(".hold.lock");
        let guard =
            store::acquire_private_lock_for_test(&lock_path, std::time::Duration::from_millis(200))
                .unwrap();
        assert!(
            store::acquire_private_lock_for_test(&lock_path, std::time::Duration::from_millis(120))
                .is_err(),
            "second flock acquisition must time out without reaping live holder"
        );
        drop(guard);
        assert!(
            lock_path.exists(),
            "flock lock file must remain on disk (same inode) after release"
        );
        assert!(store::acquire_private_lock_for_test(
            &lock_path,
            std::time::Duration::from_millis(200)
        )
        .is_ok());

        // FIFO passed to read_bounded_private_file must fail immediately without blocking
        let fifo_path = lock_dir.join("test.fifo");
        let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let t_fifo = std::time::Instant::now();
        assert!(read_bounded_private_file(&fifo_path, 1024, true).is_err());
        assert!(t_fifo.elapsed() < std::time::Duration::from_secs(1));

        // Symlinked pqc-dir causes pqc-setup status to fail closed
        let sym_status_dir = tmp.path().join("sym-status-dir");
        std::os::unix::fs::symlink(&ro_dir, &sym_status_dir).unwrap();
        assert_eq!(
            crate::pqc_cli::run_pqc_cli(&[
                "status".into(),
                "--pqc-dir".into(),
                sym_status_dir.to_str().unwrap().into(),
            ]),
            1
        );
    }
}

#[test]
fn regression_aead_seq_limit_and_frame_close_zeroizes_keys() {
    let server_kp = HybridSigningKeypair::generate().unwrap();
    let client_kp = HybridSigningKeypair::generate().unwrap();
    let mut srv = PqcIpcServerSession::new(
        server_kp.clone(),
        cnsa2_strict_floor(1),
        Some(vec![client_kp.verifying_key()]),
        None,
    );
    let mut cli = PqcIpcClientSession::new(
        PqcClientConfig {
            policy: IpcTransportPolicy::Cnsa2Strict,
            floor: cnsa2_strict_floor(1),
            min_policy_seq: 1,
            pinned_peer_auth_vk: Some(server_kp.verifying_key()),
            pinned_root_vk: None,
            client_auth_kp: Some(client_kp),
            floor_file_path: None,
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
    let (mut srv_rx, _srv_tx) = srv.into_split_authenticated().unwrap();
    let (_cli_rx, mut cli_tx) = cli.into_split_authenticated().unwrap();

    // Frame sequence exceeding u32::MAX must be rejected by validate_frame_seq_and_aad and seal helpers
    let dummy_th = [0x42u8; SHA384_DIGEST_LEN];
    let over_u32 = (u32::MAX as u64) + 1;
    assert!(session::validate_frame_seq_and_aad_for_test(over_u32, over_u32, &dummy_th).is_err());
    assert!(session::validate_frame_seq_and_aad_for_test(
        u32::MAX as u64,
        u32::MAX as u64,
        &dummy_th
    )
    .is_ok());

    // Error on writer/reader permanently closes and zeroizes transcript hash + keys
    let non_obj_err = cli_tx.encrypt_outgoing_frame_line(&json!(["not-an-object"]));
    assert!(non_obj_err.is_err());
    assert!(is_all_zero_bytes(cli_tx.transcript_hash()));
    assert!(cli_tx
        .encrypt_outgoing_frame_line(&json!({ "ok": true }))
        .is_err());

    assert!(srv_rx.decrypt_incoming_frame_bytes(b"not-json").is_err());
    assert!(is_all_zero_bytes(srv_rx.transcript_hash()));
    assert!(srv_rx.decrypt_incoming_frame_bytes(b"{}").is_err());

    // Zero seq error message must reflect the JS safe integer check range (not MAX_AEAD_FRAME_SEQ)
    let zero_err = session::validate_frame_seq_and_aad_for_test(0, 1, &dummy_th).unwrap_err();
    assert_eq!(zero_err.code, PqcErrorCode::Serialization);
    assert!(
        zero_err.message.contains("9007199254740991"),
        "expected MAX_JS_SAFE_INT in range message, got: {}",
        zero_err.message
    );
}

#[test]
fn regression_write_private_file_atomic_rejects_bare_filename_and_legacy_store_loads() {
    let _guard = PQC_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = PqcEnvReset::clear_and_set(&[]);

    // Bare filename has no parent directory; must fail cleanly without chmod'ing cwd
    let cwd_tmp = TempDir::new().unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    struct RestoreCwd(std::path::PathBuf);
    impl Drop for RestoreCwd {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _restore_cwd = RestoreCwd(prev_cwd);
    std::env::set_current_dir(cwd_tmp.path()).unwrap();

    let bare_err =
        store::write_private_file_atomic(std::path::Path::new("bare-pqc-test.json"), b"{}\n")
            .unwrap_err();
    assert_eq!(bare_err.code, PqcErrorCode::PolicyViolation);
    assert!(
        bare_err.message.contains("no parent directory"),
        "unexpected error: {}",
        bare_err.message
    );
    assert!(!std::path::Path::new("bare-pqc-test.json").exists());
    drop(_restore_cwd);

    // Existing legacy-style store with root-key.json present and client-auth-vk.json absent
    // must still pass ensure_provisioned_pqc_store, load_pqc_server_config, and authorize_client_verifying_key.
    let tmp = TempDir::new().unwrap();
    let legacy_dir = tmp.path().join("legacy");
    let created = ensure_provisioned_pqc_store(Some(&legacy_dir)).unwrap();
    fs::remove_file(legacy_dir.join("client-auth-vk.json")).unwrap();
    let root_kp = SlhDsaRootKeypair::generate().unwrap();
    store::write_private_file_atomic(
        &legacy_dir.join("root-key.json"),
        serde_json::to_vec(&json!({ "present": true }))
            .unwrap()
            .as_slice(),
    )
    .unwrap();
    let _ = root_kp;

    let loaded = ensure_provisioned_pqc_store(Some(&legacy_dir)).unwrap();
    assert!(!loaded.created);
    assert!(loaded
        .server_auth_vk
        .constant_time_eq(&created.server_auth_vk));
    assert!(loaded
        .client_auth_vk
        .constant_time_eq(&created.client_auth_vk));

    let srv_cfg = load_pqc_server_config(Some(&legacy_dir), true).unwrap();
    assert_eq!(srv_cfg.policy, IpcTransportPolicy::Cnsa2Strict);

    let extra_client = HybridSigningKeypair::generate().unwrap().verifying_key();
    authorize_client_verifying_key(&legacy_dir, &extra_client).unwrap();
    let srv_cfg_after = load_pqc_server_config(Some(&legacy_dir), false).unwrap();
    let pinned = srv_cfg_after.pinned_client_vks.unwrap();
    assert_eq!(pinned.len(), 2);
    assert!(pinned
        .iter()
        .any(|k| k.constant_time_eq(&created.client_auth_vk)));
    assert!(pinned.iter().any(|k| k.constant_time_eq(&extra_client)));
}
