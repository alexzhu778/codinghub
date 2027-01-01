//! Minimal port of `shared/protocol.ts` and `shared/herdr-api.generated.ts` types
//! used by `server/pending-input.ts`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// Port of `AgentStatus` (`"blocked" | "done" | "idle" | "unknown" | "working" | (string & {})`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AgentStatus {
    Blocked,
    Done,
    Idle,
    Unknown,
    Working,
    Other(String),
}

impl AgentStatus {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
            Self::Working => "working",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Idle | Self::Done)
    }
}

impl From<&str> for AgentStatus {
    fn from(value: &str) -> Self {
        match value {
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "idle" => Self::Idle,
            "unknown" => Self::Unknown,
            "working" => Self::Working,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl From<String> for AgentStatus {
    fn from(value: String) -> Self {
        match value.as_str() {
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "idle" => Self::Idle,
            "unknown" => Self::Unknown,
            "working" => Self::Working,
            _ => Self::Other(value),
        }
    }
}

impl Serialize for AgentStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from(s))
    }
}

/// Port of `PendingMessage["state"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingState {
    Queued,
    Sending,
    Held,
    Uncertain,
}

/// Port of `PendingMessage["waiting"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingWaiting {
    OmpStarting,
}

/// Port of `Fault` / `PendingMessage["error"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

impl Fault {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Port of `PendingMessage` in `shared/protocol.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMessage {
    pub id: String,
    pub request_id: i64,
    pub text: String,
    pub state: PendingState,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sending_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Fault>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<PendingWaiting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_only: Option<bool>,
}

/// Port of `Removed["outcome"]` / `PendingRemoval["outcome"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalOutcome {
    Sent,
    Discarded,
    Consumed,
    Dismissed,
}

/// Optional FAP turn metadata attached when a pending message finishes as `sent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnReceipt {
    pub turn_id: String,
    pub receipt: Map<String, Value>,
}

/// Port of `Removed` in `server/pending-input.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Removed {
    pub id: String,
    pub outcome: RemovalOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Map<String, Value>>,
}

/// Port of `HeldCopyReply` in `server/pending-input.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldCopyReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl HeldCopyReply {
    pub fn ok() -> Self {
        Self {
            ok: true,
            code: None,
            message: None,
        }
    }

    pub fn err(code: impl Into<String>, message: Option<String>) -> Self {
        Self {
            ok: false,
            code: Some(code.into()),
            message,
        }
    }
}

/// Port of `FirstMessageAsk` interface in `server/pending-input.ts`.
pub trait FirstMessageAsk {
    fn at(&mut self, pane_id: &str);
    fn end(&mut self);
}
