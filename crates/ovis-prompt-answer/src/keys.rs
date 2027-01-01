//! Key-plan generation (`answer_keys`) for all 9 supported engines.
//!
//! Pure 1:1 port of `answerKeys()` from `work/ovis/server/prompt.ts` (pruned to the 9 engines:
//! `agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

use indexmap::IndexSet;
use js_blank::js_trim;
use ovis_dialogs_core::shared::{
    key, key_steps, navigation_keys, AnswerStep, ParsedPrompt, PromptAnswer,
};

use crate::error::PromptAnswerError;

/// Responders whose inline custom-answer editor is strictly single-line and rejects any control
/// character before trimming.
#[must_use]
pub fn single_line_inline_editor(responder: &str) -> bool {
    matches!(responder, "pi-ask-question" | "pi-questionnaire-question")
}

/// Checks whether `text` contains any C0 (`0x00..=0x1F`) or C1/DEL (`0x7F..=0x9F`) control char.
fn has_any_control_char(text: &str) -> bool {
    text.chars().any(|c| {
        let cp = c as u32;
        cp <= 0x1F || (0x7F..=0x9F).contains(&cp)
    })
}

/// Checks `/[\u0000-\u0009\u000b\u000c\u000e-\u001f\u007f-\u009f]|\r(?!\n)/` for `agy-question`.
fn has_agy_forbidden_control_char(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let cp = c as u32;
        if cp == 0x0D {
            if chars.peek() != Some(&'\n') {
                return true;
            }
            continue;
        }
        if cp == 0x0A {
            continue;
        }
        if cp <= 0x1F || (0x7F..=0x9F).contains(&cp) {
            return true;
        }
    }
    false
}

/// Deduplicates indices in first-seen order (matching JS `[...new Set(indices)]`).
fn dedup_indices(indices: &[usize]) -> Vec<usize> {
    let mut set = IndexSet::with_capacity(indices.len());
    for &idx in indices {
        set.insert(idx);
    }
    set.into_iter().collect()
}

