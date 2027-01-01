//! Strongly typed errors for `ovis-approvals-codex`.

use thiserror::Error;

/// Errors returned by `ovis-approvals-codex` operations.
#[derive(Debug, Error)]
pub enum CodexApprovalsError {
    /// Underlying filesystem or I/O error.
    #[error("I/O error{}: {source}", path.as_deref().map(|p| format!(" at {p}")).unwrap_or_default())]
    Io {
        path: Option<String>,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Shell quoting failed while building a launcher script.
    #[error("shell quoting failed: {0}")]
    ShellQuote(String),

    /// Socket path does not satisfy the plain Unix path constraints.
    #[error("invalid socket path: {0}")]
    InvalidSocketPath(String),

    /// Launch parent folder is not private to the current user.
    #[error("untrusted launch folder: {0}")]
    UntrustedFolder(String),

    /// Codex version is outside the measured server range.
    #[error("unsupported Codex version: {0}")]
    UnsupportedVersion(String),

    /// Launch arguments contain an unknown flag, subcommand, or missing flag value.
    #[error("unsupported Codex launch arguments")]
    UnsupportedArgs,

    /// Approval method is not supported by the Codex approval protocol.
    #[error("unsupported approval method: {0}")]
    UnsupportedMethod(String),

    /// Decision label does not match an allowed Codex decision whitelist entry.
    #[error("invalid approval decision label: {0}")]
    InvalidDecision(String),

    /// Connection to the Codex app server is closed.
    #[error("Codex app-server connection is closed")]
    ConnectionClosed,

    /// Referenced pane, launch, or operation was not found.
    #[error("not found: {0}")]
    NotFound(String),
}

impl CodexApprovalsError {
    /// Creates an [`Self::Io`] error with an optional path context.
    #[must_use]
    pub fn io(path: Option<String>, source: std::io::Error) -> Self {
        Self::Io { path, source }
    }
}
