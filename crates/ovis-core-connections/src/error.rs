//! Strongly typed error definitions for connection management and ACP client state machines.

use thiserror::Error;

/// Errors returned by connection management, authorization, transport, and compact-agent operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ConnectionError {
    /// The referenced client ID does not have registered connection state.
    #[error("connection state missing: unknown client id {client_id}")]
    MissingState { client_id: u64 },

    /// An open-LAN connection was rejected because the pairing gate closed.
    #[error("pairing_required: this PC now takes paired devices only: pair this device to go on")]
    PairingRequired,

    /// The device's access was revoked.
    #[error("device_revoked: this device's access was revoked")]
    DeviceRevoked,

    /// The connection is read-only or in `observe` mode and cannot drive input.
    #[error("read_only: this connection can only watch")]
    ReadOnly,

    /// Underlying transport failed to send or operate on a socket.
    #[error("transport error: {0}")]
    Transport(String),

    /// Message serialization or deserialization failed.
    #[error("serialization error: {0}")]
    Serialization(String),

    /// Starting a pane observe watch failed.
    #[error("watch process failed to start for pane {pane_id}: {reason}")]
    WatchSpawnFailed { pane_id: String, reason: String },

    /// Compact agent snapshot expansion failed validation.
    #[error("compact agents error: {0}")]
    CompactAgents(String),

    /// Operation attempted on a closed or closing connection.
    #[error("connection is closed")]
    Closed,

    /// Caller supplied invalid parameters.
    #[error("invalid parameter: {0}")]
    InvalidParameter(String),
}

impl ConnectionError {
    /// Returns the Ovis protocol error code when this error maps to a HerdrError code.
    #[must_use]
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::PairingRequired => Some("pairing_required"),
            Self::DeviceRevoked => Some("device_revoked"),
            Self::ReadOnly => Some("read_only"),
            _ => None,
        }
    }
}

/// Errors returned by the ACP keeper client session state machine.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AcpError {
    /// The connection to the ACP keeper ended or is not yet ready.
    #[error("the connection to the ACP keeper ended")]
    Disconnected,

    /// The ACP keeper or agent replied with a JSON-RPC error object.
    #[error("ACP keeper request error ({code}): {message}")]
    RequestError { code: i64, message: String },

    /// An ACP request or delivery receipt timed out.
    #[error("ACP operation '{operation}' timed out after {timeout_ms}ms")]
    Timeout {
        operation: &'static str,
        timeout_ms: u64,
    },

    /// Malformed or unexpected ACP protocol message.
    #[error("ACP protocol error: {0}")]
    Protocol(String),

    /// Underlying transport failed to connect or write.
    #[error("ACP transport error: {0}")]
    Transport(String),

    /// The ACP client has been permanently closed.
    #[error("ACP client is closed")]
    Closed,

    /// Caller supplied invalid parameters.
    #[error("invalid parameter: {0}")]
    InvalidParameter(String),
}
