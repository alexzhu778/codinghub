#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub use ovis_dialogs_core as core_compat;
pub mod js_blank;
pub mod pi;
pub mod pi_ask;
pub mod pi_ask_navigate;
pub mod pi_ask_user;
pub mod pi_questionnaire;
pub mod step_navigate;

use crate::core_compat::shared::{
    AnswerStep, ParsedPrompt, PromptAnswer, key, key_steps, key_steps_str, navigation_keys,
};
use crate::js_blank::js_trim;

/// Compute the key/text answer steps for a parsed Pi prompt (matching `server/prompt.ts:answerKeys`).
pub fn answer_keys(
    parsed: &ParsedPrompt,
    answer: &PromptAnswer,
) -> Result<Vec<AnswerStep>, String> {
    if parsed.pi_questionnaire_input.is_some() {
        return Err(
            "Finish or cancel the terminal-owned questionnaire draft in the terminal.".to_string(),
        );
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
        return Err("Exactly one answer is required.".to_string());
    }

    if let Some(custom_text) = &answer.custom_text {
        let single_line = matches!(
            parsed.responder.as_str(),
            "pi-ask-question" | "pi-questionnaire-question"
        );
        if single_line
            && custom_text.chars().any(|c| {
                let cp = c as u32;
                cp <= 0x1F || (0x7F..=0x9F).contains(&cp)
            })
        {
            return Err("Custom answers must be one line without control characters.".to_string());
        }
        let text = js_trim(custom_text);
        let Some(custom_menu_index) = parsed.custom_menu_index else {
            return Err("This prompt does not accept a custom answer.".to_string());
        };
        if text.is_empty()
            || (parsed.prompt.multi_select
                && parsed.responder != "claude-question"
                && parsed.prompt.checks_with_text != Some(true))
        {
            return Err("This prompt does not accept a custom answer.".to_string());
        }
        let mut picked: Option<Vec<usize>> = None;
        if let Some(indices) = &answer.option_indices {
            let mut deduped = Vec::new();
            for &idx in indices {
                if !deduped.contains(&idx) {
                    deduped.push(idx);
                }
            }
            if deduped.iter().any(|&c| c >= parsed.prompt.options.len()) {
                return Err("An option index is outside the displayed range.".to_string());
            }
            if parsed.custom_steps.is_none() {
                return Err("This prompt does not take ticks and typed text together.".to_string());
            }
            picked = Some(deduped);
        }
        if let Some(custom_steps) = &parsed.custom_steps {
            return Ok(custom_steps(text, picked.as_deref()));
        }
        let mut navigation = navigation_keys(custom_menu_index as isize - parsed.selected_index);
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
        if parsed.responder == "pi-input" {
            navigation.push("ctrl+k".to_string());
            navigation.push("ctrl+u".to_string());
        }
        let mut steps = key_steps(&navigation);
        steps.push(AnswerStep::text(text));
        steps.extend(key_steps_str(&[key::ENTER]));
        return Ok(steps);
    }

    if let Some(indices) = &answer.option_indices {
        if !parsed.prompt.multi_select || indices.is_empty() {
            return Err("This prompt requires one or more selections.".to_string());
        }
        let mut choices = Vec::new();
        for &idx in indices {
            if !choices.contains(&idx) {
                choices.push(idx);
            }
        }
        if choices.iter().any(|&c| c >= parsed.prompt.options.len()) {
            return Err("An option index is outside the displayed range.".to_string());
        }
        if let Some(multi_steps) = &parsed.multi_steps {
            return Ok(multi_steps(&choices));
        }
        return Err("This agent does not support multiple selections.".to_string());
    }

    let Some(index) = answer.option_index else {
        return Err("A valid option index is required.".to_string());
    };
    if index >= parsed.prompt.options.len()
        || parsed.prompt.custom_option_index == Some(index)
        || parsed.prompt.multi_select
    {
        return Err("A valid option index is required.".to_string());
    }
    if let Some(option_steps) = &parsed.option_steps {
        return option_steps
            .get(index)
            .cloned()
            .ok_or_else(|| "A valid option index is required.".to_string());
    }
    if parsed.reject_with_escape_index == Some(index as isize) {
        return Ok(key_steps_str(&[key::ESCAPE]));
    }
    let mut keys = navigation_keys(index as isize - parsed.selected_index);
    keys.push(key::ENTER.to_string());
    Ok(key_steps(&keys))
}

/// Parse an interactive Pi screen across Pi readers (respecting `is_pi_questionnaire_screen` reservation).
pub fn parse_pi_screen(screen: &str) -> Option<ParsedPrompt> {
    if pi_questionnaire::is_pi_questionnaire_screen(screen) {
        return None;
    }
    pi::parse_pi_thinking(screen)
        .or_else(|| pi::parse_pi_model(screen))
        .or_else(|| pi_ask::parse_pi_ask(screen, None))
        .or_else(|| pi::parse_pi_dialog(screen, false))
}
