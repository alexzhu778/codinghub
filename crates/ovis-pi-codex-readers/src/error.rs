//! Strongly-typed error definitions for `ovis-pi-codex-readers`.

use std::path::PathBuf;
use thiserror::Error;

/// Unified error type returned by fallible operations in `ovis-pi-codex-readers`.
#[derive(Debug, Error)]
pub enum Error {
    /// Filesystem or operating-system I/O failure.
    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" at {}", p.display())).unwrap_or_default())]
    Io {
        /// Path associated with the I/O failure, if known.
        path: Option<PathBuf>,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Caller supplied an invalid argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Input record, JSON document, timestamp, or schema is malformed.
    #[error("invalid format: {0}")]
    InvalidFormat(String),

    /// Configured entry count, byte size, or metadata retention budget was exceeded.
    #[error("budget exceeded: {0}")]
    BudgetExceeded(String),

    /// Transcript or file changed concurrently, failed a bound-file identity check,
    /// or ended with an incomplete record.
    #[error("read pending: {0}")]
    ReadPending(String),

    /// Parent pointer chain formed a cycle.
    #[error("cyclic branch: {0}")]
    CyclicBranch(String),

    /// Injected dependency or upstream store returned an error.
    #[error("upstream error: {0}")]
    Upstream(String),
}

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// Convenience constructor for [`Error::Io`] with an associated path.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Convenience constructor for [`Error::Io`] without a path.
    #[must_use]
    pub fn io_plain(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }
}
