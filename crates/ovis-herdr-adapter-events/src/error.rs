//! Strongly typed error definitions for `ovis-herdr-adapter-events`.

use ovis_herdr_adapter_core::{herdr_code, AdapterCoreError, AdapterError, HcError};
use thiserror::Error;

/// Strongly typed error enum for `ovis-herdr-adapter-events`.
#[derive(Debug, Error)]
pub enum AdapterEventsError {
    /// Error propagated from `ovis-herdr-adapter-core`.
    #[error("{0}")]
    Core(#[from] AdapterCoreError),

    /// Structured adapter refusal with a stable wire code.
    #[error("{0}")]
    Adapter(#[from] AdapterError),

    /// Error returned by `herdr-core` RPC or stream open/close.
    #[error("{0}")]
    Hc(#[from] HcError),

    /// An incoming `hc` event stream line exceeded [`crate::EVENT_LINE_BYTES`].
    #[error("hc event line exceeds {limit} bytes (observed {observed} bytes)")]
    EventLineTooLong { limit: usize, observed: usize },

    /// Malformed or non-JSON event frame received on `hc`'s event stream.
    #[error("invalid hc event frame: {detail}")]
    InvalidEventFrame { detail: String },

    /// The `hc` event stream closed unexpectedly and requires resync.
    #[error("hc event stream closed")]
    StreamClosed,

    /// Another Ovis adapter is already listening on the target socket path.
    #[error(
        "Another Ovis owns this state directory: the herdr-core socket is still listening ({socket_path})"
    )]
    SocketAlreadyListening { socket_path: String },

    /// Writing or ending a client socket connection failed.
    #[error("socket write failed: {detail}")]
    WriteFailed { detail: String },

    /// I/O error (e.g. probing or removing a stale socket file).
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl AdapterEventsError {
    /// Converts this error into a wire-level `(code, message)` pair matching `adapter.ts`.
    #[must_use]
    pub fn to_wire(&self) -> (String, String) {
        match self {
            Self::Core(err) => err.to_wire("pane_not_found"),
            Self::Adapter(err) => (err.code.clone(), err.message.clone()),
            Self::Hc(err) => (herdr_code(err, "pane_not_found"), err.message.clone()),
            Self::EventLineTooLong { limit, .. } => (
                "bad_frame".to_owned(),
                format!("hc event line exceeds {limit} bytes"),
            ),
            Self::InvalidEventFrame { detail } => ("bad_frame".to_owned(), detail.clone()),
            Self::StreamClosed => (
                "connect_failed".to_owned(),
                "hc event stream closed".to_owned(),
            ),
            Self::SocketAlreadyListening { .. } => ("connect_failed".to_owned(), self.to_string()),
            Self::WriteFailed { detail } => ("write_failed".to_owned(), detail.clone()),
            Self::Io(err) => ("internal".to_owned(), err.to_string()),
            Self::Json(err) => ("internal".to_owned(), err.to_string()),
        }
    }
}
