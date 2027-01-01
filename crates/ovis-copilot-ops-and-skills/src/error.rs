//! Strong typed errors for `ovis-copilot-ops-and-skills`.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Errors returned by `ovis-copilot-ops-and-skills` operations.
#[derive(Debug, Error)]
pub enum OpsError {
    /// Failed to create a plugin directory or write a hook file.
    #[error("failed to write hook artifact at {path}: {source}")]
    HookIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// Failed to serialize hook JSON payload.
    #[error("failed to serialize hook payload: {0}")]
    HookSerialize(#[from] serde_json::Error),

    /// Unexpected process/procfs error that is not a benign unavailable diagnostic.
    #[error("unexpected process inspection error ({code:?}): {message}")]
    ProcessProbe {
        code: Option<String>,
        message: String,
    },

    /// Unexpected error querying pane process info.
    #[error("pane process info error for {pane_id}: {message}")]
    PaneProcess { pane_id: String, message: String },
}
