//! Port of `ovis/server/claude-question.ts`.

use serde::{Deserialize, Serialize};

use crate::js_blank::is_js_blank;
use crate::protocol::{InteractivePrompt, PromptAnswer};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldQuestion {
    pub text: String,
    pub options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiple: Option<bool>,
}

/// Whether `card` shows `question` whole: single-select with identical option labels in the same order.
#[must_use]
pub fn shows_held_question(card: &InteractivePrompt, question: &HeldQuestion) -> bool {
    !card.multi_select
        && card.options.len() == question.options.len()
        && card
            .options
            .iter()
            .zip(&question.options)
            .all(|(option, expected)| option.label == *expected)
}

/// Returns the data answer Claude accepts for `body` on `card`'s held question, or `None`
/// when the answer must be delivered via terminal keys.
#[must_use]
pub fn held_question_answer(card: &InteractivePrompt, body: &PromptAnswer) -> Option<String> {
    if body.step_back.is_some()
        || body.step_next.is_some()
        || body.step_index.is_some()
        || body.draft.is_some()
        || body.option_indices.is_some()
        || (body.option_index.is_none() == body.custom_text.is_none())
    {
        return None;
    }

    if let Some(idx) = body.option_index {
        return card.options.get(idx).map(|opt| opt.label.clone());
    }

    let text = body.custom_text.as_deref()?;
    let typed = card.custom_option_index.is_some();
    if typed && !is_js_blank(text) {
        Some(text.to_string())
    } else {
        None
    }
}
