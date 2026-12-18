//! CNSA 2.0 / Post-Quantum Cryptography (PQC) IPC transport and policy verification.
//!
//! Wire-compatible companion to `secure-clipboard-mcp` and `Chrome Extension` host IPC:
//! - SHA-384 canonical length-prefixed transcript hashing, HMAC-SHA384, HKDF-SHA384
//! - AES-256-GCM AEAD with explicit header AAD binding (`scm-blob-aad-v1`)
//! - Hybrid KEM: ML-KEM-1024 (FIPS 203) + X25519 (RFC 7748) via HKDF-SHA384
//! - Hybrid Signatures: ML-DSA-87 (FIPS 204) + strict Ed25519 (RFC 8032)
//! - Stateless Hash-Based Root Signatures: SLH-DSA-SHA2-256f (FIPS 205)
//! - Dual-signed Policy Manifests with monotonic anti-downgrade & anti-replay

pub mod policy;
pub mod primitives;
pub mod session;
pub mod store;

#[cfg(test)]
mod tests;

pub use policy::*;
pub use primitives::*;
pub use session::*;
pub use store::*;
