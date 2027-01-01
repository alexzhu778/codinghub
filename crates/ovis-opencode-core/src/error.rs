//! Strongly-typed errors for `ovis-opencode-core`.

use thiserror::Error;

/// Errors returned by OpenCode store, native runtime, and prompt state operations.
#[derive(Debug, Error)]
pub enum OpenCodeError {
    /// Session ID did not match `^ses_[A-Za-z0-9]{1,64}$`.
    #[error("invalid OpenCode session id: {0}")]
    InvalidSessionId(String),

    /// Message ID did not match `^msg_[A-Za-z0-9]{1,64}(?:_\\d{1,12}){0,8}$`.
    #[error("invalid OpenCode message id: {0}")]
    InvalidMessageId(String),

    /// Tool or image reference did not match the expected OpenCode format.
    #[error("invalid OpenCode reference: {0}")]
    InvalidRef(String),

    /// Engine is outside the 9 supported engines.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// Store is missing, corrupt, or lacks required OpenCode tables/columns.
    #[error("OpenCode store unavailable: {0}")]
    StoreUnavailable(String),

    /// Store is locked or busy past the configured busy timeout.
    #[error("OpenCode store busy: {0}")]
    StoreBusy(String),

    /// Unexpected store query error.
    #[error("OpenCode store query failed: {0}")]
    StoreQuery(String),

    /// Session was not found in the store.
    #[error("OpenCode session not found: {0}")]
    SessionNotFound(String),

    /// Requested pagination cursor no longer matches the session history.
    #[error("OpenCode session history changed")]
    HistoryChanged,

    /// Pagination cursor was malformed or out of bounds.
    #[error("invalid OpenCode cursor: {0}")]
    InvalidCursor(String),

    /// OpenCode background HTTP service is unavailable or failed verification.
    #[error("OpenCode service unavailable: {0}")]
    ServiceUnavailable(String),

    /// OpenCode background HTTP service returned a non-2xx status.
    #[error("OpenCode service returned HTTP {status}: {message}")]
    ServiceHttp { status: u16, message: String },

    /// Native reply timed out after submission; delivery is unknown.
    #[error("OpenCode reply unconfirmed: {0}")]
    ReplyUnconfirmed(String),

    /// Prompt or form changed or was already settled before the answer arrived.
    #[error("OpenCode prompt changed: {0}")]
    PromptChanged(String),

    /// Caller submitted an invalid answer payload or step navigation request.
    #[error("invalid OpenCode answer: {0}")]
    InvalidAnswer(String),

    /// Snapshot or host RPC failed.
    #[error("OpenCode host RPC failed: {0}")]
    HostRpc(String),

    /// Filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization/deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
