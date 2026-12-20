//! CNSA 2.0 cryptographic primitives: canonical SHA-384, HMAC-SHA384, HKDF-SHA384,
//! AES-256-GCM with `scm-blob-aad-v1`, ML-KEM-1024 + X25519, ML-DSA-87 + Ed25519,
//! and SLH-DSA-SHA2-256f.

use crate::error::{PqcError, PqcErrorCode};
use aes_gcm::{
    aead::{Aead, KeyInit as AeadKeyInit, Payload},
    Aes256Gcm, Key as AesKey, Nonce as AesNonce,
};
use ed25519_dalek::{
    Signature as Ed25519Signature, Signer as _, SigningKey as Ed25519SigningKey,
    VerifyingKey as Ed25519VerifyingKey,
};
use getrandom::{
    rand_core::{TryRng, UnwrapErr},
    SysRng,
};
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use ml_dsa::{
    EncodedSignature as MlDsaEncodedSig, EncodedVerifyingKey as MlDsaEncodedVk, Keypair as _,
    MlDsa87, Signature as MlDsaSignature, SigningKey as MlDsaSigningKey,
    VerifyingKey as MlDsaVerifyingKey,
};
use ml_kem::{
    kem::{Encapsulate, Kem, KeyExport, TryDecapsulate},
    DecapsulationKey1024, EncapsulationKey1024, MlKem1024,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha384};
use slh_dsa::{
    signature::Verifier as _, Sha2_256f, Signature as SlhDsaSignature,
    SigningKey as SlhDsaSigningKey, VerifyingKey as SlhDsaVerifyingKey,
};
use std::fmt;
use subtle::ConstantTimeEq;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const CURRENT_PROTOCOL_VERSION: u32 = 1;
pub const SHA384_DIGEST_LEN: usize = 48;
pub const AES256_KEY_LEN: usize = 32;
pub const AES_GCM_NONCE_LEN: usize = 12;
pub const AES_GCM_TAG_LEN: usize = 16;

pub const MLKEM_1024_EK_LEN: usize = 1568;
pub const MLKEM_1024_CT_LEN: usize = 1568;
pub const MLDSA_87_PK_LEN: usize = 2592;
pub const MLDSA_87_SIG_LEN: usize = 4627;
pub const SLHDSA_SHA2_256F_PK_LEN: usize = 64;
pub const SLHDSA_SHA2_256F_SIG_LEN: usize = 49856;
pub const SLHDSA_SHA2_256F_SEED_LEN: usize = 96;
pub const MAX_AEAD_CIPHERTEXT_BYTES: usize = 64 * 1024 * 1024 + AES_GCM_TAG_LEN;
pub const MAX_POLICY_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_KEY_FILE_BYTES: usize = 65536;
pub(crate) const MAX_JS_SAFE_INT: u64 = 9_007_199_254_740_991;

pub const CRYPTO_SUITE_CNSA2: &str = "cnsa2_hybrid_pqc_v1";
pub const AEAD_PROFILE_AES256_GCM: &str = "aes256_gcm";
pub const HASH_PROFILE_SHA384: &str = "sha384";
pub const SLH_DSA_PROFILE_256F: &str = "slh_dsa_sha2_256f";

const HYBRID_KEM_DOMAIN: &[u8] = b"secure-clipboard-mcp/hybrid-kem/v1";
const HYBRID_KEM_HKDF_INFO: &[u8] = b"secure-clipboard-mcp/cnsa2/hybrid-kem-ss/v1";
const HYBRID_SIG_DOMAIN: &[u8] = b"secure-clipboard-mcp/hybrid-sig/v1";
const SLH_DSA_ROOT_DOMAIN: &[u8] = b"secure-clipboard-mcp/slh-dsa-root/v1";
const BLOB_AAD_PREFIX: &[u8] = b"scm-blob-aad-v1";

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(hex: &str, expected_bytes: Option<usize>) -> Result<Vec<u8>, PqcError> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "Invalid hexadecimal encoding",
        ));
    }
    if let Some(exp) = expected_bytes {
        if trimmed.len() != exp * 2 {
            return Err(PqcError::new(
                PqcErrorCode::InvalidLength,
                format!("Expected {} hex chars, got {}", exp * 2, trimmed.len()),
            ));
        }
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[hi_b, lo_b] in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(hi_b).ok_or_else(|| {
            PqcError::new(PqcErrorCode::InvalidKey, "Invalid hexadecimal encoding")
        })?;
        let lo = hex_nibble(lo_b).ok_or_else(|| {
            PqcError::new(PqcErrorCode::InvalidKey, "Invalid hexadecimal encoding")
        })?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn constant_time_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

pub fn is_all_zero_bytes(bytes: &[u8]) -> bool {
    let mut acc = 0u8;
    for &b in bytes {
        acc |= b;
    }
    acc == 0
}

pub fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, PqcError> {
    let mut buf = Zeroizing::new([0u8; N]);
    SysRng
        .try_fill_bytes(&mut *buf)
        .map_err(|_| PqcError::new(PqcErrorCode::PolicyViolation, "CSPRNG failure"))?;
    Ok(buf)
}

pub fn suite_id_byte(suite: &str) -> u8 {
    if suite == CRYPTO_SUITE_CNSA2 {
        0x21
    } else {
        0x00
    }
}

pub fn aead_id_byte(aead: &str) -> u8 {
    if aead == AEAD_PROFILE_AES256_GCM {
        0x01
    } else {
        0x00
    }
}

pub fn hash_id_byte(hash: &str) -> u8 {
    if hash == HASH_PROFILE_SHA384 {
        0x01
    } else {
        0x00
    }
}

pub fn slh_dsa_id_byte(profile: &str) -> u8 {
    if profile == SLH_DSA_PROFILE_256F {
        0x01
    } else {
        0x00
    }
}

/// Deterministic canonical binary frame hasher using SHA-384 with explicit length prefixes.
pub struct CanonicalSha384Hasher {
    hasher: Sha384,
}

impl CanonicalSha384Hasher {
    pub fn new(domain: &[u8]) -> Self {
        let mut hasher = Sha384::new();
        hasher.update((domain.len() as u64).to_be_bytes());
        hasher.update(domain);
        Self { hasher }
    }

    pub fn push_u8(&mut self, val: u8) {
        self.hasher.update([val]);
    }

    pub fn push_bool(&mut self, val: bool) {
        self.push_u8(u8::from(val));
    }

    pub fn push_u32(&mut self, val: u32) {
        self.hasher.update(val.to_be_bytes());
    }

    pub fn push_u64(&mut self, val: u64) {
        self.hasher.update(val.to_be_bytes());
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.hasher.update((bytes.len() as u64).to_be_bytes());
        self.hasher.update(bytes);
    }

    pub fn finalize(self) -> [u8; SHA384_DIGEST_LEN] {
        self.hasher.finalize().into()
    }
}

pub fn sha384_domain(domain: &[u8], parts: &[&[u8]]) -> [u8; SHA384_DIGEST_LEN] {
    let mut h = CanonicalSha384Hasher::new(domain);
    h.push_u64(parts.len() as u64);
    for part in parts {
        h.push_bytes(part);
    }
    h.finalize()
}

pub fn hmac_sha384(
    key: &[u8],
    data: &[u8],
) -> Result<Zeroizing<[u8; SHA384_DIGEST_LEN]>, PqcError> {
    if key.is_empty() {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "HMAC key cannot be empty",
        ));
    }
    let mut mac = <Hmac<Sha384> as HmacKeyInit>::new_from_slice(key)
        .map_err(|_| PqcError::new(PqcErrorCode::InvalidKey, "HMAC key rejected"))?;
    mac.update(data);
    let result = mac.finalize().into_bytes();
    let mut out = Zeroizing::new([0u8; SHA384_DIGEST_LEN]);
    out.copy_from_slice(&result);
    Ok(out)
}