/// Computes the exact sequence of terminal [`AnswerStep`]s needed to deliver `answer` to `parsed`.
///
/// Reuses `ovis_dialogs_core::shared::{key_steps, navigation_keys}` and any per-reader
/// `custom_steps` / `multi_steps` / `option_steps` closures attached to `parsed`.
pub fn answer_keys(
    parsed: &ParsedPrompt,
    answer: &PromptAnswer,
) -> Result<Vec<AnswerStep>, PromptAnswerError> {
    if parsed.pi_questionnaire_input.is_some() {
        return Err(PromptAnswerError::InvalidAnswer(
            "Finish or cancel the terminal-owned questionnaire draft in the terminal.".to_string(),
        ));
    }

    let combined = parsed.prompt.checks_with_text == Some(true)
        && parsed.prompt.multi_select
        && answer.option_indices.is_some()
        && answer.custom_text.is_some()
        && answer.option_index.is_none();

    let supplied = usize::from(answer.option_index.is_some())
        + usize::from(answer.option_indices.is_some())
        + usize::from(answer.custom_text.is_some());

    if supplied != 1 && !combined {
        return Err(PromptAnswerError::InvalidAnswer(
            "Exactly one answer is required.".to_string(),
        ));
    }

    if let Some(raw_custom) = answer.custom_text.as_deref() {
        if single_line_inline_editor(&parsed.responder) && has_any_control_char(raw_custom) {
            return Err(PromptAnswerError::InvalidAnswer(
                "Custom answers must be one line without control characters.".to_string(),
            ));
        }
        if parsed.responder == "agy-question" && has_agy_forbidden_control_char(raw_custom) {
            return Err(PromptAnswerError::InvalidAnswer(
                "Custom text contains unsupported control characters.".to_string(),
            ));
        }

        let text = js_trim(raw_custom);
        let custom_menu_index = match parsed.custom_menu_index {
            Some(idx)
                if !text.is_empty()
                    && (!parsed.prompt.multi_select
                        || parsed.responder == "claude-question"
                        || parsed.prompt.checks_with_text == Some(true)) =>
            {
                idx
            }
            _ => {
                return Err(PromptAnswerError::InvalidAnswer(
                    "This prompt does not accept a custom answer.".to_string(),
                ));
            }
        };

        let picked = if let Some(indices) = answer.option_indices.as_deref() {
            let deduped = dedup_indices(indices);
            if deduped
                .iter()
                .any(|&choice| choice >= parsed.prompt.options.len())
            {
                return Err(PromptAnswerError::InvalidAnswer(
                    "An option index is outside the displayed range.".to_string(),
                ));
            }
            if parsed.custom_steps.is_none() {
                return Err(PromptAnswerError::InvalidAnswer(
                    "This prompt does not take ticks and typed text together.".to_string(),
                ));
            }
            Some(deduped)
        } else {
            None
        };

        if let Some(custom_steps) = parsed.custom_steps.as_ref() {
            return Ok(custom_steps(text, picked.as_deref()));
        }

        let nav_delta = custom_menu_index as isize - parsed.selected_index;
        if parsed.prompt.multi_select {
            let mut steps = key_steps(&navigation_keys(nav_delta));
            steps.push(AnswerStep::text(text));
            steps.extend(key_steps(&[key::DOWN.to_string(), key::ENTER.to_string()]));
            return Ok(steps);
        }

        let mut navigation = navigation_keys(nav_delta);
        if !matches!(
            parsed.responder.as_str(),
            "claude-question"
                | "claude-plan"
                | "codex-question"
                | "codex-async-question"
                | "pi-input"
        ) {
            navigation.push(key::ENTER.to_string());
        }
        if parsed.responder == "codex-question" {
            navigation.push(key::TAB.to_string());
        }
        if parsed.responder == "pi-input" {
            navigation.push("ctrl+k".to_string());
            navigation.push("ctrl+u".to_string());
        }

        let mut steps = key_steps(&navigation);
        steps.push(AnswerStep::text(text));
        steps.extend(key_steps(&[key::ENTER.to_string()]));
        return Ok(steps);
    }

    if let Some(indices) = answer.option_indices.as_deref() {
        if !parsed.prompt.multi_select || indices.is_empty() {
            return Err(PromptAnswerError::InvalidAnswer(
                "This prompt requires one or more selections.".to_string(),
            ));
        }
        let choices = dedup_indices(indices);
        if choices
            .iter()
            .any(|&choice| choice >= parsed.prompt.options.len())
        {
            return Err(PromptAnswerError::InvalidAnswer(
                "An option index is outside the displayed range.".to_string(),
            ));
        }
        if let Some(multi_steps) = parsed.multi_steps.as_ref() {
            return Ok(multi_steps(&choices));
        }
        let desired: IndexSet<usize> = choices.into_iter().collect();
        let checked: IndexSet<usize> = parsed.checked_option_indices.iter().copied().collect();
        let toggles: Vec<usize> = (0..parsed.prompt.options.len())
            .filter(|idx| desired.contains(idx) != checked.contains(idx))
            .collect();

        let mut cursor = parsed.selected_index;
        let mut keys: Vec<String> = Vec::new();
        for option_index in toggles {
            keys.extend(navigation_keys(option_index as isize - cursor));
            let toggle_key = if parsed.responder == "omp-question" {
                key::SPACE
            } else {
                key::ENTER
            };
            keys.push(toggle_key.to_string());
            cursor = option_index as isize;
        }

        if parsed.responder == "omp-question" {
            keys.push(key::TAB.to_string());
            keys.push(key::ENTER.to_string());
        } else if parsed.responder == "claude-question" {
            keys.push(key::RIGHT.to_string());
        } else {
            return Err(PromptAnswerError::InvalidAnswer(
                "This agent does not support multiple selections.".to_string(),
            ));
        }
        return Ok(key_steps(&keys));
    }

    let Some(index) = answer.option_index else {
        return Err(PromptAnswerError::InvalidAnswer(
            "A valid option index is required.".to_string(),
        ));
    };

    if index >= parsed.prompt.options.len()
        || parsed.prompt.custom_option_index == Some(index)
        || parsed.prompt.multi_select
    {
        return Err(PromptAnswerError::InvalidAnswer(
            "A valid option index is required.".to_string(),
        ));
    }

    if let Some(option_steps) = parsed.option_steps.as_ref() {
        if let Some(steps) = option_steps.get(index) {
            return Ok(steps.clone());
        }
        return Err(PromptAnswerError::InvalidAnswer(
            "A valid option index is required.".to_string(),
        ));
    }

    if parsed.reject_with_escape_index == Some(index as isize) {
        return Ok(key_steps(&[key::ESCAPE.to_string()]));
    }

    let mut keys = navigation_keys(index as isize - parsed.selected_index);
    keys.push(key::ENTER.to_string());
    Ok(key_steps(&keys))
}
