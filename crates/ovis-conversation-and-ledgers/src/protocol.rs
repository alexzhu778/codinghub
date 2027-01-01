//! Self-contained protocol types aligned 1:1 with `ovis/shared/protocol.ts`,
//! `ovis/shared/tasks.ts`, and `ovis/shared/task-agents.ts`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneContext {
    pub used: u64,
    pub window: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationMetadata {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<PaneContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    pub kind: String,
    pub media_type: String,
    #[serde(rename = "ref")]
    pub ref_id: String,
}

impl ImagePart {
    #[must_use]
    pub fn new(media_type: impl Into<String>, ref_id: impl Into<String>) -> Self {
        Self {
            kind: "image".to_string(),
            media_type: media_type.into(),
            ref_id: ref_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub role: TurnRole,
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_rows: Option<Vec<i64>>,
    pub parts: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskResultStatus {
    Completed,
    Failed,
    Cancelled,
}

impl From<TaskResultStatus> for TaskStatus {
    fn from(value: TaskResultStatus) -> Self {
        match value {
            TaskResultStatus::Completed => Self::Completed,
            TaskResultStatus::Failed => Self::Failed,
            TaskResultStatus::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmoTask {
    pub id: String,
    pub title: String,
    pub category: Option<String>,
    pub model: Option<String>,
    pub status: TaskStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub turns: Option<u64>,
    pub tool_calls: Option<u64>,
    pub tokens: Option<u64>,
    pub detail_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmoTaskResult {
    pub id: String,
    pub title: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub status: TaskResultStatus,
    pub duration_ms: Option<i64>,
    pub turns: Option<u64>,
    pub tool_calls: Option<u64>,
    pub tokens: Option<u64>,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_cut: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListOnlyAgent {
    Kimi,
    Muse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskAgent {
    Agy,
    Grok,
    Pi,
    Kimi,
    Muse,
}

impl TaskAgent {
    #[must_use]
    pub const fn as_list_only(self) -> Option<ListOnlyAgent> {
        match self {
            Self::Kimi => Some(ListOnlyAgent::Kimi),
            Self::Muse => Some(ListOnlyAgent::Muse),
            Self::Agy | Self::Grok | Self::Pi => None,
        }
    }
}


pub use ovis_dialogs_core::shared::{
    CardText, CardTextVar, InteractivePrompt, InteractivePromptAnswer, InteractivePromptOption,
    InteractivePromptStep, OptionPreview, OwnText as PromptOwnText, PromptAnswer,
    PromptAnswerDraft, PromptKind, QueuedState, TextFormat,
};
