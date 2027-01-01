//! Strongly typed error definitions for `ovis-kimi-grok-stores`.

use std::path::PathBuf;

use ovis_conversation_and_ledgers::conversation_shared::OpenBoundError;
use thiserror::Error;

/// Errors returned by Kimi/Grok store readers, SQLite snapshot readers, and
/// transcript turn scanners.
#[derive(Debug, Error)]
pub enum StoreError {
    /// A caller supplied an invalid parameter (empty/relative path, invalid PID,
    /// malformed session ID, out-of-range limit, etc.).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// The requested engine or transcript stream source is outside the 9 supported
    /// engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`,
    /// `zcode`).
    #[error("unsupported engine or stream source: {0}")]
    UnsupportedEngine(String),

    /// Input data violated the expected format (invalid JSON, truncated `lsof`
    /// output, invalid `active_sessions.json` record, etc.).
    #[error("invalid format: {0}")]
    InvalidFormat(String),

    /// A live SQLite database could not be safely read from an immutable handle
    /// or private snapshot copy (symlink, non-file, size cap exceeded, concurrent
    /// mutation, missing/extra side files, or opener failure).
    #[error("sqlite snapshot unavailable: {0}")]
    SnapshotUnavailable(String),

    /// Multiple sessions or processes matched ambiguously and failed closed.
    #[error("ambiguous session: {0}")]
    AmbiguousSession(String),

    /// Bound-file verification failed (e.g., directory swap around file open).
    #[error("bound file check failed: {0}")]
    OpenBound(#[from] OpenBoundError),

    /// A filesystem or OS I/O operation failed.
    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" at {}", p.display())).unwrap_or_default())]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },

    /// The injected SQLite opener/reader callback reported a failure.
    #[error("database read failed: {0}")]
    DatabaseRead(String),
}

impl StoreError {
    /// Construct an I/O error with an associated filesystem path.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Construct an I/O error without an associated path.
    #[must_use]
    pub fn io_no_path(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }
}