pub fn hmac_sha384_verify(key: &[u8], data: &[u8], expected_tag: &[u8]) -> Result<(), PqcError> {
    if expected_tag.len() != SHA384_DIGEST_LEN {
        return Err(PqcError::new(
            PqcErrorCode::SignatureInvalid,
            "Invalid HMAC-SHA384 tag length",
        ));
    }
    let computed = hmac_sha384(key, data)?;
    if constant_time_equal(&*computed, expected_tag) {
        Ok(())
    } else {
        Err(PqcError::new(
            PqcErrorCode::SignatureInvalid,
            "HMAC-SHA384 verification failed",
        ))
    }
}

pub fn hkdf_sha384(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    let max_len = 255 * SHA384_DIGEST_LEN;
    if out_len > max_len {
        return Err(PqcError::new(
            PqcErrorCode::InvalidLength,
            "HKDF expansion length out of bounds",
        ));
    }
    if out_len == 0 {
        return Ok(Zeroizing::new(Vec::new()));
    }
    // RFC 5869 §2.2 + RFC 2104: SHA-384 HMAC block size (128 bytes) exceeds digest
    // length (48 bytes), so an empty salt slice zero-pads to the exact same 128-byte
    // all-zero block key as a 48-byte zero salt without embedding a hard-coded array.
    let mut extract = <Hmac<Sha384> as HmacKeyInit>::new_from_slice(salt)
        .map_err(|_| PqcError::new(PqcErrorCode::InvalidKey, "Invalid HKDF salt"))?;
    extract.update(ikm);
    let prk_bytes = extract.finalize().into_bytes();
    let mut prk = Zeroizing::new([0u8; SHA384_DIGEST_LEN]);
    prk.copy_from_slice(&prk_bytes);
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    let mut t = Zeroizing::new([0u8; SHA384_DIGEST_LEN]);
    let mut t_len = 0usize;
    let mut counter = 1u8;
    let mut offset = 0usize;
    while offset < out_len {
        let mut mac = <Hmac<Sha384> as HmacKeyInit>::new_from_slice(&*prk)
            .map_err(|_| PqcError::new(PqcErrorCode::InvalidKey, "Invalid HKDF PRK"))?;
        if t_len > 0 {
            mac.update(&t[..t_len]);
        }
        mac.update(info);
        mac.update(&[counter]);
        let block = mac.finalize().into_bytes();
        t.copy_from_slice(&block);
        t_len = SHA384_DIGEST_LEN;
        let take = (out_len - offset).min(SHA384_DIGEST_LEN);
        out[offset..offset + take].copy_from_slice(&t[..take]);
        offset += take;
        counter = counter.wrapping_add(1);
    }
    Ok(out)
}

pub fn parse_safe_u64(
    val: Option<&Value>,
    label: &str,
    min: u64,
    max: u64,
) -> Result<u64, PqcError> {
    let Some(v) = val else {
        return Err(PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid {label}: expected safe integer in [{min}, {max}]"),
        ));
    };
    let parsed = v.as_u64().or_else(|| {
        v.as_f64().and_then(|f| {
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
                Some(f as u64)
            } else {
                None
            }
        })
    });
    match parsed {
        Some(n) if n >= min && n <= max => Ok(n),
        _ => Err(PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid {label}: expected safe integer in [{min}, {max}]"),
        )),
    }
}

pub fn parse_bool_field(val: Option<&Value>, label: &str) -> Result<bool, PqcError> {
    val.and_then(Value::as_bool).ok_or_else(|| {
        PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid {label}: expected boolean"),
        )
    })
}

