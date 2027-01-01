//! Strongly typed error definitions for `ovis-launch-process-utils`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Structured failure payload returned by [`crate::agent_launch::agent_launch`]
/// (matching Ovis `server/http.ts:requestFault`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFault {
    pub code: String,
    pub message: String,
}

impl RequestFault {
    /// Creates a new [`RequestFault`].
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Typed errors across agent launch, version probing, process inspection, and socket/ledger helpers.
#[derive(Debug, Error)]
pub enum LaunchProcessError {
    /// Agent payload validation failed (`agent.kind`, `agent.name`, or `agent.args` type/shape).
    #[error("invalid agent payload: {message}")]
    InvalidAgentPayload { message: String },

    /// Launch arguments violated engine-specific or global launch rules.
    #[error("invalid launch arguments: {message}")]
    InvalidLaunchArgs { message: String },

    /// Shell-started agent cannot be launched on another machine of `herdr-core`.
    #[error("{kind} starts only on the PC that runs Ovis")]
    OtherMachine { kind: String },

    /// Required executable could not be located.
    #[error("{kind} is not on this server's PATH or its login shell's")]
    ExecutableNotFound { kind: String },

    /// Home directory is missing when a launch step requires persisting state under `$HOME`.
    #[error("{message}")]
    MissingHome { message: String },

    /// Herdr RPC error surfaced during agent start or pane lookup.
    #[error("herdr error ({code}): {message}")]
    Herdr { code: String, message: String },

    /// External command execution failed via [`ovis_herdr_env::env_traits::CommandRunner`].
    #[error("command execution failed: {0}")]
    Command(#[from] ovis_herdr_env::error::CommandError),

    /// Filesystem I/O failure with optional path context.
    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" at {p}")).unwrap_or_default())]
    Io {
        path: Option<String>,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Claude settings file materialization error (from `ovis-config-readers`).
    #[error("settings file error: {0}")]
    SettingsFile(#[from] ovis_config_readers::SettingsFileError),

    /// Invalid process identifier (non-positive or out of safe range).
    #[error("invalid process id: {pid}")]
    InvalidPid { pid: i64 },

    /// Invalid integer/inode string parsing error.
    #[error("invalid inode value: {value}")]
    InvalidInode { value: String },

    /// Malformed `/proc/<pid>/stat` or system process record.
    #[error("malformed process stat: {message}")]
    MalformedStat { message: String },

    /// Consumed-ID ledger storage or constraint error.
    #[error("codex consumed store error: {message}")]
    Database { message: String },

    /// Generic agent start or process-operation failure.
    #[error("{message}")]
    LaunchFailed { code: String, message: String },
}

impl LaunchProcessError {
    /// Wraps an `std::io::Error` with an optional file path.
    #[must_use]
    pub fn io(path: impl Into<Option<String>>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Converts this error into an API-facing [`RequestFault`], matching Ovis `requestFault`.
    #[must_use]
    pub fn to_request_fault(&self, fallback_code: &str) -> RequestFault {
        match self {
            Self::OtherMachine { .. } => RequestFault::new("other_machine", self.to_string()),
            Self::Herdr { code, message } => RequestFault::new(code.clone(), message.clone()),
            Self::LaunchFailed { code, message } => {
                RequestFault::new(code.clone(), message.clone())
            }
            _ => RequestFault::new(fallback_code, self.to_string()),
        }
    }
}

impl From<ovis_herdr_client::HerdrError> for LaunchProcessError {
    fn from(err: ovis_herdr_client::HerdrError) -> Self {
        Self::Herdr {
            code: err.code,
            message: err.message,
        }
    }
}
