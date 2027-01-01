//! Typed error definitions for Layer 3 (`ovis-conv-dispatcher`).

use ovis_conv_normalize::{ConvNormalizeError, ConversationMetadata, ConversationSource};
use ovis_conv_pagination::ConvPaginationError;
use thiserror::Error;

/// Strong typed error enum for conversation dispatch, asset lookups, and watch coordination.
#[derive(Debug, Error)]
pub enum ConvDispatcherError {
    /// An unsupported or pruned engine name was passed to the dispatcher.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// A pane conversation or transcript is currently unavailable.
    #[error("conversation unavailable: {reason}")]
    Unavailable {
        reason: String,
        screen: Option<Box<ConversationMetadata>>,
        diagnostic: Option<String>,
        hint: Option<String>,
    },

    /// A recognized session has not written its first transcript record yet.
    #[error("conversation not started: {session_id} ({transcript_source})")]
    NotStarted {
        session_id: String,
        transcript_source: ConversationSource,
        identity: String,
    },

    /// The underlying history or cursor changed since the client's previous read.
    #[error("history changed")]
    HistoryChanged,

    /// A concurrent write or identity swap prevented an atomic read; caller should retry.
    #[error("conversation read pending")]
    ReadPending,

    /// Malformed `conversation-watch` request.
    #[error("invalid_conversation_watch: {0}")]
    InvalidWatch(String),

    /// Client attempted to watch an attached pane without attaching first.
    #[error("not_attached: {0}")]
    NotAttached(String),

    /// Client exceeded the maximum number of detached conversation watches.
    #[error("too_many_conversation_watches (limit {limit})")]
    TooManyWatches { limit: usize },

    /// Error propagated from Layer 1 (`ovis-conv-normalize`).
    #[error(transparent)]
    Normalize(#[from] ConvNormalizeError),

    /// Error propagated from Layer 2 (`ovis-conv-pagination`).
    #[error(transparent)]
    Pagination(#[from] ConvPaginationError),

    /// Underlying filesystem I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl ConvDispatcherError {
    /// Construct a simple `Unavailable` error with a reason string.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            screen: None,
            diagnostic: None,
            hint: None,
        }
    }

    /// Construct an `Unavailable` error carrying screen metadata.
    #[must_use]
    pub fn unavailable_with_screen(
        reason: impl Into<String>,
        screen: ConversationMetadata,
    ) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            screen: Some(Box::new(screen)),
            diagnostic: None,
            hint: None,
        }
    }

    /// Construct an `Unavailable` error carrying a diagnostic string.
    #[must_use]
    pub fn unavailable_with_diagnostic(
        reason: impl Into<String>,
        diagnostic: impl Into<String>,
    ) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            screen: None,
            diagnostic: Some(diagnostic.into()),
            hint: None,
        }
    }

    /// Construct a `NotStarted` error.
    #[must_use]
    pub fn not_started(
        session_id: impl Into<String>,
        transcript_source: ConversationSource,
        identity: Option<String>,
    ) -> Self {
        let session_id = session_id.into();
        let identity = identity.unwrap_or_else(|| session_id.clone());
        Self::NotStarted {
            session_id,
            transcript_source,
            identity,
        }
    }

    /// Map a Layer 2 `ConvPaginationError` into the closest dispatcher error variant.
    #[must_use]
    pub fn from_pagination(err: ConvPaginationError) -> Self {
        match err {
            ConvPaginationError::UnsupportedEngine(engine) => Self::UnsupportedEngine(engine),
            ConvPaginationError::HistoryChanged => Self::HistoryChanged,
            ConvPaginationError::ConversationReadPending => Self::ReadPending,
            ConvPaginationError::ConversationUnavailable { reason } => Self::unavailable(reason),
            other => Self::Pagination(other),
        }
    }

    /// Return the unavailability reason if this error is `Unavailable`.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason, .. } => Some(reason.as_str()),
            Self::Pagination(ConvPaginationError::ConversationUnavailable { reason }) => {
                Some(reason.as_str())
            }
            _ => None,
        }
    }
}

/// Convenience result alias for `ovis-conv-dispatcher`.
pub type Result<T> = std::result::Result<T, ConvDispatcherError>;