pub fn parse_byte_array(
    val: Option<&Value>,
    exact_len: Option<usize>,
    label: &str,
    max_len: usize,
) -> Result<Vec<u8>, PqcError> {
    let arr = val.and_then(Value::as_array).ok_or_else(|| {
        PqcError::new(
            PqcErrorCode::Serialization,
            format!("Invalid {label}: expected byte array"),
        )
    })?;
    if let Some(exp) = exact_len {
        if arr.len() != exp {
            return Err(PqcError::new(
                PqcErrorCode::InvalidLength,
                format!("Invalid {label} length: expected {exp}, got {}", arr.len()),
            ));
        }
    }
    if arr.len() > max_len {
        return Err(PqcError::new(
            PqcErrorCode::InvalidLength,
            format!("Invalid {label} length: exceeds {max_len} bytes"),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(b) = item.as_u64().filter(|&n| n <= 255) else {
            return Err(PqcError::new(
                PqcErrorCode::Serialization,
                format!("Invalid byte in {label} at index {idx}"),
            ));
        };
        out.push(b as u8);
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedBlob {
    pub version: u16,
    pub profile: String,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

fn effective_blob_aad(aad: &[u8], version: u16, profile_byte: u8) -> Vec<u8> {
    let mut bound = Vec::with_capacity(BLOB_AAD_PREFIX.len() + 11 + aad.len());
    bound.extend_from_slice(BLOB_AAD_PREFIX);
    bound.extend_from_slice(&version.to_be_bytes());
    bound.push(profile_byte);
    bound.extend_from_slice(&(aad.len() as u64).to_be_bytes());
    bound.extend_from_slice(aad);
    bound
}

fn aes256_gcm_seal_bytes(
    key: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<(Zeroizing<[u8; AES_GCM_NONCE_LEN]>, Vec<u8>), PqcError> {
    if key.len() != AES256_KEY_LEN {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "AES-256-GCM requires a 32-byte key",
        ));
    }
    let mut key_arr = Zeroizing::new([0u8; AES256_KEY_LEN]);
    key_arr.copy_from_slice(key);
    let cipher = Aes256Gcm::new(&AesKey::<Aes256Gcm>::from(*key_arr));
    let nonce_bytes = random_bytes::<AES_GCM_NONCE_LEN>()?;
    let nonce = AesNonce::from(*nonce_bytes);
    let bound_aad = effective_blob_aad(aad, 1, aead_id_byte(AEAD_PROFILE_AES256_GCM));
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: &bound_aad,
            },
        )
        .map_err(|_| PqcError::new(PqcErrorCode::DecryptFailed, "AEAD encryption failed"))?;
    Ok((nonce_bytes, ciphertext))
}

pub fn aes256_gcm_seal(key: &[u8], aad: &[u8], plaintext: &[u8]) -> Result<SealedBlob, PqcError> {
    let (nonce, ciphertext) = aes256_gcm_seal_bytes(key, aad, plaintext)?;
    Ok(SealedBlob {
        version: 1,
        profile: AEAD_PROFILE_AES256_GCM.to_string(),
        nonce: nonce.to_vec(),
        ciphertext,
    })
}

fn write_byte_array_json(bytes: &[u8], out: &mut Vec<u8>) {
    out.push(b'[');
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        if b >= 100 {
            out.push(b'0' + (b / 100));
            out.push(b'0' + ((b / 10) % 10));
            out.push(b'0' + (b % 10));
        } else if b >= 10 {
            out.push(b'0' + (b / 10));
            out.push(b'0' + (b % 10));
        } else {
            out.push(b'0' + b);
        }
    }
    out.push(b']');
}

/// Encodes an encrypted IPC frame directly to a newline-terminated JSON buffer without
/// intermediate `Vec<Value>` allocations on multi-megabyte payloads.
pub fn encode_encrypted_frame_line(
    seq: u64,
    key: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, PqcError> {
    let (nonce, combined) = aes256_gcm_seal_bytes(key, aad, plaintext)?;
    let prefix = format!(
        "{{\"seq\":{seq},\"blob\":{{\"version\":1,\"profile\":\"{AEAD_PROFILE_AES256_GCM}\",\"nonce\":"
    );
    let mid = ",\"ciphertext\":";
    let suffix = "}}\n";
    let est = prefix.len() + nonce.len() * 4 + mid.len() + combined.len() * 4 + suffix.len() + 8;
    let mut out = Vec::with_capacity(est);
    out.extend_from_slice(prefix.as_bytes());
    write_byte_array_json(&*nonce, &mut out);
    out.extend_from_slice(mid.as_bytes());
    write_byte_array_json(&combined, &mut out);
    out.extend_from_slice(suffix.as_bytes());
    Ok(out)
}

const INVALID_LEN_ERR_PREFIX: &str = "__PQC_INVALID_LEN__:";

pub(crate) fn map_serde_json_pqc_error(err: serde_json::Error) -> PqcError {
    let msg = err.to_string();
    if let Some(idx) = msg.find(INVALID_LEN_ERR_PREFIX) {
        let rest = &msg[idx + INVALID_LEN_ERR_PREFIX.len()..];
        return PqcError::new(PqcErrorCode::InvalidLength, rest);
    }
    PqcError::new(PqcErrorCode::Serialization, msg)
}

#[derive(Clone, Copy)]
pub(crate) struct SafeJsonU64(pub(crate) u64);

impl<'de> Deserialize<'de> for SafeJsonU64 {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SafeU64Visitor;

        impl<'de> serde::de::Visitor<'de> for SafeU64Visitor {
            type Value = SafeJsonU64;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-negative safe integer")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if v <= 9_007_199_254_740_991 {
                    Ok(SafeJsonU64(v))
                } else {
                    Err(E::custom("integer exceeds JS safe integer range"))
                }
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if v >= 0 {
                    self.visit_u64(v as u64)
                } else {
                    Err(E::custom("expected non-negative safe integer"))
                }
            }

            fn visit_f64<E: serde::de::Error>(self, f: f64) -> Result<Self::Value, E> {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
                    Ok(SafeJsonU64(f as u64))
                } else {
                    Err(E::custom("expected safe integer"))
                }
            }
        }

        deserializer.deserialize_any(SafeU64Visitor)
    }
}

struct LenientJsonString(Option<String>);

impl<'de> Deserialize<'de> for LenientJsonString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LenientVisitor;

        impl<'de> serde::de::Visitor<'de> for LenientVisitor {
            type Value = LenientJsonString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientJsonString(Some(v.to_string())))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientJsonString(Some(v)))
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientJsonString(None))
            }

            fn visit_some<D2: serde::Deserializer<'de>>(
                self,
                deserializer: D2,
            ) -> Result<Self::Value, D2::Error> {
                deserializer.deserialize_any(self)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientJsonString(None))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientJsonString(None))
            }
        }

        deserializer.deserialize_any(LenientVisitor)
    }
}

struct StrictJsonByte(u8);

impl<'de> Deserialize<'de> for StrictJsonByte {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ByteVisitor;

        impl<'de> serde::de::Visitor<'de> for ByteVisitor {
            type Value = StrictJsonByte;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an integer byte in 0..=255")
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if v <= 255 {
                    Ok(StrictJsonByte(v as u8))
                } else {
                    Err(E::custom("byte value out of range 0..=255"))
                }
            }
        }

        deserializer.deserialize_u64(ByteVisitor)
    }
}

/// Deserializes a JSON integer array `[0..=255]` directly into `Vec<u8>` without allocating
/// per-element `serde_json::Value` nodes, while enforcing `exact_len` and `max_len`.
fn deserialize_strict_byte_array<'de, D>(
    deserializer: D,
    exact_len: Option<usize>,
    max_len: usize,
    label: &str,
) -> Result<Vec<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BytesVisitor<'a> {
        exact_len: Option<usize>,
        max_len: usize,
        label: &'a str,
    }

    impl<'de> serde::de::Visitor<'de> for BytesVisitor<'_> {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a byte array for {}", self.label)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Vec<u8>, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let cap = match (self.exact_len, seq.size_hint()) {
                (Some(exp), _) => exp.min(self.max_len),
                (None, Some(hint)) => hint.min(self.max_len),
                (None, None) => 0,
            };
            let mut out = Vec::with_capacity(cap);
            while let Some(StrictJsonByte(b)) = seq.next_element::<StrictJsonByte>()? {
                if out.len() >= self.max_len {
                    return Err(serde::de::Error::custom(format!(
                        "{INVALID_LEN_ERR_PREFIX}Invalid {} length: exceeds {} bytes",
                        self.label, self.max_len
                    )));
                }
                out.push(b);
            }
            if let Some(exp) = self.exact_len {
                if out.len() != exp {
                    return Err(serde::de::Error::custom(format!(
                        "{INVALID_LEN_ERR_PREFIX}Invalid {} length: expected {exp}, got {}",
                        self.label,
                        out.len()
                    )));
                }
            }
            Ok(out)
        }
    }

    deserializer.deserialize_seq(BytesVisitor {
        exact_len,
        max_len,
        label,
    })
}

