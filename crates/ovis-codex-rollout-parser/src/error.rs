//! Strongly typed errors for `ovis-codex-rollout-parser`.

use std::path::PathBuf;

use ovis_conversation_and_ledgers::conversation_shared::{ConversationReadPending, OpenBoundError};
use thiserror::Error;

/// Errors returned by Codex rollout parsing and filesystem operations.
#[derive(Debug, Error)]
pub enum CodexRolloutError {
    /// A bound file was replaced by another inode while reading; callers should retry.
    #[error("the conversation could not be read; try again shortly")]
    Pending,

    /// An underlying filesystem I/O error.
    #[error("I/O error accessing {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A rollout's first line (`session_meta`) exceeded the 256 KiB header read cap.
    #[error("rollout header in {path} exceeded {max_bytes} bytes")]
    HeaderTooLong { path: PathBuf, max_bytes: usize },

    /// The first line of a rollout file was not valid JSON.
    #[error("invalid JSON in rollout header of {path}: {source}")]
    InvalidHeaderJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    /// A file path was a symlink or non-regular file where a regular file was required.
    #[error("path {path} is not a regular file")]
    NonRegularFile { path: PathBuf },
}

/// Convenience result alias for this crate.
pub type Result<T> = std::result::Result<T, CodexRolloutError>;

impl CodexRolloutError {
    #[must_use]
    pub fn from_open_bound(path: PathBuf, err: OpenBoundError) -> Self {
        match err {
            OpenBoundError::Pending(_) => Self::Pending,
            OpenBoundError::Io(source) => Self::Io { path, source },
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
}

impl From<ConversationReadPending> for CodexRolloutError {
    fn from(_: ConversationReadPending) -> Self {
        Self::Pending
    }
}
