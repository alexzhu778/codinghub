//! Strongly-typed error definitions for `ovis-acp-tasks`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Machine-readable reason why ACP children are unavailable on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpUnavailableReason {
    /// ACP children run only on this PC's local `herdr-core`.
    NotLocal,
    /// No valid `ovis-acp-keeper` binary was found.
    NoKeeper,
    /// The keeper Unix socket path would exceed the OS path length limit.
    PathTooLong,
}

/// Error returned when ACP child launching is unavailable (`AcpUnavailable` in TS).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct AcpUnavailable {
    pub reason: AcpUnavailableReason,
    pub message: String,
}

impl AcpUnavailable {
    #[must_use]
    pub fn new(reason: AcpUnavailableReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// Machine-readable reason why an ACP child failed to open a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpStartFailedReason {
    /// The ACP keeper did not create `acp.sock` within the startup timeout.
    NoSocket,
    /// The agent did not answer `initialize` / `session/new` within the session timeout.
    NoSession,
    /// The agent or keeper exited before the session opened.
    AgentExited,
    /// The adapter explicitly refused the session open request.
    Refused,
}

/// Error returned when starting an ACP child fails after launch (`AcpStartFailed` in TS).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct AcpStartFailed {
    pub reason: AcpStartFailedReason,
    pub message: String,
    pub agent_code: Option<i64>,
}

impl AcpStartFailed {
    #[must_use]
    pub fn new(
        reason: AcpStartFailedReason,
        message: impl Into<String>,
        agent_code: Option<i64>,
    ) -> Self {
        Self {
            reason,
            message: message.into(),
            agent_code,
        }
    }
}

/// Error returned when resolving the `ovis-acp-keeper` binary fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeeperBinError {
    /// `OVIS_ACP_KEEPER_BIN` was set, failed validation, and fallback is disallowed.
    #[error("OVIS_ACP_KEEPER_BIN={path}: {reason}; no ACP keeper")]
    EnvOverrideRejected { path: String, reason: String },
    /// Neither the installed keeper nor the local cargo build passed validation.
    #[error("No ACP keeper: {installed_path}: {installed_reason}; {build_path}: {build_reason}")]
    NotFound {
        installed_path: String,
        installed_reason: String,
        build_path: String,
        build_reason: String,
    },
}

/// Top-level error enum for `ovis-acp-tasks`.
#[derive(Debug, Error)]
pub enum AcpTasksError {
    #[error(transparent)]
    Unavailable(#[from] AcpUnavailable),

    #[error(transparent)]
    StartFailed(#[from] AcpStartFailed),

    #[error(transparent)]
    KeeperBin(#[from] KeeperBinError),

    #[error("{path} is not a folder of this account")]
    NotOwnedDirectory { path: String },

    #[error("herdr-core RPC `{method}` failed: {message}")]
    HcCall { method: String, message: String },

    #[error("ACP keeper client error: {0}")]
    Client(#[from] ovis_core_connections::error::AcpError),

    #[error("unsupported engine `{0}`")]
    UnsupportedEngine(String),

    #[error("invalid JSON in `{path}`: {message}")]
    InvalidJson { path: String, message: String },

    #[error("I/O error at `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}
