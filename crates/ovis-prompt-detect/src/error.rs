//! Strongly typed error definitions for `ovis-prompt-detect`.

use thiserror::Error;

/// Errors returned by prompt detection, screen parsing, and backend queries.
#[derive(Debug, Error)]
pub enum PromptDetectError {
    /// An engine outside the 9 supported engines was explicitly requested.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// Requested pane was not present in the current session snapshot.
    #[error("pane {0} not found")]
    PaneNotFound(String),

    /// Caller supplied an invalid parameter (e.g. empty pane id or malformed input).
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Operation was aborted before completion.
    #[error("prompt detection aborted")]
    Aborted,

    /// Read was overtaken by a newer read or session change.
    #[error("prompt read is stale")]
    Stale,

    /// OpenCode prompt/service error.
    #[error("opencode error: {0}")]
    OpenCode(String),

    /// Underlying backend or host adapter failure.
    #[error("backend error: {0}")]
    Backend(String),

    /// I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
