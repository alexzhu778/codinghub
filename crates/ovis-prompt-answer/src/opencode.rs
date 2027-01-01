//! OpenCode native permission and multi-step form answer routing (`answer_opencode_permission`,
//! `answer_opencode_form`, `open_code_pane_on`).

use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};
use js_blank::js_trim;
use ovis_dialogs_core::shared::{ParsedPrompt, PromptAnswer};
use ovis_opencode_core::opencode::opencode_session_id;
use ovis_opencode_core::opencode_prompt::{
    open_code_permissions_read, OpenCodeFormAnswerValue, OpenCodeFormDraft, OpenCodePromptState,
};
use ovis_prompt_detect::{OpenCodeFormMeta, PromptTracker};

use crate::error::PromptAnswerError;
use crate::host::PromptAnswerHost;

/// Maximum length (in UTF-16 code units / characters) for a single OpenCode custom answer.
pub const OPENCODE_CUSTOM_TEXT_MAX: usize = 12_000;
/// Maximum serialized byte length for an OpenCode form's `answers` object.
pub const OPENCODE_FORM_ANSWERS_MAX_BYTES: usize = 65_536;

/// Outcome of answering an OpenCode permission or question form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenCodeAnswerOutcome {
    /// Draft/navigation step saved locally without submitting to OpenCode yet.
    StepSaved,
    /// Final answer or permission decision was delivered natively to OpenCode.
    DeliveredNatively,
}

/// Checks whether Herdr still reports `pane_id` running OpenCode on `session_id` right now.
pub fn open_code_pane_on<H: PromptAnswerHost>(
    host: &mut H,
    open_code_state: &mut OpenCodePromptState,
    pane_id: &str,
    session_id: &str,
    deadline_at: u64,
) -> bool {
    if host.now_ms() > deadline_at {
        return false;
    }
    let before = open_code_state.checkpoint();
    let issued = open_code_state.begin_snapshot();
    let Ok(snapshot) = host.snapshot() else {
        return false;
    };
    let resolved = open_code_state.finish_snapshot(issued, snapshot);
    let now_i64 = host.now_ms() as i64;
    open_code_state.reconcile(&resolved.panes, &before, now_i64);
    resolved.panes.iter().any(|candidate| {
        candidate.pane_id == pane_id
            && candidate.agent.as_deref() == Some("opencode")
            && opencode_session_id(candidate).as_deref() == Some(session_id)
    })
}

/// Answers an OpenCode 2.x native permission request (`responder == "opencode-permission"`).
pub fn answer_opencode_permission<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    parsed: &ParsedPrompt,
    body: &PromptAnswer,
    deadline_at: u64,
) -> Result<OpenCodeAnswerOutcome, PromptAnswerError> {
    let Some(perm) = parsed.open_code_permission.as_ref() else {
        return Err(PromptAnswerError::prompt_changed());
    };

    let decision = body
        .option_index
        .and_then(|idx| perm.decisions.get(idx).copied());
    if decision.is_none()
        || body.option_indices.is_some()
        || body.custom_text.is_some()
        || body.step_back.is_some()
        || body.step_index.is_some()
        || body.draft.is_some()
    {
        return Err(PromptAnswerError::InvalidAnswer(
            "A valid option index is required.".to_string(),
        ));
    }
    let Some(decision) = decision else {
        return Err(PromptAnswerError::InvalidAnswer(
            "A valid option index is required.".to_string(),
        ));
    };

    let asking_n = tracker.askings.get(&body.pane_id).map(|a| a.n);
    if !open_code_pane_on(
        host,
        open_code_state,
        &body.pane_id,
        &perm.session_id,
        deadline_at,
    ) || host.is_aborted()
        || host.now_ms() > deadline_at
    {
        return Err(PromptAnswerError::prompt_changed());
    }

    let version = host.opencode_service_version()?;
    let supported = version.as_deref().is_some_and(open_code_permissions_read);
    if !supported {
        return Err(PromptAnswerError::ServiceUnavailable(
            "OpenCode service is not available. Your answer has not been sent.".to_string(),
        ));
    }

    let replied = host.reply_opencode_permission(&perm.session_id, &perm.request_id, decision)?;
    if replied.ok {
        let now = host.now_ms();
        tracker.form_answered(&body.pane_id, now);
        if tracker.askings.get(&body.pane_id).map(|a| a.n) == asking_n {
            tracker.asking_ended(&body.pane_id);
        }
        if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
            if entry.session_id == perm.session_id {
                if let Some(perms) = entry.permissions.as_mut() {
                    perms.retain(|r| r.id != perm.request_id);
                }
            }
        }
        return Ok(OpenCodeAnswerOutcome::DeliveredNatively);
    }
    if replied.status == 0 {
        return Err(PromptAnswerError::ReplyUnconfirmed(
            "OpenCode may have received your answer, but its reply did not arrive. Check the request before sending again.".to_string(),
        ));
    }
    if replied.status == 404 {
        return Err(PromptAnswerError::prompt_changed());
    }
    Err(PromptAnswerError::ReplyFailed {
        status: replied.status,
        message: format!(
            "Failed to reply to OpenCode's permission request (HTTP {}).",
            replied.status
        ),
    })
}

