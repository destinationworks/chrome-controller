//! CNSA 2.0 policy floor, dual-signed policy manifests, and anti-downgrade verification.

use super::primitives::{
    aead_id_byte, hash_id_byte, parse_bool_field, parse_safe_u64, slh_dsa_id_byte, suite_id_byte,
    CanonicalSha384Hasher, HybridSignature, HybridSigningKeypair, HybridVerifyingKey,
    SlhDsaRootKeypair, SlhDsaRootSignature, SlhDsaRootVerifyingKey, AEAD_PROFILE_AES256_GCM,
    CRYPTO_SUITE_CNSA2, CURRENT_PROTOCOL_VERSION, HASH_PROFILE_SHA384, MAX_JS_SAFE_INT,
    SHA384_DIGEST_LEN,
};
use crate::error::{PqcError, PqcErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const POLICY_DIGEST_DOMAIN: &[u8] = b"secure-clipboard-mcp/policy-manifest/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcTransportPolicy {
    Cnsa2Strict,
    CompatibilityLocalUnix,
}

impl IpcTransportPolicy {
    pub fn id_byte(self) -> u8 {
        match self {
            Self::Cnsa2Strict => 0x02,
            Self::CompatibilityLocalUnix => 0x01,
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::CompatibilityLocalUnix => 1,
            Self::Cnsa2Strict => 2,
        }
    }

    pub fn cli_string(self) -> &'static str {
        match self {
            Self::Cnsa2Strict => "cnsa2-strict",
            Self::CompatibilityLocalUnix => "compatibility-local-unix",
        }
    }

    pub fn wire_string(self) -> &'static str {
        match self {
            Self::Cnsa2Strict => "cnsa2_strict",
            Self::CompatibilityLocalUnix => "compatibility_local_unix",
        }
    }

    pub fn parse_flag(raw: &str) -> Result<Self, PqcError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cnsa2-strict" | "cnsa2_strict" | "strict" | "pqc-required" => Ok(Self::Cnsa2Strict),
            "compatibility-local-unix" | "compatibility_local_unix" | "legacy" => {
                Ok(Self::CompatibilityLocalUnix)
            }
            _ => Err(PqcError::new(
                PqcErrorCode::PolicyViolation,
                format!("Unrecognized IPC policy '{raw}'; failing closed"),
            )),
        }
    }

    pub fn parse_wire(raw: Option<&Value>) -> Result<Self, PqcError> {
        match raw.and_then(Value::as_str) {
            Some("cnsa2_strict") => Ok(Self::Cnsa2Strict),
            Some("compatibility_local_unix") => Ok(Self::CompatibilityLocalUnix),
            other => Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Unsupported wire IPC policy: {}",
                    other.unwrap_or("invalid")
                ),
            )),
        }
    }
}

