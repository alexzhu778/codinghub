//! Strongly typed errors for `ovis-copilot-reader`.

use std::path::PathBuf;

use ovis_conversation_and_ledgers::conversation_shared::{ConversationUnavailable, OpenBoundError};
use thiserror::Error;

/// Errors returned by Copilot transcript, store, and file-opening operations.
#[derive(Debug, Error)]
pub enum CopilotReaderError {
    /// Transcript parsing or validation failed with a structured availability reason.
    #[error(transparent)]
    ConversationUnavailable(#[from] Box<ConversationUnavailable>),

    /// File-binding verification failed while opening a transcript.
    #[error(transparent)]
    OpenBound(#[from] OpenBoundError),

    /// Target path is not canonical (e.g., symlink or non-normalized segments).
    #[error("Copilot transcript path is not canonical: {path}")]
    NonCanonicalPath { path: PathBuf },

    /// Opened descriptor is not a regular file matching the canonical path's `(dev, ino)`.
    #[error("Copilot transcript is not a regular canonical file: {path}")]
    NotRegularCanonicalFile { path: PathBuf },

    /// First line (`session.start` header) is incomplete or missing a terminating newline.
    #[error("Copilot transcript header is incomplete: {path}")]
    IncompleteTranscriptHeader { path: PathBuf },

    /// First line is not a `session.start` record matching the session directory UUID.
    #[error("Copilot transcript header does not match its session: {path}")]
    HeaderSessionMismatch { path: PathBuf },

    /// Underlying JSON decoding error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Underlying UTF-8 decoding error.
    #[error("UTF-8 error: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),

    /// Underlying filesystem or OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<ConversationUnavailable> for CopilotReaderError {
    fn from(value: ConversationUnavailable) -> Self {
        Self::ConversationUnavailable(Box::new(value))
    }
}

impl CopilotReaderError {
    /// Constructs a [`Self::ConversationUnavailable`] error with the given reason string.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::ConversationUnavailable(Box::new(ConversationUnavailable::new(
            reason, None, None, None,
        )))
    }

    /// Returns the `ConversationUnavailable` reason string if this is an unavailable error.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::ConversationUnavailable(err) => Some(err.reason.as_str()),
            _ => None,
        }
    }
}
