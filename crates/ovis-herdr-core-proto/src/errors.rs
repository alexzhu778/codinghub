//! Error types for the herdr-core protocol and adapter layers.
//!
//! Ported from `server/herdr-core/errors.ts` and `server/herdr-core/connection.ts`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Structured adapter error with a stable machine-readable `code`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct AdapterError {
    pub code: String,
    pub message: String,
}

impl AdapterError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// An error from `HcConnection`: either a local transport/protocol/timeout/cancel failure
/// (`is_reply == false`) or a JSON-RPC error reply from the core (`is_reply == true`,
/// corresponding to `HcReplyError` in TypeScript).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct HcError {
    /// hc's stable `data.kind` (`not_found`, `blocked`, `unavailable`, ...), or this side's own
    /// (`closed`, `timeout`, `bad_frame`, `bad_hello`, `cancelled`).
    pub kind: String,
    pub message: String,
    /// `true` when returned by the core as a JSON-RPC error (`HcReplyError`); `false` for local failures.
    pub is_reply: bool,
}

impl HcError {
    #[must_use]
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            is_reply: false,
        }
    }

    #[must_use]
    pub fn reply(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            is_reply: true,
        }
    }

    #[must_use]
    pub const fn is_reply(&self) -> bool {
        self.is_reply
    }
}

/// An error answer from the core, rather than a local failure to receive the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{message}")]
pub struct HcReplyError {
    pub kind: String,
    pub message: String,
}

impl HcReplyError {
    #[must_use]
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl From<HcReplyError> for HcError {
    fn from(value: HcReplyError) -> Self {
        Self::reply(value.kind, value.message)
    }
}
