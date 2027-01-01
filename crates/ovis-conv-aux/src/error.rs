use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationNotStarted, ConversationReadPending, ConversationUnavailable, HistoryChanged,
};
use ovis_herdr_client::client::HerdrError;
use thiserror::Error;

/// Unified typed error enum for `ovis-conv-aux` operations.
#[derive(Debug, Error)]
pub enum ConvAuxError {
    #[error("conversation unavailable: {0}")]
    ConversationUnavailable(Box<ConversationUnavailable>),

    #[error("conversation not started: {}", .0.session_id)]
    ConversationNotStarted(Box<ConversationNotStarted>),

    #[error("conversation read pending")]
    ConversationReadPending(#[from] ConversationReadPending),

    #[error("conversation history changed")]
    HistoryChanged(#[from] HistoryChanged),

    #[error("herdr error ({code}): {message}", code = .0.code, message = .0.message)]
    Herdr(Box<HerdrError>),

    #[error("model change failed: {0}")]
    ModelChangeFailed(String),

    #[error("file busy")]
    FileBusy,

    #[error("agy unavailable: {0}")]
    AgyUnavailable(String),

    #[error("snapshot unavailable: {0}")]
    SnapshotUnavailable(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("internal error: {0}")]
    Internal(String),
}

impl From<ConversationUnavailable> for ConvAuxError {
    fn from(err: ConversationUnavailable) -> Self {
        Self::ConversationUnavailable(Box::new(err))
    }
}

impl From<ConversationNotStarted> for ConvAuxError {
    fn from(err: ConversationNotStarted) -> Self {
        Self::ConversationNotStarted(Box::new(err))
    }
}

impl From<HerdrError> for ConvAuxError {
    fn from(err: HerdrError) -> Self {
        Self::Herdr(Box::new(err))
    }
}

/// Convenience result alias for `ovis-conv-aux`.
pub type Result<T> = std::result::Result<T, ConvAuxError>;