pub fn validate_ipc_policy_floor(
    floor_policy: IpcTransportPolicy,
    candidate: IpcTransportPolicy,
) -> Result<(), PqcError> {
    if candidate.rank() < floor_policy.rank() {
        return Err(PqcError::new(
            PqcErrorCode::DowngradeRejected,
            format!(
                "IPC policy '{}' weakens persisted floor '{}'",
                candidate.cli_string(),
                floor_policy.cli_string()
            ),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntiDowngradeFloor {
    pub min_protocol_version: u32,
    pub min_policy_seq: u64,
    pub require_hybrid_kem: bool,
    pub require_hybrid_sig: bool,
    pub require_aes_256_gcm: bool,
    pub require_sha384: bool,
    pub require_slh_dsa_root: bool,
    pub allowed_suites: Vec<String>,
}

pub fn cnsa2_strict_floor(min_policy_seq: u64) -> AntiDowngradeFloor {
    AntiDowngradeFloor {
        min_protocol_version: CURRENT_PROTOCOL_VERSION,
        min_policy_seq,
        require_hybrid_kem: true,
        require_hybrid_sig: true,
        require_aes_256_gcm: true,
        require_sha384: true,
        require_slh_dsa_root: true,
        allowed_suites: vec![CRYPTO_SUITE_CNSA2.to_string()],
    }
}

impl AntiDowngradeFloor {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid AntiDowngradeFloor")
        })?;
        let min_protocol_version = parse_safe_u64(
            obj.get("min_protocol_version"),
            "floor.min_protocol_version",
            0,
            u32::MAX as u64,
        )? as u32;
        let min_policy_seq = parse_safe_u64(
            obj.get("min_policy_seq"),
            "floor.min_policy_seq",
            0,
            MAX_JS_SAFE_INT,
        )?;
        let require_hybrid_kem =
            parse_bool_field(obj.get("require_hybrid_kem"), "floor.require_hybrid_kem")?;
        let require_hybrid_sig =
            parse_bool_field(obj.get("require_hybrid_sig"), "floor.require_hybrid_sig")?;
        let require_aes_256_gcm =
            parse_bool_field(obj.get("require_aes_256_gcm"), "floor.require_aes_256_gcm")?;
        let require_sha384 = parse_bool_field(obj.get("require_sha384"), "floor.require_sha384")?;
        let require_slh_dsa_root = parse_bool_field(
            obj.get("require_slh_dsa_root"),
            "floor.require_slh_dsa_root",
        )?;
        let raw_suites = obj
            .get("allowed_suites")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                PqcError::new(PqcErrorCode::Serialization, "Invalid floor.allowed_suites")
            })?;
        let mut allowed_suites = Vec::with_capacity(raw_suites.len());
        for s in raw_suites {
            let text = s.as_str().ok_or_else(|| {
                PqcError::new(
                    PqcErrorCode::Serialization,
                    "Invalid suite entry in allowed_suites",
                )
            })?;
            allowed_suites.push(text.to_string());
        }
        Ok(Self {
            min_protocol_version,
            min_policy_seq,
            require_hybrid_kem,
            require_hybrid_sig,
            require_aes_256_gcm,
            require_sha384,
            require_slh_dsa_root,
            allowed_suites,
        })
    }

    pub fn validate_suite(
        &self,
        protocol_version: u32,
        suite: &str,
        aead: &str,
        hash: &str,
    ) -> Result<(), PqcError> {
        if protocol_version < self.min_protocol_version {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Protocol version {protocol_version} below floor {}",
                    self.min_protocol_version
                ),
            ));
        }
        if protocol_version > CURRENT_PROTOCOL_VERSION {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Unsupported future protocol version {protocol_version} (max {CURRENT_PROTOCOL_VERSION})"
                ),
            ));
        }
        if suite != CRYPTO_SUITE_CNSA2 || !self.allowed_suites.iter().any(|s| s == suite) {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!("Suite '{suite}' not permitted by policy floor"),
            ));
        }
        if aead != AEAD_PROFILE_AES256_GCM {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "AES-256-GCM is required",
            ));
        }
        if hash != HASH_PROFILE_SHA384 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "SHA-384 is required",
            ));
        }
        Ok(())
    }

    pub fn validate_monotonic_floor(&self, candidate: &AntiDowngradeFloor) -> Result<(), PqcError> {
        if candidate.min_protocol_version == 0
            || candidate.min_protocol_version > CURRENT_PROTOCOL_VERSION
        {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Embedded floor min_protocol_version {} out of bounds [1, {CURRENT_PROTOCOL_VERSION}]",
                    candidate.min_protocol_version
                ),
            ));
        }
        if candidate.min_protocol_version < self.min_protocol_version {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Embedded floor weakens min_protocol_version",
            ));
        }
        if candidate.min_policy_seq > MAX_JS_SAFE_INT {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Embedded floor min_policy_seq {} exceeds safe maximum {MAX_JS_SAFE_INT}",
                    candidate.min_policy_seq
                ),
            ));
        }
        if candidate.min_policy_seq < self.min_policy_seq {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Embedded floor weakens min_policy_seq",
            ));
        }
        if (self.require_hybrid_kem && !candidate.require_hybrid_kem)
            || (self.require_hybrid_sig && !candidate.require_hybrid_sig)
            || (self.require_aes_256_gcm && !candidate.require_aes_256_gcm)
            || (self.require_sha384 && !candidate.require_sha384)
            || (self.require_slh_dsa_root && !candidate.require_slh_dsa_root)
        {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Embedded floor weakens cryptographic requirement flags",
            ));
        }
        if candidate.allowed_suites.is_empty()
            || !candidate
                .allowed_suites
                .iter()
                .all(|s| self.allowed_suites.contains(s) && s == CRYPTO_SUITE_CNSA2)
        {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Embedded floor widens or empties allowed_suites",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPolicyFloor {
    pub min_protocol_version: u32,
    pub min_policy_seq: u64,
    pub ipc_policy: IpcTransportPolicy,
}

