//! Strongly-typed error definitions for `ovis-grok-omp-acp-readers`.

use thiserror::Error;

/// Unified error type returned across Grok, OpenCode, OMP, Skills, Commands, and ACP readers.
#[derive(Debug, Error)]
pub enum ReaderError {
    /// Grok transcript or ACP update stream cannot be reconstructed cleanly.
    #[error("Grok history cannot be reconstructed")]
    GrokUnavailable,

    /// The conversation's transcript changed (e.g., rewind or replay generation changed) and cursor is stale.
    #[error("the conversation's transcript changed; reload it from its newest turns")]
    HistoryChanged,

    /// The underlying conversation archive or transcript is unreadable.
    #[error("{0}")]
    ConversationUnavailable(String),

    /// A concurrent read detected a partial/pending write or file identity swap.
    #[error("The conversation could not be read; try again shortly.")]
    ConversationReadPending,

    /// The requested engine is not in the 9 supported engines.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// Caller passed an invalid argument, empty path, or malformed identifier.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Invalid or malformed configuration file encountered during discovery.
    #[error("invalid config: {0}")]
    InvalidConfig(String),

    /// Terminal submit state changed unexpectedly (mirrors `HerdrError("submit_changed", ...)`).
    #[error("submit_changed: {0}")]
    SubmitChanged(String),

    /// Sender is no longer allowed to type into the pane (mirrors `HerdrError("cancelled", ...)`).
    #[error("cancelled: {0}")]
    Cancelled(String),

    /// Command scan or file pool operation timed out or was cancelled (mirrors `FileBusyError`).
    #[error("file busy: {0}")]
    FileBusy(String),

    /// Filesystem I/O failure.
    #[error("I/O error{}: {source}", path.as_deref().map(|p| format!(" at '{p}'")).unwrap_or_default())]
    Io {
        path: Option<String>,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ReaderError {
    /// Helper to attach an optional path context to an `std::io::Error`.
    #[must_use]
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Returns the Herdr-compatible error code if this is a submit/cancel error.
    #[must_use]
    pub fn herdr_code(&self) -> Option<&'static str> {
        match self {
            Self::SubmitChanged(_) => Some("submit_changed"),
            Self::Cancelled(_) => Some("cancelled"),
            _ => None,
        }
    }
}
