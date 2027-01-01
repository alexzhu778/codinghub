//! Strongly typed errors for `ovis-herdr-env`.

use thiserror::Error;

/// Failure while executing an external command via [`crate::env_traits::CommandRunner`].
#[derive(Debug, Error)]
pub enum CommandError {
    /// The executable could not be spawned.
    #[error("failed to spawn `{program}`: {message}")]
    SpawnFailed { program: String, message: String },

    /// The command exceeded its configured timeout.
    #[error("command `{program}` timed out after {timeout_ms}ms")]
    TimedOut { program: String, timeout_ms: u64 },

    /// An underlying I/O error occurred while reading output or waiting.
    #[error("command `{program}` I/O error: {message}")]
    Io { program: String, message: String },
}

/// Top-level error type for environment discovery, machine-file, and worktree operations.
#[derive(Debug, Error)]
pub enum EnvError {
    /// Subprocess execution failed.
    #[error(transparent)]
    Command(#[from] CommandError),

    /// Invalid input parameter or configuration.
    #[error("invalid argument ({code}): {message}")]
    InvalidArgument { code: String, message: String },

    /// Malformed external output, JSON, TOML, or base64 payload.
    #[error("invalid format: {message}")]
    InvalidFormat { message: String },

    /// Filesystem or OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Worktree operation failed.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),

    /// Remote machine file refusal.
    #[error(transparent)]
    MachineFile(#[from] MachineFileRefusal),
}

/// A refusal in herdr's words for worktree operations (`not_git_worktree`, `worktree_list_failed`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorktreeError {
    /// The target folder is not inside a Git worktree.
    #[error("{folder} is not in a git worktree")]
    NotGitWorktree { folder: String },

    /// Listing or querying Git worktrees failed.
    #[error("{message}")]
    WorktreeListFailed { message: String },

    /// Creating a Git worktree failed.
    #[error("{message}")]
    WorktreeCreateFailed { message: String },

    /// Another herdr-compatible worktree error code.
    #[error("{message}")]
    Other { code: String, message: String },
}

impl WorktreeError {
    /// Creates a [`WorktreeError`] from a herdr error code and message.
    #[must_use]
    pub fn from_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let message = message.into();
        match code.as_str() {
            "worktree_list_failed" => Self::WorktreeListFailed { message },
            "worktree_create_failed" => Self::WorktreeCreateFailed { message },
            _ => Self::Other { code, message },
        }
    }

    /// Returns the wire-level herdr error code string.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::NotGitWorktree { .. } => "not_git_worktree",
            Self::WorktreeListFailed { .. } => "worktree_list_failed",
            Self::WorktreeCreateFailed { .. } => "worktree_create_failed",
            Self::Other { code, .. } => code.as_str(),
        }
    }
}

/// Classification of an `hc` RPC error, matching `herdr-core/connection.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HcErrorKind {
    NotFound,
    Finished,
    InvalidParams,
    UnknownMethod,
    NeedsUpdate,
    SpawnFailed,
    Timeout,
    MachineUnknown,
    Unavailable,
    Closed,
    BadHello,
    BadFrame,
    Other(String),
}

impl HcErrorKind {
    /// Parses a wire error kind string from `hc`.
    #[must_use]
    pub fn parse(kind: &str) -> Self {
        match kind {
            "not_found" => Self::NotFound,
            "finished" => Self::Finished,
            "invalid_params" => Self::InvalidParams,
            "unknown_method" => Self::UnknownMethod,
            "needs_update" => Self::NeedsUpdate,
            "spawn_failed" => Self::SpawnFailed,
            "timeout" => Self::Timeout,
            "machine_unknown" => Self::MachineUnknown,
            "unavailable" => Self::Unavailable,
            "closed" => Self::Closed,
            "bad_hello" => Self::BadHello,
            "bad_frame" => Self::BadFrame,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Error returned by a [`crate::machine_files::MachineHc`] RPC call.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct HcError {
    pub kind: HcErrorKind,
    pub message: String,
}

impl HcError {
    /// Constructs a new [`HcError`].
    #[must_use]
    pub fn new(kind: HcErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

/// Structured HTTP refusal returned by remote machine file endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct MachineFileRefusal {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl MachineFileRefusal {
    /// Constructs a refusal with HTTP status, wire error code, and human message.
    #[must_use]
    pub fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    /// Constructs a `501 unsupported` refusal.
    #[must_use]
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(501, "unsupported", message)
    }
}
