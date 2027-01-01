//! Typed error definitions for `ovis-codex-session-store`.

use std::path::PathBuf;

use ovis_codex_rollout_parser::CodexRolloutError;
use thiserror::Error;

/// Errors returned by Codex session store queries, change detection, and binding operations.
#[derive(Debug, Error)]
pub enum CodexSessionStoreError {
    /// Mirrors `CodexStoreChanged` in `ovis/server/codex.ts`: the underlying store file
    /// moved, changed metadata (size, mtime, ctime, dev, ino), or acquired a WAL/SHM/journal
    /// side file while an immutable read was in progress.
    #[error("codex store changed while reading: {0}")]
    StoreChanged(String),

    /// The store or database could not be opened or queried.
    #[error("codex store unavailable: {0}")]
    StoreUnavailable(String),

    /// Filesystem I/O failure on a specific path.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Propagated error from Layer 1 rollout parser / path checks.
    #[error(transparent)]
    Rollout(#[from] CodexRolloutError),

    /// Invalid input supplied to a store or matching helper.
    #[error("invalid input: {0}")]
    InvalidInput(String),
}

/// Convenience result alias for `ovis-codex-session-store`.
pub type Result<T> = std::result::Result<T, CodexSessionStoreError>;
