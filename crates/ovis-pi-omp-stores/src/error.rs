use thiserror::Error;

use crate::pi_session_label::PiLabel;

/// Reason a Pi session metadata read was rejected as busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataBusyReason {
    Read,
    Queue,
    Stopped,
}

/// Strongly typed error returned by `ovis-pi-omp-stores` operations.
#[derive(Debug, Error)]
pub enum StoreError {
    /// An invalid argument or parameter was supplied by the caller.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// An engine outside the 9 supported Ovis engines was requested.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// A file, JSON record, socket reply, or protocol payload had an invalid format.
    #[error("invalid format: {0}")]
    InvalidFormat(String),

    /// Filesystem I/O failed while reading a store, transcript, or metadata file.
    #[error("io error for {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// Communication with a Pi extension bridge failed or returned an unexpected payload.
    #[error("bridge error: {0}")]
    Bridge(String),

    /// Process inspection or probe execution failed.
    #[error("process error: {0}")]
    Process(String),

    /// The prompt changed before the answer could be submitted (HTTP 409).
    #[error("prompt_changed: {0}")]
    PromptChanged(String),

    /// The user's answer payload was invalid for the current question (HTTP 400).
    #[error("invalid_answer: {0}")]
    InvalidAnswer(String),

    /// The Pi bridge did not confirm the submitted answer in time (HTTP 504).
    #[error("bridge_unconfirmed: {0}")]
    BridgeUnconfirmed(String),

    /// `pi-ask` rejected the submitted answer (HTTP 502).
    #[error("reply_failed: {0}")]
    ReplyFailed(String),

    /// Pi session metadata reader is busy, saturated, or stopped.
    #[error("Pi sessions could not be read right now ({0:?}). Try again.")]
    MetadataBusy(MetadataBusyReason),

    /// Pi session metadata read exceeded its deadline, optionally preserving a validated header.
    #[error("Pi session metadata read timed out")]
    MetadataDeadline { partial: Option<Box<PiLabel>> },
}

/// Convenience result alias for `ovis-pi-omp-stores`.
pub type Result<T> = std::result::Result<T, StoreError>;