struct BlobNonceBytes(Vec<u8>);

impl<'de> Deserialize<'de> for BlobNonceBytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_strict_byte_array(d, Some(AES_GCM_NONCE_LEN), AES_GCM_NONCE_LEN, "blob.nonce")
            .map(BlobNonceBytes)
    }
}

struct BlobCiphertextBytes(Vec<u8>);

impl<'de> Deserialize<'de> for BlobCiphertextBytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_strict_byte_array(d, None, MAX_AEAD_CIPHERTEXT_BYTES, "blob.ciphertext")
            .map(BlobCiphertextBytes)
    }
}

#[derive(Deserialize)]
pub(crate) struct RawSealedBlob {
    #[serde(default)]
    version: Option<SafeJsonU64>,
    #[serde(default)]
    profile: Option<LenientJsonString>,
    #[serde(default)]
    nonce: Option<BlobNonceBytes>,
    #[serde(default)]
    ciphertext: Option<BlobCiphertextBytes>,
}

fn check_aes256_key_len(key: &[u8]) -> Result<(), PqcError> {
    if key.len() != AES256_KEY_LEN {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "AES-256-GCM requires a 32-byte key",
        ));
    }
    Ok(())
}

fn aes256_gcm_decrypt_parts(
    key: &[u8],
    aad: &[u8],
    version: u64,
    profile: &str,
    nonce_bytes: &[u8],
    combined: &[u8],
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    check_aes256_key_len(key)?;
    if version != 1 || profile != AEAD_PROFILE_AES256_GCM {
        return Err(PqcError::new(
            PqcErrorCode::DowngradeRejected,
            "Unsupported or downgraded AEAD sealed blob profile",
        ));
    }
    if nonce_bytes.len() != AES_GCM_NONCE_LEN {
        return Err(PqcError::new(
            PqcErrorCode::InvalidLength,
            format!(
                "Invalid blob.nonce length: expected {AES_GCM_NONCE_LEN}, got {}",
                nonce_bytes.len()
            ),
        ));
    }
    if combined.len() > MAX_AEAD_CIPHERTEXT_BYTES {
        return Err(PqcError::new(
            PqcErrorCode::InvalidLength,
            format!("Invalid blob.ciphertext length: exceeds {MAX_AEAD_CIPHERTEXT_BYTES} bytes"),
        ));
    }
    if combined.len() < AES_GCM_TAG_LEN {
        return Err(PqcError::new(
            PqcErrorCode::DecryptFailed,
            "Ciphertext shorter than GCM authentication tag",
        ));
    }
    let mut key_arr = Zeroizing::new([0u8; AES256_KEY_LEN]);
    key_arr.copy_from_slice(key);
    let cipher = Aes256Gcm::new(&AesKey::<Aes256Gcm>::from(*key_arr));
    let mut nonce_arr = [0u8; AES_GCM_NONCE_LEN];
    nonce_arr.copy_from_slice(nonce_bytes);
    let nonce = AesNonce::from(nonce_arr);
    let bound_aad = effective_blob_aad(aad, version as u16, aead_id_byte(AEAD_PROFILE_AES256_GCM));
    let pt = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: combined,
                aad: &bound_aad,
            },
        )
        .map_err(|_| {
            PqcError::new(
                PqcErrorCode::DecryptFailed,
                "AEAD decryption or authentication tag verification failed",
            )
        })?;
    Ok(Zeroizing::new(pt))
}

pub(crate) fn aes256_gcm_open_raw_blob(
    key: &[u8],
    aad: &[u8],
    raw: RawSealedBlob,
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    check_aes256_key_len(key)?;
    let version = raw
        .version
        .map(|v| v.0)
        .filter(|&v| v <= 65535)
        .ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::Serialization,
                "Invalid blob.version: expected safe integer in [0, 65535]",
            )
        })?;
    let profile = raw.profile.and_then(|s| s.0).unwrap_or_default();
    if version != 1 || profile != AEAD_PROFILE_AES256_GCM {
        return Err(PqcError::new(
            PqcErrorCode::DowngradeRejected,
            "Unsupported or downgraded AEAD sealed blob profile",
        ));
    }
    let nonce_bytes = raw
        .nonce
        .ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::Serialization,
                "Invalid blob.nonce: expected byte array",
            )
        })?
        .0;
    let combined = raw
        .ciphertext
        .ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::Serialization,
                "Invalid blob.ciphertext: expected byte array",
            )
        })?
        .0;
    aes256_gcm_decrypt_parts(key, aad, version, &profile, &nonce_bytes, &combined)
}

/// Opens a serialized JSON `SealedBlob` directly without building intermediate `serde_json::Value` trees.
pub fn aes256_gcm_open_bytes(
    key: &[u8],
    aad: &[u8],
    raw_bytes: &[u8],
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    check_aes256_key_len(key)?;
    let raw: RawSealedBlob = serde_json::from_slice(raw_bytes).map_err(map_serde_json_pqc_error)?;
    aes256_gcm_open_raw_blob(key, aad, raw)
}

pub fn aes256_gcm_open_value(
    key: &[u8],
    aad: &[u8],
    raw_blob: &Value,
) -> Result<Zeroizing<Vec<u8>>, PqcError> {
    check_aes256_key_len(key)?;
    let obj = raw_blob
        .as_object()
        .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Invalid SealedBlob object"))?;
    let version = parse_safe_u64(obj.get("version"), "blob.version", 0, 65535)?;
    let profile = obj.get("profile").and_then(Value::as_str).unwrap_or("");
    if version != 1 || profile != AEAD_PROFILE_AES256_GCM {
        return Err(PqcError::new(
            PqcErrorCode::DowngradeRejected,
            "Unsupported or downgraded AEAD sealed blob profile",
        ));
    }
    let nonce_bytes = parse_byte_array(
        obj.get("nonce"),
        Some(AES_GCM_NONCE_LEN),
        "blob.nonce",
        AES_GCM_NONCE_LEN,
    )?;
    let combined = parse_byte_array(
        obj.get("ciphertext"),
        None,
        "blob.ciphertext",
        MAX_AEAD_CIPHERTEXT_BYTES,
    )?;
    aes256_gcm_decrypt_parts(key, aad, version, profile, &nonce_bytes, &combined)
}