impl PersistedPolicyFloor {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::PolicyViolation,
                "Corrupt persisted policy floor",
            )
        })?;
        let min_protocol_version = parse_safe_u64(
            obj.get("min_protocol_version"),
            "floor.min_protocol_version",
            1,
            CURRENT_PROTOCOL_VERSION as u64,
        )? as u32;
        let min_policy_seq = parse_safe_u64(
            obj.get("min_policy_seq"),
            "floor.min_policy_seq",
            1,
            MAX_JS_SAFE_INT,
        )?;
        let ipc_policy = IpcTransportPolicy::parse_wire(obj.get("ipc_policy"))?;
        Ok(Self {
            min_protocol_version,
            min_policy_seq,
            ipc_policy,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyManifestBody {
    pub protocol_version: u32,
    pub policy_seq: u64,
    pub issued_at_ms: u64,
    pub suite: String,
    pub aead: String,
    pub hash: String,
    pub ipc_policy: IpcTransportPolicy,
    pub floor: AntiDowngradeFloor,
    pub operational_signer: HybridVerifyingKey,
    pub slh_dsa_root: SlhDsaRootVerifyingKey,
    pub pinned_peer_auth_pk: Option<HybridVerifyingKey>,
}

impl PolicyManifestBody {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid PolicyManifestBody")
        })?;
        let protocol_version = parse_safe_u64(
            obj.get("protocol_version"),
            "body.protocol_version",
            0,
            u32::MAX as u64,
        )? as u32;
        let policy_seq =
            parse_safe_u64(obj.get("policy_seq"), "body.policy_seq", 0, MAX_JS_SAFE_INT)?;
        let issued_at_ms = parse_safe_u64(
            obj.get("issued_at_ms"),
            "body.issued_at_ms",
            0,
            MAX_JS_SAFE_INT,
        )?;
        let suite = obj
            .get("suite")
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
        let ipc_policy = IpcTransportPolicy::parse_wire(obj.get("ipc_policy"))?;
        let floor = AntiDowngradeFloor::from_value(obj.get("floor").unwrap_or(&Value::Null))?;
        let operational_signer =
            HybridVerifyingKey::from_value(obj.get("operational_signer").unwrap_or(&Value::Null))?;
        let slh_dsa_root =
            SlhDsaRootVerifyingKey::from_value(obj.get("slh_dsa_root").unwrap_or(&Value::Null))?;
        let pinned_peer_auth_pk = match obj.get("pinned_peer_auth_pk") {
            None | Some(Value::Null) => None,
            Some(v) => Some(HybridVerifyingKey::from_value(v)?),
        };
        Ok(Self {
            protocol_version,
            policy_seq,
            issued_at_ms,
            suite,
            aead,
            hash,
            ipc_policy,
            floor,
            operational_signer,
            slh_dsa_root,
            pinned_peer_auth_pk,
        })
    }

    pub fn canonical_digest(&self) -> [u8; SHA384_DIGEST_LEN] {
        let mut h = CanonicalSha384Hasher::new(POLICY_DIGEST_DOMAIN);
        h.push_u32(self.protocol_version);
        h.push_u64(self.policy_seq);
        h.push_u64(self.issued_at_ms);
        h.push_u8(suite_id_byte(&self.suite));
        h.push_u8(aead_id_byte(&self.aead));
        h.push_u8(hash_id_byte(&self.hash));
        h.push_u8(self.ipc_policy.id_byte());

        h.push_u32(self.floor.min_protocol_version);
        h.push_u64(self.floor.min_policy_seq);
        h.push_bool(self.floor.require_hybrid_kem);
        h.push_bool(self.floor.require_hybrid_sig);
        h.push_bool(self.floor.require_aes_256_gcm);
        h.push_bool(self.floor.require_sha384);
        h.push_bool(self.floor.require_slh_dsa_root);
        h.push_u64(self.floor.allowed_suites.len() as u64);
        for s in &self.floor.allowed_suites {
            h.push_u8(suite_id_byte(s));
        }

        self.operational_signer.push_canonical(&mut h);
        h.push_u8(slh_dsa_id_byte(&self.slh_dsa_root.profile));
        h.push_bytes(&self.slh_dsa_root.vk_bytes);
        match &self.pinned_peer_auth_pk {
            Some(pk) => {
                h.push_u8(1);
                pk.push_canonical(&mut h);
            }
            None => h.push_u8(0),
        }
        h.finalize()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedPolicyManifest {
    pub body: PolicyManifestBody,
    pub hybrid_signature: HybridSignature,
    pub slh_dsa_root_signature: SlhDsaRootSignature,
}

impl SignedPolicyManifest {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid SignedPolicyManifest")
        })?;
        let body = PolicyManifestBody::from_value(obj.get("body").unwrap_or(&Value::Null))?;
        let hybrid_signature =
            HybridSignature::from_value(obj.get("hybrid_signature").unwrap_or(&Value::Null))?;
        let slh_dsa_root_signature = SlhDsaRootSignature::from_value(
            obj.get("slh_dsa_root_signature").unwrap_or(&Value::Null),
        )?;
        Ok(Self {
            body,
            hybrid_signature,
            slh_dsa_root_signature,
        })
    }

    pub fn sign(
        body: PolicyManifestBody,
        op_keypair: &HybridSigningKeypair,
        root_keypair: &SlhDsaRootKeypair,
    ) -> Result<Self, PqcError> {
        if !body
            .operational_signer
            .constant_time_eq(&op_keypair.verifying_key())
        {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Manifest operational_signer does not match keypair",
            ));
        }
        if !body
            .slh_dsa_root
            .constant_time_eq(&root_keypair.verifying_key())
        {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Manifest slh_dsa_root does not match root keypair",
            ));
        }
        let digest = body.canonical_digest();
        let hybrid_signature = op_keypair.sign(POLICY_DIGEST_DOMAIN, &digest)?;
        let slh_dsa_root_signature = root_keypair.sign(POLICY_DIGEST_DOMAIN, &digest)?;
        Ok(Self {
            body,
            hybrid_signature,
            slh_dsa_root_signature,
        })
    }

    pub fn push_canonical(&self, h: &mut CanonicalSha384Hasher) {
        let body_digest = self.body.canonical_digest();
        h.push_bytes(&body_digest);
        self.hybrid_signature.push_canonical(h);
        h.push_u8(slh_dsa_id_byte(&self.slh_dsa_root_signature.profile));
        h.push_bytes(&self.slh_dsa_root_signature.sig_bytes);
    }

    pub fn verify(
        &self,
        enforced_floor: &AntiDowngradeFloor,
        pinned_root_vk: &SlhDsaRootVerifyingKey,
        min_accepted_seq: u64,
    ) -> Result<[u8; SHA384_DIGEST_LEN], PqcError> {
        if self.body.policy_seq < enforced_floor.min_policy_seq {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "policy_seq {} below floor {}",
                    self.body.policy_seq, enforced_floor.min_policy_seq
                ),
            ));
        }
        if self.body.policy_seq < min_accepted_seq {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Rollback detected: policy_seq {} < min_accepted_seq {}",
                    self.body.policy_seq, min_accepted_seq
                ),
            ));
        }
        enforced_floor.validate_suite(
            self.body.protocol_version,
            &self.body.suite,
            &self.body.aead,
            &self.body.hash,
        )?;
        enforced_floor.validate_monotonic_floor(&self.body.floor)?;
        if self.body.floor.min_protocol_version > self.body.protocol_version {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Manifest protocol_version {} below embedded floor {}",
                    self.body.protocol_version, self.body.floor.min_protocol_version
                ),
            ));
        }
        if self.body.floor.min_policy_seq > self.body.policy_seq {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                format!(
                    "Manifest policy_seq {} below embedded floor {}",
                    self.body.policy_seq, self.body.floor.min_policy_seq
                ),
            ));
        }
        self.body.floor.validate_suite(
            self.body.protocol_version,
            &self.body.suite,
            &self.body.aead,
            &self.body.hash,
        )?;

        if !self.body.slh_dsa_root.constant_time_eq(pinned_root_vk) {
            return Err(PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "SLH-DSA root verifying key does not match pinned trusted root",
            ));
        }
        let digest = self.body.canonical_digest();
        pinned_root_vk.verify(POLICY_DIGEST_DOMAIN, &digest, &self.slh_dsa_root_signature)?;
        self.body.operational_signer.verify(
            POLICY_DIGEST_DOMAIN,
            &digest,
            &self.hybrid_signature,
        )?;
        Ok(digest)
    }
}
