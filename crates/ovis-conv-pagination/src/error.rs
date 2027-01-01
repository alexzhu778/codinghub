//! Strong typed error enum for Layer 2 (`ovis-conv-pagination`).

use std::path::PathBuf;

use ovis_conv_normalize::ConvNormalizeError;
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationReadPending, ConversationUnavailable, HistoryChanged, OpenBoundError,
};
use thiserror::Error;

/// Errors returned by pagination, incremental reading, reset state transitions,
/// and delta computation in `ovis-conv-pagination`.
#[derive(Debug, Error)]
pub enum ConvPaginationError {
    /// The transcript's history identity, floor, or byte range changed such that a
    /// client cursor (`before`, `since`, `from`) is no longer valid.
    #[error("the conversation's transcript changed; reload it from its newest turns")]
    HistoryChanged,

    /// The transcript or one of its required backing files is unavailable or unreadable.
    #[error("{reason}")]
    ConversationUnavailable { reason: String },

    /// A concurrent file replacement, symlink race, or unsettled write requires retrying shortly.
    #[error("The conversation could not be read; try again shortly.")]
    ConversationReadPending,

    /// Underlying Layer 1 normalization / parsing error.
    #[error(transparent)]
    Normalize(#[from] ConvNormalizeError),

    /// Filesystem I/O failure on a specific path.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Attempted to use a pruned or unknown engine/source.
    #[error("unsupported engine or conversation source: {0}")]
    UnsupportedEngine(String),

    /// Malformed or out-of-range pagination cursor.
    #[error("invalid cursor: {0}")]
    InvalidCursor(String),

    /// Serialization or budget estimation error.
    #[error("serialization error: {0}")]
    Serialization(String),
}

impl ConvPaginationError {
    /// Constructs a `ConversationUnavailable` error with the given reason string.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::ConversationUnavailable {
            reason: reason.into(),
        }
    }

    /// Returns `true` if this error represents `HistoryChanged`.
    #[must_use]
    pub const fn is_history_changed(&self) -> bool {
        matches!(self, Self::HistoryChanged)
    }

    /// Returns `true` if this error represents `ConversationReadPending`.
    #[must_use]
    pub const fn is_read_pending(&self) -> bool {
        matches!(self, Self::ConversationReadPending)
    }

    /// Returns the `ConversationUnavailable` reason, if this error is unavailable.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::ConversationUnavailable { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

impl From<HistoryChanged> for ConvPaginationError {
    fn from(_: HistoryChanged) -> Self {
        Self::HistoryChanged
    }
}

impl From<ConversationReadPending> for ConvPaginationError {
    fn from(_: ConversationReadPending) -> Self {
        Self::ConversationReadPending
    }
}

impl From<ConversationUnavailable> for ConvPaginationError {
    fn from(value: ConversationUnavailable) -> Self {
        Self::ConversationUnavailable {
            reason: value.reason,
        }
    }
}

impl From<OpenBoundError> for ConvPaginationError {
    fn from(value: OpenBoundError) -> Self {
        match value {
            OpenBoundError::Pending(_) => Self::ConversationReadPending,
            OpenBoundError::Io(_) => Self::unavailable("transcript_missing"),
        }
    }
}