// ── Hybrid KEM: ML-KEM-1024 + X25519 ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridKemPublicKey {
    pub suite: String,
    pub mlkem_ek: Vec<u8>,
    pub x25519_pk: Vec<u8>,
}

impl HybridKemPublicKey {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid HybridKemPublicKey")
        })?;
        let suite = obj.get("suite").and_then(Value::as_str).unwrap_or("");
        if suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid KEM recipient suite mismatch",
            ));
        }
        let mlkem_ek = parse_byte_array(
            obj.get("mlkem_ek"),
            Some(MLKEM_1024_EK_LEN),
            "hybridKemPk.mlkem_ek",
            MLKEM_1024_EK_LEN,
        )?;
        let x25519_pk =
            parse_byte_array(obj.get("x25519_pk"), Some(32), "hybridKemPk.x25519_pk", 32)?;
        if is_all_zero_bytes(&x25519_pk) {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Rejected all-zero X25519 public key",
            ));
        }
        Ok(Self {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            mlkem_ek,
            x25519_pk,
        })
    }

    pub fn push_canonical(&self, h: &mut CanonicalSha384Hasher) {
        h.push_u8(suite_id_byte(&self.suite));
        h.push_bytes(&self.mlkem_ek);
        h.push_bytes(&self.x25519_pk);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridKemCiphertext {
    pub suite: String,
    pub mlkem_ct: Vec<u8>,
    pub x25519_ephemeral_pk: Vec<u8>,
}

impl HybridKemCiphertext {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid HybridKemCiphertext")
        })?;
        let suite = obj.get("suite").and_then(Value::as_str).unwrap_or("");
        if suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid KEM ciphertext suite mismatch",
            ));
        }
        let mlkem_ct = parse_byte_array(
            obj.get("mlkem_ct"),
            Some(MLKEM_1024_CT_LEN),
            "kemCiphertext.mlkem_ct",
            MLKEM_1024_CT_LEN,
        )?;
        let x25519_ephemeral_pk = parse_byte_array(
            obj.get("x25519_ephemeral_pk"),
            Some(32),
            "kemCiphertext.x25519_ephemeral_pk",
            32,
        )?;
        if is_all_zero_bytes(&x25519_ephemeral_pk) {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Rejected all-zero ephemeral X25519 public key",
            ));
        }
        Ok(Self {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            mlkem_ct,
            x25519_ephemeral_pk,
        })
    }

    pub fn push_canonical(&self, h: &mut CanonicalSha384Hasher) {
        h.push_u8(suite_id_byte(&self.suite));
        h.push_bytes(&self.mlkem_ct);
        h.push_bytes(&self.x25519_ephemeral_pk);
    }
}

fn combine_hybrid_kem_secrets(
    context: &[u8],
    mlkem_ek: &[u8],
    x25519_pk: &[u8],
    mlkem_ct: &[u8],
    x25519_eph_pk: &[u8],
    mlkem_ss: &[u8],
    x25519_ss: &[u8],
) -> Result<Zeroizing<[u8; AES256_KEY_LEN]>, PqcError> {
    let transcript = sha384_domain(
        HYBRID_KEM_DOMAIN,
        &[context, mlkem_ek, x25519_pk, mlkem_ct, x25519_eph_pk],
    );
    let mut ikm = Zeroizing::new(Vec::with_capacity(
        mlkem_ss.len() + x25519_ss.len() + transcript.len(),
    ));
    ikm.extend_from_slice(mlkem_ss);
    ikm.extend_from_slice(x25519_ss);
    ikm.extend_from_slice(&transcript);
    let derived = hkdf_sha384(&transcript, &ikm, HYBRID_KEM_HKDF_INFO, AES256_KEY_LEN)?;
    let mut out = Zeroizing::new([0u8; AES256_KEY_LEN]);
    out.copy_from_slice(&derived);
    Ok(out)
}

/// Ephemeral or long-term Hybrid KEM keypair (`ML-KEM-1024` + `X25519`).
pub struct HybridKemKeypair {
    mlkem_dk: DecapsulationKey1024,
    mlkem_ek: EncapsulationKey1024,
    x25519_sk: StaticSecret,
    x25519_pk: X25519PublicKey,
}

impl ZeroizeOnDrop for HybridKemKeypair {}
impl Drop for HybridKemKeypair {
    fn drop(&mut self) {}
}

impl HybridKemKeypair {
    pub fn generate() -> Result<Self, PqcError> {
        let (mlkem_dk, mlkem_ek) = MlKem1024::generate_keypair();
        let sk_bytes = random_bytes::<32>()?;
        let x25519_sk = StaticSecret::from(*sk_bytes);
        let x25519_pk = X25519PublicKey::from(&x25519_sk);
        if is_all_zero_bytes(x25519_pk.as_bytes()) {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Generated all-zero X25519 public key",
            ));
        }
        Ok(Self {
            mlkem_dk,
            mlkem_ek,
            x25519_sk,
            x25519_pk,
        })
    }

    pub fn public_key(&self) -> HybridKemPublicKey {
        HybridKemPublicKey {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            mlkem_ek: self.mlkem_ek.to_bytes().to_vec(),
            x25519_pk: self.x25519_pk.to_bytes().to_vec(),
        }
    }

    pub fn decapsulate(
        &self,
        context: &[u8],
        ct: &HybridKemCiphertext,
    ) -> Result<Zeroizing<[u8; AES256_KEY_LEN]>, PqcError> {
        if ct.suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid KEM ciphertext suite mismatch",
            ));
        }
        if ct.x25519_ephemeral_pk.len() != 32 || is_all_zero_bytes(&ct.x25519_ephemeral_pk) {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "Rejected all-zero ephemeral X25519 public key",
            ));
        }
        let mlkem_ct: ml_kem::ml_kem_1024::Ciphertext =
            ct.mlkem_ct.as_slice().try_into().map_err(|_| {
                PqcError::new(
                    PqcErrorCode::InvalidLength,
                    "Invalid ML-KEM-1024 ciphertext",
                )
            })?;
        let mlkem_ss = Zeroizing::new(self.mlkem_dk.try_decapsulate(&mlkem_ct).map_err(|_| {
            PqcError::new(PqcErrorCode::DecryptFailed, "ML-KEM decapsulation failed")
        })?);
        let mut peer_arr = [0u8; 32];
        peer_arr.copy_from_slice(&ct.x25519_ephemeral_pk);
        let peer_eph = X25519PublicKey::from(peer_arr);
        let x25519_ss = self.x25519_sk.diffie_hellman(&peer_eph);
        if is_all_zero_bytes(x25519_ss.as_bytes()) {
            return Err(PqcError::new(
                PqcErrorCode::InvalidKey,
                "X25519 shared secret is all-zero",
            ));
        }
        let ek_bytes = Zeroizing::new(self.mlkem_ek.to_bytes());
        combine_hybrid_kem_secrets(
            context,
            ek_bytes.as_slice(),
            self.x25519_pk.as_bytes(),
            &ct.mlkem_ct,
            &ct.x25519_ephemeral_pk,
            mlkem_ss.as_slice(),
            x25519_ss.as_bytes(),
        )
    }
}

