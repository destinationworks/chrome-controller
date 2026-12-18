//! Error types shared across CNSA 2.0 PQC IPC, Native Messaging host, MCP, watchdog, and relay.

use std::fmt;
use thiserror::Error;

/// Fail-closed cryptographic or policy error codes matching the wire protocol contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PqcErrorCode {
    DowngradeRejected,
    SignatureInvalid,
    DecryptFailed,
    InvalidKey,
    InvalidLength,
    PolicyViolation,
    SequenceMismatch,
    Serialization,
}

impl PqcErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DowngradeRejected => "downgrade_rejected",
            Self::SignatureInvalid => "signature_invalid",
            Self::DecryptFailed => "decrypt_failed",
            Self::InvalidKey => "invalid_key",
            Self::InvalidLength => "invalid_length",
            Self::PolicyViolation => "policy_violation",
            Self::SequenceMismatch => "sequence_mismatch",
            Self::Serialization => "serialization",
        }
    }
}

/// Fail-closed cryptographic or policy error raised by the CNSA 2.0 IPC layer.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct PqcError {
    pub code: PqcErrorCode,
    pub message: String,
}

impl PqcError {
    pub fn new(code: PqcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Why an IPC round-trip failed.
///
/// Only [`IpcFailureKind::Unavailable`] proves the request never reached the host;
/// [`IpcFailureKind::Timeout`] and [`IpcFailureKind::Protocol`] mean the request may
/// already have executed in Chrome and must never be replayed over the HTTP relay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcFailureKind {
    Unavailable,
    Timeout,
    Protocol,
}

impl fmt::Display for IpcFailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("unavailable"),
            Self::Timeout => f.write_str("timeout"),
            Self::Protocol => f.write_str("protocol"),
        }
    }
}

/// Transport-layer failure returned by the Native Messaging IPC client.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct IpcError {
    pub kind: IpcFailureKind,
    pub message: String,
}

impl IpcError {
    pub fn new(kind: IpcFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(IpcFailureKind::Unavailable, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(IpcFailureKind::Timeout, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(IpcFailureKind::Protocol, message)
    }
}

/// Host rejection error (`{ success: false }`), never replayed over the HTTP relay.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("{message}")]
pub struct HostRejectedError {
    pub message: String,
}

impl HostRejectedError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Top-level command execution error across IPC, host rejection, relay, and validation.
#[derive(Debug, Error)]
pub enum ControllerError {
    #[error(transparent)]
    Ipc(#[from] IpcError),
    #[error(transparent)]
    HostRejected(#[from] HostRejectedError),
    #[error(transparent)]
    Pqc(#[from] PqcError),
    #[error("{0}")]
    InvalidInput(String),
    #[error("Request aborted: {0}")]
    Aborted(String),
    #[error("{0}")]
    Relay(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
}
