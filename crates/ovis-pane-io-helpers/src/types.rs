//! Shared protocol and error types aligned 1:1 with Ovis TypeScript modules.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum safe integer in ECMAScript (`Number.MAX_SAFE_INTEGER` = 2^53 - 1).
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Herdr error mirroring `HerdrError` in `server/herdr/client.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct HerdrError {
    pub code: String,
    pub message: String,
    pub from_reply: bool,
    pub failed_call: bool,
    pub outcome: Option<String>,
}

impl HerdrError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            from_reply: false,
            failed_call: false,
            outcome: None,
        }
    }

    #[must_use]
    pub fn with_flags(
        code: impl Into<String>,
        message: impl Into<String>,
        from_reply: bool,
        failed_call: bool,
        outcome: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            from_reply,
            failed_call,
            outcome,
        }
    }
}

/// File pool busy error mirroring `FileBusyError` in `server/file-pool.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct FileBusyError {
    pub message: String,
}

impl FileBusyError {
    pub const CODE: &'static str = "file_busy";

    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    #[must_use]
    pub const fn code(&self) -> &'static str {
        Self::CODE
    }
}

/// Fault `{ code, message }` returned by `herdrFault` / `faultOf` / `requestFault`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

/// Core status timestamp mirroring `CoreStatusTime` in `shared/protocol.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreStatusTime {
    pub state: String,
    pub status_ms: u64,
}

/// Pane snapshot record mirroring `HerdrPane` fields consumed by `collector.ts` and `paste.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    pub pane_id: String,
    pub agent_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_status_time: Option<CoreStatusTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl HerdrPane {
    #[must_use]
    pub fn new(pane_id: impl Into<String>, agent_status: impl Into<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            agent_status: agent_status.into(),
            agent: None,
            display_agent: None,
            core_status_time: None,
            cwd: None,
        }
    }
}

/// Tab snapshot record mirroring `TabInfo` fields passed through `collector.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Event frame mirroring `EventFrame` in `server/herdr/client.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EventFrame {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