pub fn hybrid_kem_encapsulate(
    context: &[u8],
    recipient_pk: &HybridKemPublicKey,
) -> Result<(HybridKemCiphertext, Zeroizing<[u8; AES256_KEY_LEN]>), PqcError> {
    if recipient_pk.suite != CRYPTO_SUITE_CNSA2 {
        return Err(PqcError::new(
            PqcErrorCode::DowngradeRejected,
            "Hybrid KEM recipient suite mismatch",
        ));
    }
    if recipient_pk.x25519_pk.len() != 32 || is_all_zero_bytes(&recipient_pk.x25519_pk) {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "Rejected all-zero X25519 public key",
        ));
    }
    let ek_arr: ml_kem::Key<EncapsulationKey1024> =
        recipient_pk.mlkem_ek.as_slice().try_into().map_err(|_| {
            PqcError::new(
                PqcErrorCode::InvalidLength,
                "Invalid ML-KEM-1024 encapsulation key",
            )
        })?;
    let ek = EncapsulationKey1024::new(&ek_arr).map_err(|_| {
        PqcError::new(
            PqcErrorCode::InvalidKey,
            "Invalid ML-KEM-1024 encapsulation key",
        )
    })?;
    let (mlkem_ct, mlkem_ss_raw) = ek.encapsulate();
    let mlkem_ss = Zeroizing::new(mlkem_ss_raw);

    let eph_sk = EphemeralSecret::random();
    let eph_pk = X25519PublicKey::from(&eph_sk);
    let mut peer_arr = [0u8; 32];
    peer_arr.copy_from_slice(&recipient_pk.x25519_pk);
    let peer_pk = X25519PublicKey::from(peer_arr);
    let x25519_ss = eph_sk.diffie_hellman(&peer_pk);
    if is_all_zero_bytes(x25519_ss.as_bytes()) {
        return Err(PqcError::new(
            PqcErrorCode::InvalidKey,
            "X25519 shared secret is all-zero",
        ));
    }

    let mlkem_ct_vec = mlkem_ct.to_vec();
    let eph_pk_vec = eph_pk.to_bytes().to_vec();
    let combined = combine_hybrid_kem_secrets(
        context,
        &recipient_pk.mlkem_ek,
        &recipient_pk.x25519_pk,
        &mlkem_ct_vec,
        &eph_pk_vec,
        mlkem_ss.as_slice(),
        x25519_ss.as_bytes(),
    )?;
    Ok((
        HybridKemCiphertext {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            mlkem_ct: mlkem_ct_vec,
            x25519_ephemeral_pk: eph_pk_vec,
        },
        combined,
    ))
}

// ── Hybrid Signatures: ML-DSA-87 + Ed25519 ────────────────────────────────────

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridVerifyingKey {
    pub suite: String,
    pub ml_dsa_pk: Vec<u8>,
    pub ed25519_pk: Vec<u8>,
}

impl fmt::Debug for HybridVerifyingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridVerifyingKey")
            .field("suite", &self.suite)
            .field("fingerprint_prefix", &encode_hex(&self.fingerprint()[..12]))
            .finish()
    }
}

impl HybridVerifyingKey {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid HybridVerifyingKey")
        })?;
        let suite = obj.get("suite").and_then(Value::as_str).unwrap_or("");
        if suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid verifying key suite mismatch",
            ));
        }
        let ml_dsa_pk = parse_byte_array(
            obj.get("ml_dsa_pk"),
            Some(MLDSA_87_PK_LEN),
            "hybridVk.ml_dsa_pk",
            MLDSA_87_PK_LEN,
        )?;
        let ed25519_pk =
            parse_byte_array(obj.get("ed25519_pk"), Some(32), "hybridVk.ed25519_pk", 32)?;
        Ok(Self {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            ml_dsa_pk,
            ed25519_pk,
        })
    }

    pub fn fingerprint(&self) -> [u8; SHA384_DIGEST_LEN] {
        sha384_domain(
            HYBRID_SIG_DOMAIN,
            &[
                &[suite_id_byte(&self.suite)],
                &self.ml_dsa_pk,
                &self.ed25519_pk,
            ],
        )
    }

    pub fn push_canonical(&self, h: &mut CanonicalSha384Hasher) {
        h.push_u8(suite_id_byte(&self.suite));
        h.push_bytes(&self.ml_dsa_pk);
        h.push_bytes(&self.ed25519_pk);
    }

    pub fn constant_time_eq(&self, other: &Self) -> bool {
        self.suite == other.suite
            && constant_time_equal(&self.ml_dsa_pk, &other.ml_dsa_pk)
            && constant_time_equal(&self.ed25519_pk, &other.ed25519_pk)
    }

    pub fn verify(
        &self,
        domain: &[u8],
        message: &[u8],
        sig: &HybridSignature,
    ) -> Result<(), PqcError> {
        if self.suite != CRYPTO_SUITE_CNSA2 || sig.suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid signature suite mismatch",
            ));
        }
        let digest = sha384_domain(HYBRID_SIG_DOMAIN, &[domain, message]);

        let mldsa_pk_arr: MlDsaEncodedVk<MlDsa87> =
            self.ml_dsa_pk.as_slice().try_into().map_err(|_| {
                PqcError::new(PqcErrorCode::InvalidLength, "Invalid ML-DSA-87 public key")
            })?;
        let mldsa_vk = MlDsaVerifyingKey::<MlDsa87>::decode(&mldsa_pk_arr);
        let mldsa_sig_arr: MlDsaEncodedSig<MlDsa87> =
            sig.ml_dsa_sig.as_slice().try_into().map_err(|_| {
                PqcError::new(
                    PqcErrorCode::InvalidLength,
                    "Invalid ML-DSA-87 signature length",
                )
            })?;
        let mldsa_sig = MlDsaSignature::<MlDsa87>::decode(&mldsa_sig_arr).ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "ML-DSA-87 verification failed",
            )
        })?;
        if !mldsa_vk.verify_with_context(&digest, domain, &mldsa_sig) {
            return Err(PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "ML-DSA-87 verification failed",
            ));
        }

        let ed_pk_arr: [u8; 32] =
            self.ed25519_pk.as_slice().try_into().map_err(|_| {
                PqcError::new(PqcErrorCode::InvalidKey, "Ed25519 verification failed")
            })?;
        let ed_vk = Ed25519VerifyingKey::from_bytes(&ed_pk_arr).map_err(|_| {
            PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "Ed25519 verification failed",
            )
        })?;
        let ed_sig_arr: [u8; 64] = sig.ed25519_sig.as_slice().try_into().map_err(|_| {
            PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "Ed25519 verification failed",
            )
        })?;
        let ed_sig = Ed25519Signature::from_bytes(&ed_sig_arr);
        ed_vk.verify_strict(&digest, &ed_sig).map_err(|_| {
            PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "Ed25519 verification failed",
            )
        })?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridSignature {
    pub suite: String,
    pub ml_dsa_sig: Vec<u8>,
    pub ed25519_sig: Vec<u8>,
}