/// Checks whether the OpenCode form entry & asking are still bound and unmodified.
#[allow(clippy::too_many_arguments)]
fn opencode_form_current(
    host: &dyn PromptAnswerHost,
    tracker: &PromptTracker,
    open_code_state: &OpenCodePromptState,
    pane_id: &str,
    form: &OpenCodeFormMeta,
    parsed_id: &str,
    asking_n: Option<u64>,
    deadline_at: u64,
) -> bool {
    if host.is_aborted() || host.now_ms() > deadline_at {
        return false;
    }
    let Some(entry) = open_code_state.entries.get(pane_id) else {
        return false;
    };
    if entry.session_id != form.session_id || entry.revision != form.revision {
        return false;
    }
    let Some(asking) = tracker.askings.get(pane_id) else {
        return false;
    };
    Some(asking.n) == asking_n && asking.content.as_deref() == Some(parsed_id)
}

/// Answers or navigates an OpenCode multi-step question form (`responder == "opencode-question"`).
pub fn answer_opencode_form<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    parsed: &ParsedPrompt,
    form: &OpenCodeFormMeta,
    body: &PromptAnswer,
    deadline_at: u64,
) -> Result<OpenCodeAnswerOutcome, PromptAnswerError> {
    if !form.available {
        return Err(PromptAnswerError::ServiceUnavailable(
            "OpenCode service is not available. Your answer has not been sent.".to_string(),
        ));
    }

    let asking_n = tracker.askings.get(&body.pane_id).map(|a| a.n);
    let parsed_id = &parsed.prompt.id;

    let still_bound = |host: &mut H,
                       tracker: &PromptTracker,
                       open_code_state: &mut OpenCodePromptState|
     -> bool {
        opencode_form_current(
            host,
            tracker,
            open_code_state,
            &body.pane_id,
            form,
            parsed_id,
            asking_n,
            deadline_at,
        ) && open_code_pane_on(
            host,
            open_code_state,
            &body.pane_id,
            &form.session_id,
            deadline_at,
        ) && opencode_form_current(
            host,
            tracker,
            open_code_state,
            &body.pane_id,
            form,
            parsed_id,
            asking_n,
            deadline_at,
        )
    };

    if !still_bound(host, tracker, open_code_state) {
        return Err(PromptAnswerError::prompt_changed());
    }

    let navigating = body.step_back == Some(true) || body.step_index.is_some();
    let supplied = usize::from(body.option_index.is_some())
        + usize::from(body.option_indices.is_some())
        + usize::from(body.custom_text.is_some());
    let combined = parsed.prompt.multi_select
        && body.option_indices.is_some()
        && body.custom_text.is_some()
        && body.option_index.is_none();

    if supplied != 1 && !navigating && !combined {
        return Err(PromptAnswerError::InvalidAnswer(
            "Exactly one answer is required.".to_string(),
        ));
    }
    if (supplied > 1 && !combined)
        || (navigating && supplied != 0)
        || (body.step_back == Some(true) && body.step_index.is_some())
        || (!navigating && body.draft.is_some())
    {
        return Err(PromptAnswerError::InvalidAnswer(
            "Exactly one answer is required.".to_string(),
        ));
    }

    if navigating {
        let target_step = if let Some(step_idx) = body.step_index {
            if step_idx >= form.step_index {
                return Err(PromptAnswerError::InvalidAnswer(
                    "Invalid step index to step back to.".to_string(),
                ));
            }
            step_idx
        } else {
            form.step_index.checked_sub(1).ok_or_else(|| {
                PromptAnswerError::InvalidAnswer(
                    "Cannot step back from the first step.".to_string(),
                )
            })?
        };

        let now_i64 = host.now_ms() as i64;
        let existing_draft = open_code_state
            .entries
            .get(&body.pane_id)
            .and_then(|e| e.draft.clone());

        let mut draft = existing_draft.unwrap_or_else(|| OpenCodeFormDraft {
            form_id: form.form_id.clone(),
            step_index: target_step,
            answers: IndexMap::new(),
            updated_at: now_i64,
            unsent: HashMap::new(),
        });

        if let Some(body_draft) = body.draft.as_ref() {
            if body_draft.custom_text.encode_utf16().count() > OPENCODE_CUSTOM_TEXT_MAX
                || body_draft
                    .option_indices
                    .iter()
                    .any(|&idx| idx >= form.options.len())
                || (!parsed.prompt.multi_select && body_draft.option_indices.len() > 1)
                || (parsed.prompt.custom_option_index.is_none()
                    && !body_draft.custom_text.is_empty())
            {
                return Err(PromptAnswerError::InvalidAnswer(
                    "Invalid draft.".to_string(),
                ));
            }

            let selected: Vec<String> = body_draft
                .option_indices
                .iter()
                .filter_map(|&idx| form.options.get(idx).map(|o| o.value.clone()))
                .collect();
            let custom = body_draft.custom_text.clone();
            let val = if parsed.prompt.multi_select {
                let mut all = selected;
                if !custom.is_empty() {
                    all.push(custom);
                }
                OpenCodeFormAnswerValue::Multi(all)
            } else if !custom.is_empty() {
                OpenCodeFormAnswerValue::Single(custom)
            } else {
                OpenCodeFormAnswerValue::Single(selected.into_iter().next().unwrap_or_default())
            };
            draft.answers.insert(form.field_key.clone(), val);
        }

        let serialized_len = serde_json::to_string(&draft.answers)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        if serialized_len > OPENCODE_FORM_ANSWERS_MAX_BYTES {
            return Err(PromptAnswerError::InvalidAnswer(
                "The form answers are too large.".to_string(),
            ));
        }

        draft.step_index = target_step;
        draft.updated_at = now_i64;
        if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
            entry.draft = Some(draft);
            entry.updated_at = now_i64;
            entry.revision = entry.revision.saturating_add(1);
        }
        tracker.asking_ended(&body.pane_id);
        return Ok(OpenCodeAnswerOutcome::StepSaved);
    }

    let answer_value = if let (Some(raw_custom), None) =
        (body.custom_text.as_deref(), body.option_indices.as_deref())
    {
        let text = js_trim(raw_custom);
        if (text.is_empty() && parsed.prompt.optional != Some(true))
            || text.encode_utf16().count() > OPENCODE_CUSTOM_TEXT_MAX
            || (!text.is_empty() && parsed.prompt.custom_option_index.is_none())
        {
            return Err(PromptAnswerError::InvalidAnswer(
                "This prompt does not accept a custom answer.".to_string(),
            ));
        }
        if parsed.prompt.multi_select {
            OpenCodeFormAnswerValue::Multi(if text.is_empty() {
                Vec::new()
            } else {
                vec![text.to_string()]
            })
        } else {
            OpenCodeFormAnswerValue::Single(text.to_string())
        }
    } else if let Some(indices) = body.option_indices.as_deref() {
        if !parsed.prompt.multi_select
            || (indices.is_empty() && !combined && parsed.prompt.optional != Some(true))
        {
            return Err(PromptAnswerError::InvalidAnswer(
                "This prompt requires one or more selections.".to_string(),
            ));
        }
        let mut dedup = IndexSet::with_capacity(indices.len());
        for &idx in indices {
            if idx >= form.options.len() {
                return Err(PromptAnswerError::InvalidAnswer(
                    "An option index is outside the displayed range.".to_string(),
                ));
            }
            dedup.insert(idx);
        }
        let mut values: Vec<String> = dedup
            .into_iter()
            .filter_map(|idx| form.options.get(idx).map(|o| o.value.clone()))
            .collect();
        if let Some(raw_custom) = body.custom_text.as_deref() {
            let trimmed = js_trim(raw_custom);
            if trimmed.is_empty()
                || raw_custom.encode_utf16().count() > OPENCODE_CUSTOM_TEXT_MAX
                || parsed.prompt.custom_option_index.is_none()
            {
                return Err(PromptAnswerError::InvalidAnswer(
                    "This prompt does not accept a custom answer.".to_string(),
                ));
            }
            values.push(trimmed.to_string());
        }
        OpenCodeFormAnswerValue::Multi(values)
    } else {
        let Some(index) = body.option_index else {
            return Err(PromptAnswerError::InvalidAnswer(
                "A valid option index is required.".to_string(),
            ));
        };
        if index >= form.options.len()
            || parsed.prompt.custom_option_index == Some(index)
            || parsed.prompt.multi_select
        {
            return Err(PromptAnswerError::InvalidAnswer(
                "A valid option index is required.".to_string(),
            ));
        }
        let value = form
            .options
            .get(index)
            .map(|o| o.value.clone())
            .unwrap_or_default();
        OpenCodeFormAnswerValue::Single(value)
    };

    let now_i64 = host.now_ms() as i64;
    let existing_draft = open_code_state
        .entries
        .get(&body.pane_id)
        .and_then(|e| e.draft.clone());

    let mut draft = existing_draft.unwrap_or_else(|| OpenCodeFormDraft {
        form_id: form.form_id.clone(),
        step_index: form.step_index,
        answers: IndexMap::new(),
        updated_at: now_i64,
        unsent: HashMap::new(),
    });
    draft.answers.insert(form.field_key.clone(), answer_value);

    let serialized_len = serde_json::to_string(&draft.answers)
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    if serialized_len > OPENCODE_FORM_ANSWERS_MAX_BYTES {
        return Err(PromptAnswerError::InvalidAnswer(
            "The form answers are too large.".to_string(),
        ));
    }
    draft.updated_at = now_i64;
    if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
        entry.updated_at = now_i64;
    }

    let is_last_step = form.step_index + 1 >= form.total_steps;
    if !is_last_step {
        draft.step_index += 1;
        if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
            entry.draft = Some(draft);
            entry.revision = entry.revision.saturating_add(1);
        }
        tracker.asking_ended(&body.pane_id);
        return Ok(OpenCodeAnswerOutcome::StepSaved);
    }

    if host.opencode_service_version()?.is_none() {
        return Err(PromptAnswerError::ServiceUnavailable(
            "OpenCode service is not available.".to_string(),
        ));
    }

    if !still_bound(host, tracker, open_code_state) {
        return Err(PromptAnswerError::prompt_changed());
    }

    let reply_result = host.reply_opencode_form(&form.session_id, &form.form_id, &draft.answers)?;
    if reply_result.ok {
        let now = host.now_ms();
        let matches_entry = open_code_state
            .entries
            .get(&body.pane_id)
            .is_some_and(|e| e.session_id == form.session_id && e.revision == form.revision);
        if matches_entry {
            if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
                entry.draft = None;
                entry.form = None;
                entry.listed = None;
                entry.revision = entry.revision.saturating_add(1);
            }
            tracker.form_answered(&body.pane_id, now);
            if tracker.askings.get(&body.pane_id).map(|a| a.n) == asking_n {
                tracker.asking_ended(&body.pane_id);
            }
        }
        return Ok(OpenCodeAnswerOutcome::DeliveredNatively);
    }

    if reply_result.status == 0 {
        return Err(PromptAnswerError::ReplyUnconfirmed(
            "OpenCode may have received your answer, but its reply did not arrive. Check the question before sending again.".to_string(),
        ));
    }
    if !opencode_form_current(
        host,
        tracker,
        open_code_state,
        &body.pane_id,
        form,
        parsed_id,
        asking_n,
        deadline_at,
    ) {
        return Err(PromptAnswerError::prompt_changed());
    }
    if reply_result.status == 409 {
        if let Some(entry) = open_code_state.entries.get_mut(&body.pane_id) {
            entry.draft = None;
            entry.form = None;
            entry.listed = None;
            entry.revision = entry.revision.saturating_add(1);
        }
        return Err(PromptAnswerError::PromptChanged(
            "The form has already been settled.".to_string(),
        ));
    }

    Err(PromptAnswerError::ReplyFailed {
        status: reply_result.status,
        message: format!(
            "Failed to reply to OpenCode form (HTTP {}).",
            reply_result.status
        ),
    })
}
