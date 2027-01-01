//! Error types for `ovis-core-status`.

use thiserror::Error;

/// Typed errors emitted by [`crate::StatusHub`] operations.
#[derive(Debug, Error)]
pub enum StatusError {
    /// Underlying filesystem I/O failure.
    #[error("status I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON parsing or serialization failure.
    #[error("status JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Session snapshot provider failed.
    #[error("session snapshot failed: {0}")]
    SnapshotFailed(String),

    /// Transcript read failed while checking post-Stop continuation.
    #[error("transcript read failed for {path}: {reason}")]
    TranscriptRead { path: String, reason: String },

    /// Invalid or empty pane identifier.
    #[error("invalid pane id: {0}")]
    InvalidPaneId(String),

    /// Operation attempted after the status hub was stopped.
    #[error("status hub is stopped")]
    Stopped,

    /// External provider or hook callback failure.
    #[error("status provider error: {0}")]
    Provider(String),
}

/// Crate result alias.
pub type Result<T> = std::result::Result<T, StatusError>;
