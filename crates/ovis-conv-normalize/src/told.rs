//! Hook-reported permission modes (`ToldMode`), sessions (`ToldSession`),
//! `with_told_mode`, and `with_served_codex` metadata overlays.

use ovis_approvals_ext::codex_status::ServedThreadSettings;
use ovis_conversation_and_ledgers::conversation_shared::{
    RecognizedConversation, answer_version, answer_version_with_salt,
};
use serde::{Deserialize, Serialize};

/// A permission mode an agent's hook reported, paired with the session it reported it in.
///
/// Matches `ToldMode` in `ovis/server/approvals/hub.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldMode {
    pub mode: String,
    pub session: String,
}

/// The session an agent's hook last reported running in a pane, together with the
/// hook-reporting process PID and optional process birth stamp.
///
/// Matches `ToldSession` in `ovis/server/approvals/hub.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldSession {
    pub session: String,
    pub pid: u32,
    pub birth: Option<String>,
}

/// Overlays a hook-reported permission mode onto `answer` when `told` matches
/// `session` and differs from `answer.metadata.permission_mode`.
///
/// Matches `withToldMode` in `ovis/server/conversation.ts:154`.
#[must_use]
pub fn with_told_mode(
    answer: RecognizedConversation,
    told: Option<&ToldMode>,
    session: &str,
) -> RecognizedConversation {
    let Some(told) = told else {
        return answer;
    };
    if told.session != session
        || answer.metadata.permission_mode.as_deref() == Some(told.mode.as_str())
    {
        return answer;
    }
    let mut next = answer;
    next.metadata.permission_mode = Some(told.mode.clone());
    next.version = answer_version(&next.version, &told.mode);
    next
}

/// Deterministic variant of [`with_told_mode`] using an explicit process version salt.
///
/// Useful for reproducible cross-runtime differential testing.
#[must_use]
pub fn with_told_mode_with_salt(
    answer: RecognizedConversation,
    told: Option<&ToldMode>,
    session: &str,
    salt: &str,
) -> RecognizedConversation {
    let Some(told) = told else {
        return answer;
    };
    if told.session != session
        || answer.metadata.permission_mode.as_deref() == Some(told.mode.as_str())
    {
        return answer;
    }
    let mut next = answer;
    next.metadata.permission_mode = Some(told.mode.clone());
    next.version = answer_version_with_salt(salt, &next.version, &told.mode);
    next
}

/// Overlays Codex app-server thread settings and optional model reroute onto `answer`.
///
/// Matches `withServedCodex` in `ovis/server/conversation.ts:164`:
/// - `model = rerouted_model ?? settings.model ?? metadata.model`
/// - `reasoning_effort = settings.effort ?? metadata.reasoning_effort`
/// - `permission_mode`: `plan == Some(true)` -> `Some("plan")`, `plan == Some(false)` -> `None`,
///   `plan == None` -> keep existing `metadata.permission_mode`.
#[must_use]
pub fn with_served_codex(
    answer: RecognizedConversation,
    settings: Option<&ServedThreadSettings>,
    rerouted_model: Option<&str>,
) -> RecognizedConversation {
    with_served_codex_inner(answer, settings, rerouted_model, None)
}

/// Deterministic variant of [`with_served_codex`] using an explicit process version salt.
#[must_use]
pub fn with_served_codex_with_salt(
    answer: RecognizedConversation,
    settings: Option<&ServedThreadSettings>,
    rerouted_model: Option<&str>,
    salt: &str,
) -> RecognizedConversation {
    with_served_codex_inner(answer, settings, rerouted_model, Some(salt))
}

fn with_served_codex_inner(
    answer: RecognizedConversation,
    settings: Option<&ServedThreadSettings>,
    rerouted_model: Option<&str>,
    salt: Option<&str>,
) -> RecognizedConversation {
    let model = rerouted_model
        .map(str::to_owned)
        .or_else(|| settings.and_then(|s| s.model.clone()))
        .or_else(|| answer.metadata.model.clone());
    let reasoning_effort = settings
        .and_then(|s| s.effort.clone())
        .or_else(|| answer.metadata.reasoning_effort.clone());
    let plan = settings.and_then(|s| s.plan);
    let permission_mode = match plan {
        Some(true) => Some("plan".to_string()),
        Some(false) => None,
        None => answer.metadata.permission_mode.clone(),
    };

    if model == answer.metadata.model
        && reasoning_effort == answer.metadata.reasoning_effort
        && permission_mode == answer.metadata.permission_mode
    {
        return answer;
    }

    // Match JS `JSON.stringify([model, reasoning_effort, permission_mode])`
    // where `undefined` in an array serializes as `null`.
    let sig = serde_json::to_string(&(&model, &reasoning_effort, &permission_mode))
        .unwrap_or_else(|_| "[]".to_string());
    let mut next = answer;
    next.metadata.model = model;
    next.metadata.reasoning_effort = reasoning_effort;
    next.metadata.permission_mode = permission_mode;
    next.version = match salt {
        Some(s) => answer_version_with_salt(s, &next.version, &sig),
        None => answer_version(&next.version, &sig),
    };
    next
}
