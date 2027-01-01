//! Port of `server/approvals/codex-status.ts`.
//!
//! Read-only status parsers for Codex app-server notifications and user-input
//! question requests (`thread/tokenUsage/updated`, `item/tool/requestUserInput`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{MAX_SAFE_INTEGER, PaneContext};

/// Extracts a non-negative JavaScript safe integer (`Number.isSafeInteger(v) && v >= 0`).
#[must_use]
fn count(value: Option<&Value>) -> Option<u64> {
    let num = value?.as_number()?;
    if let Some(u) = num.as_u64() {
        return (u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(i) = num.as_i64() {
        return (i >= 0 && (i as u64) <= MAX_SAFE_INTEGER).then_some(i as u64);
    }
    if let Some(f) = num.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as u64);
    }
    None
}

/// How much of its context the last request filled (`last`, not the thread's `total`).
#[must_use]
pub fn token_context(params: &Value) -> Option<PaneContext> {
    let map = params.as_object()?;
    let usage = map.get("tokenUsage")?.as_object()?;
    let last = usage.get("last")?.as_object()?;
    let used = count(last.get("totalTokens"))?;
    if used == 0 {
        return None;
    }
    let window = count(usage.get("modelContextWindow")).filter(|&w| w > 0);
    Some(PaneContext {
        used: used as f64,
        window: window.map(|w| w as f64),
    })
}

/// One selectable option in a `CodexQuestion`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQuestionOption {
    pub label: String,
    pub description: String,
}

/// One question of a request, as Codex asks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Option<Vec<CodexQuestionOption>>,
    #[serde(rename = "isOther", default)]
    pub is_other: bool,
    #[serde(rename = "isSecret", default)]
    pub is_secret: bool,
}

/// A question request Codex waits on: `key` is its JSON-RPC id as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAsk {
    pub key: String,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "turnId")]
    pub turn_id: String,
    #[serde(rename = "itemId")]
    pub item_id: String,
    pub questions: Vec<CodexQuestion>,
}

/// The questions of an `item/tool/requestUserInput` request, or `None` for an unknown shape.
#[must_use]
pub fn ask_of(key: &str, params: &Value) -> Option<CodexAsk> {
    let map = params.as_object()?;
    let thread_id = map.get("threadId")?.as_str()?.to_owned();
    let turn_id = map.get("turnId")?.as_str()?.to_owned();
    let item_id = map.get("itemId")?.as_str()?.to_owned();
    let questions = map.get("questions")?.as_array()?;
    if questions.is_empty() {
        return None;
    }

    let mut read = Vec::with_capacity(questions.len());
    for question in questions {
        let q = question.as_object()?;
        let id = q.get("id")?.as_str()?.to_owned();
        let header = q.get("header")?.as_str()?.to_owned();
        let prompt = q.get("question")?.as_str()?.to_owned();

        let options = match q.get("options") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut parsed = Vec::with_capacity(items.len());
                for item in items {
                    let obj = item.as_object()?;
                    let label = obj.get("label")?.as_str()?.to_owned();
                    let description = obj.get("description")?.as_str()?.to_owned();
                    parsed.push(CodexQuestionOption { label, description });
                }
                Some(parsed)
            }
            Some(_) => return None,
        };

        let is_other = q.get("isOther") == Some(&Value::Bool(true));
        let is_secret = q.get("isSecret") == Some(&Value::Bool(true));
        read.push(CodexQuestion {
            id,
            header,
            question: prompt,
            options,
            is_other,
            is_secret,
        });
    }

    Some(CodexAsk {
        key: key.to_owned(),
        thread_id,
        turn_id,
        item_id,
        questions: read,
    })
}

/// The chip values in a thread settings snapshot; `None` means Codex gave no value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedThreadSettings {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// `Some(false)` means Codex explicitly left Plan mode; `None` leaves the fallback alone.
    pub plan: Option<bool>,
    /// A greeting can change again in the TUI before Ovis can subscribe; prefer the live screen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial: Option<bool>,
}

/// What Ovis knows of a pane's own thread from its server; a field is `None` until announced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServedStatus {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub context: Option<PaneContext>,
    /// The model Codex moved the thread's current turn to, while that turn is the last one.
    pub model: Option<String>,
    /// Only settings Codex announced, not defaults inferred from the rollout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<ServedThreadSettings>,
}
