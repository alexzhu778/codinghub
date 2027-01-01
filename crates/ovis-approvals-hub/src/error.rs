//! Strongly typed error enum for `ovis-approvals-hub`.

use std::path::PathBuf;

use ovis_approvals_ext::extension::ExtensionError;
use ovis_config_readers::SettingsFileError;
use ovis_store_primitives::StorePrimitivesError;
use thiserror::Error;

/// Errors surfaced by `ovis-approvals-hub`.
#[derive(Debug, Error)]
pub enum ApprovalHubError {
    /// Failed to obtain cryptographically random bytes.
    #[error("random byte generation failed: {0}")]
    Entropy(String),

    /// A line exceeded [`crate::relay::LINE_MAX`].
    #[error("relay line exceeds maximum length of {max} bytes (got {actual})")]
    LineTooLarge { actual: usize, max: usize },

    /// An unsealed event exceeded `EVENT_MAX` (256 KiB UTF-8).
    #[error("relay event exceeds maximum length of {max} bytes (got {actual})")]
    EventTooLarge { actual: usize, max: usize },

    /// The hub folder is missing, is a symlink, or is not owned by the current account.
    #[error("{path} is not a folder of this account")]
    UntrustedHubDir { path: PathBuf },

    /// The hub's Unix socket path exceeds `SOCKET_PATH_MAX` bytes.
    #[error("socket path exceeds {max} bytes: {path}")]
    SocketPathTooLong { path: String, max: usize },

    /// I/O error on the hub folder, key file, or socket.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Error from `ovis-config-readers` settings file writer.
    #[error("settings file error: {0}")]
    SettingsFile(#[from] SettingsFileError),

    /// Error from `ovis-store-primitives` state document reader/writer.
    #[error("state document error: {0}")]
    StateDocument(#[from] StorePrimitivesError),

    /// Error from `ovis-approvals-ext` extension adapter.
    #[error("extension adapter error: {0}")]
    Extension(#[from] ExtensionError),
}
