//! Strongly typed errors and 9-engine support boundary for `ovis-core-terminals`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::js_blank::js_trim;

/// The 9 supported agent engines retained after pruning.
///
/// Unsupported engines (such as `devin`, `hermes`, `muse`, etc.) are pruned
/// and return `None` from [`SupportedEngine::parse`] so callers fall back to
/// generic terminal handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupportedEngine {
    Agy,
    Claude,
    Codex,
    Grok,
    Kimi,
    Omp,
    Opencode,
    Pi,
    Zcode,
}

impl SupportedEngine {
    /// Complete ordered list of the 9 supported engines.
    pub const ALL: [Self; 9] = [
        Self::Agy,
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::Kimi,
        Self::Omp,
        Self::Opencode,
        Self::Pi,
        Self::Zcode,
    ];

    /// Canonical lowercase identifier for the engine.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
            Self::Omp => "omp",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
            Self::Zcode => "zcode",
        }
    }

    /// Parses an engine name (case-insensitive, JS-trimmed).
    ///
    /// Returns `None` for any unsupported engine so non-supported branches are
    /// pruned and routed to generic fallback behavior.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match js_trim(raw).to_ascii_lowercase().as_str() {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "grok" => Some(Self::Grok),
            "kimi" => Some(Self::Kimi),
            "omp" => Some(Self::Omp),
            "opencode" => Some(Self::Opencode),
            "pi" => Some(Self::Pi),
            "zcode" => Some(Self::Zcode),
            _ => None,
        }
    }
}

/// Structured fault payload propagated on protocol error frames and pending input holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

impl Fault {
    /// Creates a new fault payload.
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Strongly typed error enum for terminal registry and process attachment operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TerminalError {
    /// Terminal geometry is outside `1..=1000` or not an integer.
    #[error("invalid terminal geometry: cols={cols}, rows={rows} (must be integers in 1..=1000)")]
    InvalidGeometry { cols: i64, rows: i64 },

    /// Unsupported `flow_control` mode in an attach request.
    #[error("invalid flow_control '{value}': must be \"ack\"")]
    InvalidFlowControl { value: String },

    /// Invalid parameters in a `conversation-watch` frame.
    #[error("invalid conversation-watch parameters: {message}")]
    InvalidConversationWatch { message: String },

    /// Client exceeded the maximum number of detached conversation watches.
    #[error("too many detached conversation watches for pane '{pane_id}': limit is {limit}")]
    TooManyConversationWatches { pane_id: String, limit: usize },

    /// Operation requires the client to be attached to the pane.
    #[error("client is not attached to pane '{pane_id}'")]
    NotAttached { pane_id: String },

    /// Connection is in observe (read-only) mode.
    #[error("read-only connection: {message}")]
    ReadOnly { message: String },

    /// Invalid `pty-ack` offset or stream state.
    #[error("invalid pty-ack for stream '{stream_id}' at offset {offset}")]
    InvalidAck { stream_id: String, offset: usize },

    /// Pane does not exist in the session snapshot or registry.
    #[error("pane '{pane_id}' not found")]
    PaneNotFound { pane_id: String },

    /// Pane could not be restored after a server restart.
    #[error("pane '{pane_id}' not restored: {message}")]
    PaneNotRestored { pane_id: String, message: String },

    /// Pane exists in snapshot but has no backing terminal ID.
    #[error("pane '{pane_id}' has no terminal")]
    NoTerminal { pane_id: String },

    /// Registry or web bridge stopped during attachment creation.
    #[error("the web bridge stopped during attachment creation")]
    ServerStopped,

    /// Executable lookup or process probing failed.
    #[error("process probe failed for '{command}': {message}")]
    ProcessProbeFailed { command: String, message: String },

    /// Subprocess or transport command failed to start or execute.
    #[error("command failed ({code}): {message}")]
    CommandFailed { code: String, message: String },

    /// Exclusive attach slot is held by another bridge or client.
    #[error("attach held on pane '{pane_id}': {message}")]
    AttachHeld { pane_id: String, message: String },

    /// Input is not ready on the target pane.
    #[error("input not ready on pane '{pane_id}': {message}")]
    InputNotReady { pane_id: String, message: String },

    /// Illegal state transition in the terminal attachment state machine.
    #[error("invalid state transition on pane '{pane_id}' from {from} to {to}: {reason}")]
    InvalidStateTransition {
        pane_id: String,
        from: String,
        to: String,
        reason: String,
    },

    /// Client ID was not found in the registry.
    #[error("unknown client '{client_id}'")]
    UnknownClient { client_id: String },

    /// Underlying I/O or codec failure.
    #[error("terminal I/O error: {message}")]
    Io { message: String },
}

impl TerminalError {
    /// Returns the Ovis protocol error code for this error.
    #[must_use]
    pub fn protocol_code(&self) -> &str {
        match self {
            Self::InvalidGeometry { .. } => "invalid_geometry",
            Self::InvalidFlowControl { .. } => "invalid_flow_control",
            Self::InvalidConversationWatch { .. } => "invalid_conversation_watch",
            Self::TooManyConversationWatches { .. } => "too_many_conversation_watches",
            Self::NotAttached { .. } => "not_attached",
            Self::ReadOnly { .. } => "read_only",
            Self::InvalidAck { .. } => "invalid_ack",
            Self::PaneNotFound { .. } => "pane_not_found",
            Self::PaneNotRestored { .. } => "pane_not_restored",
            Self::NoTerminal { .. } => "no_terminal",
            Self::ServerStopped => "server_stopped",
            Self::ProcessProbeFailed { .. } => "attach_failed",
            Self::CommandFailed { code, .. } => code.as_str(),
            Self::AttachHeld { .. } => "attach_held",
            Self::InputNotReady { .. } => "input_not_ready",
            Self::InvalidStateTransition { .. } => "invalid_state_transition",
            Self::UnknownClient { .. } => "unknown_client",
            Self::Io { .. } => "io_error",
        }
    }

    /// Returns whether this error indicates the pane is permanently gone
    /// during relookup (`pane_not_found`, `pane_not_restored`, `no_terminal`).
    #[must_use]
    pub fn is_pane_gone(&self) -> bool {
        matches!(
            self,
            Self::PaneNotFound { .. } | Self::PaneNotRestored { .. } | Self::NoTerminal { .. }
        ) || matches!(
            self,
            Self::CommandFailed { code, .. }
                if matches!(code.as_str(), "pane_not_found" | "pane_not_restored" | "no_terminal")
        )
    }

    /// Converts this error into a protocol [`Fault`].
    #[must_use]
    pub fn to_fault(&self) -> Fault {
        Fault::new(self.protocol_code(), self.to_string())
    }
}