impl HybridSignature {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw
            .as_object()
            .ok_or_else(|| PqcError::new(PqcErrorCode::Serialization, "Invalid HybridSignature"))?;
        let suite = obj.get("suite").and_then(Value::as_str).unwrap_or("");
        if suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid signature suite mismatch",
            ));
        }
        let ml_dsa_sig = parse_byte_array(
            obj.get("ml_dsa_sig"),
            Some(MLDSA_87_SIG_LEN),
            "hybridSig.ml_dsa_sig",
            MLDSA_87_SIG_LEN,
        )?;
        let ed25519_sig = parse_byte_array(
            obj.get("ed25519_sig"),
            Some(64),
            "hybridSig.ed25519_sig",
            64,
        )?;
        Ok(Self {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            ml_dsa_sig,
            ed25519_sig,
        })
    }

    pub fn push_canonical(&self, h: &mut CanonicalSha384Hasher) {
        h.push_u8(suite_id_byte(&self.suite));
        h.push_bytes(&self.ml_dsa_sig);
        h.push_bytes(&self.ed25519_sig);
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HybridSigningKeySeed {
    pub suite: String,
    pub ml_dsa_seed: Vec<u8>,
    pub ed25519_seed: Vec<u8>,
}

impl Zeroize for HybridSigningKeySeed {
    fn zeroize(&mut self) {
        self.ml_dsa_seed.zeroize();
        self.ed25519_seed.zeroize();
    }
}

impl Drop for HybridSigningKeySeed {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for HybridSigningKeySeed {}

/// Hybrid signing keypair (`ML-DSA-87` + `Ed25519`).
#[derive(Clone)]
pub struct HybridSigningKeypair {
    ml_dsa_sk: MlDsaSigningKey<MlDsa87>,
    ed25519_sk: Ed25519SigningKey,
    ml_dsa_seed: [u8; 32],
    ed25519_seed: [u8; 32],
}

impl Zeroize for HybridSigningKeypair {
    fn zeroize(&mut self) {
        self.ml_dsa_seed.zeroize();
        self.ed25519_seed.zeroize();
    }
}

impl Drop for HybridSigningKeypair {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for HybridSigningKeypair {}

impl fmt::Debug for HybridSigningKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridSigningKeypair")
            .field("suite", &CRYPTO_SUITE_CNSA2)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl HybridSigningKeypair {
    pub fn generate() -> Result<Self, PqcError> {
        let ml_dsa_seed = random_bytes::<32>()?;
        let ed_seed = random_bytes::<32>()?;
        Self::from_seeds(*ml_dsa_seed, *ed_seed)
    }

    pub fn from_seeds(ml_dsa_seed: [u8; 32], ed25519_seed: [u8; 32]) -> Result<Self, PqcError> {
        let mut seed_wrap = ml_dsa::Seed::from(ml_dsa_seed);
        let ml_dsa_sk = MlDsaSigningKey::<MlDsa87>::from_seed(&seed_wrap);
        seed_wrap.as_mut_slice().zeroize();
        let ed25519_sk = Ed25519SigningKey::from_bytes(&ed25519_seed);
        Ok(Self {
            ml_dsa_sk,
            ed25519_sk,
            ml_dsa_seed,
            ed25519_seed,
        })
    }

    pub fn from_seed_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid HybridSigningKeySeed")
        })?;
        let suite = obj.get("suite").and_then(Value::as_str).unwrap_or("");
        if suite != CRYPTO_SUITE_CNSA2 {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "Hybrid signing seed suite mismatch",
            ));
        }
        let ml_vec = Zeroizing::new(parse_byte_array(
            obj.get("ml_dsa_seed"),
            Some(32),
            "seed.ml_dsa_seed",
            32,
        )?);
        let ed_vec = Zeroizing::new(parse_byte_array(
            obj.get("ed25519_seed"),
            Some(32),
            "seed.ed25519_seed",
            32,
        )?);
        let mut ml_arr = Zeroizing::new([0u8; 32]);
        ml_arr.copy_from_slice(&ml_vec);
        let mut ed_arr = Zeroizing::new([0u8; 32]);
        ed_arr.copy_from_slice(&ed_vec);
        Self::from_seeds(*ml_arr, *ed_arr)
    }

    pub fn export_seed_bundle(&self) -> HybridSigningKeySeed {
        HybridSigningKeySeed {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            ml_dsa_seed: self.ml_dsa_seed.to_vec(),
            ed25519_seed: self.ed25519_seed.to_vec(),
        }
    }

    pub fn verifying_key(&self) -> HybridVerifyingKey {
        HybridVerifyingKey {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            ml_dsa_pk: self.ml_dsa_sk.verifying_key().encode().to_vec(),
            ed25519_pk: self.ed25519_sk.verifying_key().to_bytes().to_vec(),
        }
    }

    pub fn sign(&self, domain: &[u8], message: &[u8]) -> Result<HybridSignature, PqcError> {
        let _rng_probe = random_bytes::<32>()?;
        let digest = sha384_domain(HYBRID_SIG_DOMAIN, &[domain, message]);
        let mut rng = UnwrapErr(SysRng);
        let ml_dsa_sig = self
            .ml_dsa_sk
            .expanded_key()
            .sign_randomized(&digest, domain, &mut rng)
            .map_err(|_| {
                PqcError::new(PqcErrorCode::SignatureInvalid, "ML-DSA-87 signing failed")
            })?;
        let ed_sig = self.ed25519_sk.sign(&digest);
        Ok(HybridSignature {
            suite: CRYPTO_SUITE_CNSA2.to_string(),
            ml_dsa_sig: ml_dsa_sig.encode().to_vec(),
            ed25519_sig: ed_sig.to_bytes().to_vec(),
        })
    }
}

// ── SLH-DSA-SHA2-256f Root Keypair & Verification ─────────────────────────────

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlhDsaRootVerifyingKey {
    pub profile: String,
    pub vk_bytes: Vec<u8>,
}

