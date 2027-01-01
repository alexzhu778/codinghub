//! Strongly typed error definitions for `ovis-herdr-adapter-core`.
//!
//! Re-exports `AdapterError`, `HcError`, and `HcReplyError` from `ovis-herdr-core-proto`
//! and provides [`AdapterCoreError`] for typed conversions across layout, worktree, and RPC layers.

use thiserror::Error;

pub use ovis_herdr_core_proto::errors::{AdapterError, HcError, HcReplyError};
use ovis_herdr_env::error::WorktreeError;
use ovis_herdr_layout::LayoutError;

/// Maps an [`HcError`] into a herdr-compatible wire error code (`herdrCode`).
#[must_use]
pub fn herdr_code(error: &HcError, missing: &str) -> String {
    match error.kind.as_str() {
        "not_found" => missing.to_owned(),
        "blocked" => "agent_blocked".to_owned(),
        "unavailable" => "server_unavailable".to_owned(),
        "timeout" => "timeout".to_owned(),
        "closed" | "bad_hello" | "bad_frame" => "connect_failed".to_owned(),
        other => other.to_owned(),
    }
}

/// Strongly typed error enum for `ovis-herdr-adapter-core` operations.
#[derive(Debug, Error)]
pub enum AdapterCoreError {
    /// Structured adapter refusal with a stable wire code.
    #[error("{0}")]
    Adapter(#[from] AdapterError),

    /// Error returned by the underlying `herdr-core` RPC client.
    #[error("{0}")]
    Hc(#[from] HcError),

    /// Layout parsing, editing, or store error.
    #[error("{0}")]
    Layout(#[from] LayoutError),

    /// Git worktree inspection or mutation error.
    #[error("{0}")]
    Worktree(#[from] WorktreeError),

    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl AdapterCoreError {
    /// Converts this error into a wire-level `(code, message)` pair matching `adapter.ts`.
    #[must_use]
    pub fn to_wire(&self, missing: &str) -> (String, String) {
        match self {
            Self::Adapter(err) => (err.code.clone(), err.message.clone()),
            Self::Worktree(err) => (err.code().to_owned(), err.to_string()),
            Self::Hc(err) => (herdr_code(err, missing), err.message.clone()),
            Self::Layout(err) => match err {
                LayoutError::Core { kind, message } => {
                    let hc = HcError::new(kind.clone(), message.clone());
                    (herdr_code(&hc, missing), message.clone())
                }
                other => (other.code().to_owned(), other.message()),
            },
            Self::Json(err) => ("internal".to_owned(), err.to_string()),
        }
    }

    /// Converts this error into an [`AdapterError`].
    #[must_use]
    pub fn into_adapter_error(self, missing: &str) -> AdapterError {
        let (code, message) = self.to_wire(missing);
        AdapterError::new(code, message)
    }
}
