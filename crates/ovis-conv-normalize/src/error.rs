//! Strongly typed errors for conversation normalization, metadata parsing,
//! revision tracking, and transcript stream decoding.

use std::path::PathBuf;

use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationReadPending, ConversationUnavailable, HistoryChanged, OpenBoundError,
};
use thiserror::Error;

/// Errors returned by `ovis-conv-normalize` operations.
#[derive(Debug, Error)]
pub enum ConvNormalizeError {
    /// Engine name is not one of the 9 supported engines.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// Conversation or stream source identifier is not supported.
    #[error("unsupported conversation source: {0}")]
    UnsupportedSource(String),

    /// Session identifier is not a valid UUID.
    #[error("invalid session id: {0}")]
    InvalidSessionId(String),

    /// Transcript is unavailable (missing, unreadable, or branch unreadable).
    #[error("conversation unavailable: {reason}")]
    TranscriptUnavailable { reason: String },

    /// Concurrent or unverified transcript read; caller should retry shortly.
    #[error("the conversation could not be read; try again shortly")]
    ReadPending,

    /// Transcript history identity or cursor changed; caller must reload from newest turns.
    #[error("the conversation's transcript changed; reload it from its newest turns")]
    HistoryChanged,

    /// Filesystem I/O failure.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Underlying engine parser error.
    #[error("{source_kind} parser error: {message}")]
    Parser {
        source_kind: String,
        message: String,
    },
}

impl From<HistoryChanged> for ConvNormalizeError {
    fn from(_: HistoryChanged) -> Self {
        Self::HistoryChanged
    }
}

impl From<ConversationReadPending> for ConvNormalizeError {
    fn from(_: ConversationReadPending) -> Self {
        Self::ReadPending
    }
}

impl From<ConversationUnavailable> for ConvNormalizeError {
    fn from(err: ConversationUnavailable) -> Self {
        Self::TranscriptUnavailable { reason: err.reason }
    }
}

impl ConvNormalizeError {
    /// Wraps an [`OpenBoundError`] with the path being opened.
    #[must_use]
    pub fn from_open_bound(path: PathBuf, err: OpenBoundError) -> Self {
        match err {
            OpenBoundError::Pending(_) => Self::ReadPending,
            OpenBoundError::Io(source) => Self::Io { path, source },
        }
    }
}