impl fmt::Debug for SlhDsaRootVerifyingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlhDsaRootVerifyingKey")
            .field("profile", &self.profile)
            .field("fingerprint_prefix", &encode_hex(&self.fingerprint()[..12]))
            .finish()
    }
}

impl SlhDsaRootVerifyingKey {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(
                PqcErrorCode::Serialization,
                "Invalid SlhDsaRootVerifyingKey",
            )
        })?;
        let profile = obj.get("profile").and_then(Value::as_str).unwrap_or("");
        if profile != SLH_DSA_PROFILE_256F {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "SLH-DSA profile mismatch",
            ));
        }
        let vk_bytes = parse_byte_array(
            obj.get("vk_bytes"),
            Some(SLHDSA_SHA2_256F_PK_LEN),
            "slhDsaVk.vk_bytes",
            SLHDSA_SHA2_256F_PK_LEN,
        )?;
        Ok(Self {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            vk_bytes,
        })
    }

    pub fn from_hex(hex: &str) -> Result<Self, PqcError> {
        let vk_bytes = decode_hex(hex, Some(SLHDSA_SHA2_256F_PK_LEN))?;
        Ok(Self {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            vk_bytes,
        })
    }

    pub fn to_hex(&self) -> String {
        encode_hex(&self.vk_bytes)
    }

    pub fn fingerprint(&self) -> [u8; SHA384_DIGEST_LEN] {
        sha384_domain(SLH_DSA_ROOT_DOMAIN, &[&self.vk_bytes])
    }

    pub fn constant_time_eq(&self, other: &Self) -> bool {
        self.profile == other.profile && constant_time_equal(&self.vk_bytes, &other.vk_bytes)
    }

    pub fn verify(
        &self,
        domain: &[u8],
        message: &[u8],
        sig: &SlhDsaRootSignature,
    ) -> Result<(), PqcError> {
        if self.profile != SLH_DSA_PROFILE_256F || sig.profile != SLH_DSA_PROFILE_256F {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "SLH-DSA profile mismatch",
            ));
        }
        let vk = SlhDsaVerifyingKey::<Sha2_256f>::try_from(self.vk_bytes.as_slice())
            .map_err(|_| PqcError::new(PqcErrorCode::InvalidKey, "SLH-DSA verification failed"))?;
        let parsed_sig =
            SlhDsaSignature::<Sha2_256f>::try_from(sig.sig_bytes.as_slice()).map_err(|_| {
                PqcError::new(
                    PqcErrorCode::SignatureInvalid,
                    "SLH-DSA verification failed",
                )
            })?;
        let digest = sha384_domain(SLH_DSA_ROOT_DOMAIN, &[domain, message]);
        vk.verify(&digest, &parsed_sig).map_err(|_| {
            PqcError::new(
                PqcErrorCode::SignatureInvalid,
                "SLH-DSA verification failed",
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlhDsaRootSignature {
    pub profile: String,
    pub sig_bytes: Vec<u8>,
}

impl SlhDsaRootSignature {
    pub fn from_value(raw: &Value) -> Result<Self, PqcError> {
        let obj = raw.as_object().ok_or_else(|| {
            PqcError::new(PqcErrorCode::Serialization, "Invalid SlhDsaRootSignature")
        })?;
        let profile = obj.get("profile").and_then(Value::as_str).unwrap_or("");
        if profile != SLH_DSA_PROFILE_256F {
            return Err(PqcError::new(
                PqcErrorCode::DowngradeRejected,
                "SLH-DSA signature profile mismatch",
            ));
        }
        let sig_bytes = parse_byte_array(
            obj.get("sig_bytes"),
            Some(SLHDSA_SHA2_256F_SIG_LEN),
            "slhDsaSig.sig_bytes",
            SLHDSA_SHA2_256F_SIG_LEN,
        )?;
        Ok(Self {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            sig_bytes,
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SlhDsaRootKeySeed {
    pub profile: String,
    pub seed_hex: String,
}

impl Zeroize for SlhDsaRootKeySeed {
    fn zeroize(&mut self) {
        self.seed_hex.zeroize();
    }
}

impl Drop for SlhDsaRootKeySeed {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// FIPS 205 SLH-DSA-SHA2-256f root signing keypair backed by a 96-byte seed bundle.
pub struct SlhDsaRootKeypair {
    seed: Zeroizing<[u8; SLHDSA_SHA2_256F_SEED_LEN]>,
    sk: SlhDsaSigningKey<Sha2_256f>,
}

impl ZeroizeOnDrop for SlhDsaRootKeypair {}

impl SlhDsaRootKeypair {
    pub fn generate() -> Result<Self, PqcError> {
        let seed = random_bytes::<SLHDSA_SHA2_256F_SEED_LEN>()?;
        Self::from_seed_bytes(&seed)
    }

    pub fn from_seed_hex(seed_hex: &str) -> Result<Self, PqcError> {
        let bytes = Zeroizing::new(decode_hex(seed_hex, Some(SLHDSA_SHA2_256F_SEED_LEN))?);
        let mut arr = Zeroizing::new([0u8; SLHDSA_SHA2_256F_SEED_LEN]);
        arr.copy_from_slice(&bytes);
        Self::from_seed_bytes(&arr)
    }

    fn from_seed_bytes(seed: &[u8; SLHDSA_SHA2_256F_SEED_LEN]) -> Result<Self, PqcError> {
        let sk = SlhDsaSigningKey::<Sha2_256f>::slh_keygen_internal(
            &seed[0..32],
            &seed[32..64],
            &seed[64..96],
        );
        Ok(Self {
            seed: Zeroizing::new(*seed),
            sk,
        })
    }

    pub fn export_seed_bundle(&self) -> SlhDsaRootKeySeed {
        SlhDsaRootKeySeed {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            seed_hex: encode_hex(&*self.seed),
        }
    }

    pub fn verifying_key(&self) -> SlhDsaRootVerifyingKey {
        SlhDsaRootVerifyingKey {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            vk_bytes: self.sk.as_ref().to_bytes().to_vec(),
        }
    }

    pub fn sign(&self, domain: &[u8], message: &[u8]) -> Result<SlhDsaRootSignature, PqcError> {
        let digest = sha384_domain(SLH_DSA_ROOT_DOMAIN, &[domain, message]);
        let sig = self
            .sk
            .try_sign(&digest)
            .map_err(|_| PqcError::new(PqcErrorCode::SignatureInvalid, "SLH-DSA signing failed"))?;
        Ok(SlhDsaRootSignature {
            profile: SLH_DSA_PROFILE_256F.to_string(),
            sig_bytes: sig.to_vec(),
        })
    }
}
