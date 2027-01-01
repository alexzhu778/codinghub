//! Strongly typed errors for `ovis-codex-live-reader`.

use ovis_codex_rollout_parser::CodexRolloutError;
use ovis_codex_session_store::CodexSessionStoreError;
use ovis_herdr_client::HerdrError;
use thiserror::Error;

/// Error type for Layer 3 live Codex reading, process discovery, and transcript resolution.
#[derive(Debug, Error)]
pub enum CodexLiveReaderError {
    /// Underlying Layer 1 rollout parser or path boundary error.
    #[error(transparent)]
    Rollout(#[from] CodexRolloutError),

    /// Underlying Layer 2 session store or matching error.
    #[error(transparent)]
    SessionStore(#[from] CodexSessionStoreError),

    /// Error returned by the Herdr pane/agent probe.
    #[error("herdr error ({code}): {message}")]
    Herdr {
        /// Herdr protocol error code (e.g. `agent_not_found`, `pane_not_found`).
        code: String,
        /// Human-readable diagnostic message.
        message: String,
    },

    /// The Codex thread store changed while being read (`CodexStoreChanged`).
    #[error("codex store changed: {0}")]
    StoreChanged(String),

    /// Filesystem I/O failure on a rollout or store path.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path that triggered the I/O failure.
        path: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// A rollout's scanned text exceeded the configured `HISTORY_TEXT` cap.
    #[error("{path} keeps more text than is kept (limit {limit} bytes)")]
    HistoryTextExceeded {
        /// Path of the rollout that exceeded the cap.
        path: String,
        /// Configured byte/character limit.
        limit: usize,
    },

    /// Invalid or malformed input argument.
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

impl From<HerdrError> for CodexLiveReaderError {
    fn from(err: HerdrError) -> Self {
        Self::Herdr {
            code: err.code,
            message: err.message,
        }
    }
}

/// Convenience result alias for `ovis-codex-live-reader`.
pub type Result<T> = std::result::Result<T, CodexLiveReaderError>;
