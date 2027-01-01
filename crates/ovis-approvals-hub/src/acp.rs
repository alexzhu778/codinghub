//! Port of `server/approvals/acp.ts`.
//!
//! Converts pending ACP `session/request_permission` requests and ACP questions into
//! [`InteractivePrompt`] cards (`acp_card`, `acp_prompt`) and routes answers back to
//! the ACP keeper client (`answer_acp_prompt`).

use indexmap::IndexMap;
use ovis_acp_protocol::{AcpApproval, AcpOption, AcpToolCall, AnswerOutcome};
use ovis_acp_tasks::{CurrentQuestion, QuestionInput, QuestionRespondResult};
use ovis_dialogs_core::shared::{
    english_of_card_text, own, CardText, InteractivePrompt, InteractivePromptOption, OwnText,
    PromptAnswer, PromptKind,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::hub::{showable, CARD_BODY_MAX};
use crate::relay::hex_encode;

const INCOMPLETE_KEY: &str =
    "This request cannot be shown in full. Press F4 in the terminal to read it.";
const TITLE_KEY: &str = "Permission request";
const QUESTION_KEY: &str = "Choose an option";

/// Injectable ACP keeper client interface (`KeeperClient` surface used by `acp.ts`).
pub trait AcpClient {
    fn pending(&self) -> Vec<AcpApproval>;
    fn status(&self) -> &str;
    fn current_question(&self) -> Option<&CurrentQuestion>;
    fn respond_question(
        &mut self,
        prompt_id: &str,
        parent_mode: Option<&str>,
        input: &QuestionInput,
    ) -> QuestionRespondResult;
    fn answer_approval(&mut self, keeper_id: &str, option_id: &str) -> AnswerOutcome;
}

/// The ACP child running in a pane, as the prompt routes look it up (`AcpCards` in `acp.ts`).
pub trait AcpCards {
    fn for_pane(&self, pane_id: &str) -> Option<(&str, &dyn AcpClient)>;
    fn for_pane_mut(&mut self, pane_id: &str) -> Option<(&str, &mut dyn AcpClient)>;
}

fn non_empty_str(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn is_safe_shell_word(word: &str) -> bool {
    !word.is_empty()
        && word.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b'=' | b',' | b'-'
                )
        })
}

fn shell_quote_always(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Formats the agent's command, other input, and content in display order (`words` in `acp.ts`).
fn words(tool_call: &AcpToolCall) -> Option<Vec<String>> {
    let input = tool_call.raw_input.as_object();
    let command = input.and_then(|m| m.get("command"));

    let mut shown: Vec<String> = match command {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) if arr.iter().all(Value::is_string) => {
            let joined = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|word| {
                    if is_safe_shell_word(word) {
                        word.to_owned()
                    } else {
                        shell_quote_always(word)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            vec![joined]
        }
        _ if tool_call.raw_input.is_null() || input.is_some_and(Map::is_empty) => Vec::new(),
        _ => vec![serde_json::to_string_pretty(&tool_call.raw_input).ok()?],
    };

    if let Some(map) = input {
        if matches!(command, Some(Value::String(_) | Value::Array(_))) {
            let mut rest = Map::new();
            for (k, v) in map {
                if k != "command" {
                    rest.insert(k.clone(), v.clone());
                }
            }
            if !rest.is_empty() {
                shown.push(serde_json::to_string_pretty(&Value::Object(rest)).ok()?);
            }
        }
    }

    if !tool_call.content.is_null() && !tool_call.content.is_array() {
        return None;
    }
    if let Some(items) = tool_call.content.as_array() {
        for item in items {
            let entry = item.as_object()?;
            let entry_type = entry.get("type").and_then(Value::as_str)?;
            let said: Option<String> = match entry_type {
                "content" => entry
                    .get("content")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get("text"))
                    .and_then(non_empty_str)
                    .map(str::to_owned),
                "diff" => {
                    let parts: Vec<&str> = ["path", "oldText", "newText"]
                        .iter()
                        .filter_map(|k| entry.get(*k).and_then(non_empty_str))
                        .collect();
                    if parts.is_empty() {
                        None
                    } else {
                        Some(parts.join("\n"))
                    }
                }
                _ => None,
            };
            shown.push(said?);
        }
    }
    Some(shown)
}

struct AcpChoices {
    body: Option<String>,
    options: Vec<AcpOption>,
    hidden: bool,
}

fn choices(approval: &AcpApproval) -> AcpChoices {
    let words_shown = words(&approval.tool_call).map(|parts| parts.join("\n\n"));
    let title = approval
        .tool_call
        .title
        .as_deref()
        .filter(|s| !s.is_empty());
    let hidden = title.is_some_and(|t| !showable(t))
        || words_shown
            .as_ref()
            .is_none_or(|w| w.encode_utf16().count() > CARD_BODY_MAX || !showable(w));
    let options: Vec<AcpOption> = if hidden {
        approval
            .options
            .iter()
            .filter(|o| matches!(o.kind.as_str(), "reject_once" | "reject_always" | "cancel"))
            .cloned()
            .collect()
    } else {
        approval.options.clone()
    };
    let body = if hidden {
        Some(english_of_card_text(&own(INCOMPLETE_KEY)))
    } else {
        words_shown.filter(|w| !w.is_empty())
    };
    AcpChoices {
        body,
        options,
        hidden,
    }
}

/// Computes the deterministic card id for an ACP approval (`cardId` in `acp.ts`).
#[must_use]
pub fn acp_card_id(approval: &AcpApproval) -> String {
    let digest = Sha256::digest(approval.raw.as_bytes());
    format!("acp.{}.{}", approval.keeper_id, hex_encode(&digest[..8]))
}

/// Builds an [`InteractivePrompt`] card from an ACP approval (`acpCard` in `acp.ts`).
#[must_use]
pub fn acp_card(harness: &str, approval: &AcpApproval) -> InteractivePrompt {
    let title = approval
        .tool_call
        .title
        .as_deref()
        .filter(|s| !s.is_empty());
    let own_title = title.is_none_or(|t| !showable(t));
    let title_ct = own(TITLE_KEY);
    let question_ct = own(QUESTION_KEY);
    let incomplete_ct = own(INCOMPLETE_KEY);
    let AcpChoices {
        body,
        options,
        hidden,
    } = choices(approval);

    let own_text = OwnText {
        title: own_title.then(|| title_ct.clone()),
        question: Some(question_ct.clone()),
        body: hidden.then_some(incomplete_ct),
        labels: None,
        descriptions: None,
        steps: None,
    };

    InteractivePrompt {
        id: acp_card_id(approval),
        agent: harness.to_owned(),
        kind: PromptKind::Approval,
        title: if own_title {
            english_of_card_text(&title_ct)
        } else {
            title.unwrap_or_default().to_owned()
        },
        question: english_of_card_text(&question_ct),
        body,
        options: options
            .into_iter()
            .map(|o| InteractivePromptOption {
                action: None,
                label: o.name,
                description: None,
                recommended: None,
            })
            .collect(),
        multi_select: false,
        text_format: None,
        optional: None,
        checks_with_text: None,
        drafts_saved: None,
        custom_option_index: None,
        queued: None,
        steps: None,
        answers: None,
        can_step_back: None,
        can_step_next: None,
        default_option_index: None,
        default_option_indices: None,
        default_custom_text: None,
        fallback: None,
        plan_file: None,
        screen_words: None,
        option_preview: None,
        own_text: Some(own_text),
    }
}

/// Returns ACP's option kinds in the same order as the card's visible choices (`acpCardKinds` in `acp.ts`).
#[must_use]
pub fn acp_card_kinds(approval: &AcpApproval) -> Vec<Option<&'static str>> {
    choices(approval)
        .options
        .into_iter()
        .map(|o| match o.kind.as_str() {
            "allow_once" => Some("allow_once"),
            "allow_always" => Some("allow_always"),
            "reject_once" => Some("reject_once"),
            "reject_always" => Some("reject_always"),
            _ => None,
        })
        .collect()
}

/// Returns the card a pane's ACP child shows now: its oldest open permission request,
/// or its current non-parent question, or `None` (`acpPrompt` in `acp.ts`).
#[must_use]
pub fn acp_prompt(harness: &str, client: &dyn AcpClient) -> Option<InteractivePrompt> {
    let pending = client.pending();
    if let Some(oldest) = pending.first() {
        return Some(acp_card(harness, oldest));
    }
    let q = client.current_question()?;
    if q.parent {
        return None;
    }
    let title_ct = own("Question");
    let label_ct = own(if q.field.is_some() {
        "Type your answer"
    } else {
        "Cancel"
    });
    let mut options: Vec<InteractivePromptOption> = q
        .field
        .as_ref()
        .map(|f| {
            f.choices
                .iter()
                .map(|c| InteractivePromptOption {
                    action: None,
                    label: c.label.clone(),
                    description: c.description.clone(),
                    recommended: None,
                })
                .collect()
        })
        .unwrap_or_default();

    let custom = q.field.as_ref().and_then(|f| {
        f.custom
            .as_deref()
            .is_some_and(|c| !c.is_empty())
            .then_some(options.len())
    });
    let mut labels: IndexMap<String, CardText> = IndexMap::new();
    if custom.is_some() || q.field.is_none() {
        labels.insert(options.len().to_string(), label_ct.clone());
        options.push(InteractivePromptOption {
            action: None,
            label: english_of_card_text(&label_ct),
            description: None,
            recommended: None,
        });
    }

    let question_text = q
        .field
        .as_ref()
        .map(|f| f.prompt.clone())
        .or_else(|| q.message.clone())
        .unwrap_or_else(|| english_of_card_text(&title_ct));
    let own_question = (q.field.is_none() && q.message.is_none()).then(|| title_ct.clone());
    let multi_select = q.field.as_ref().is_some_and(|f| f.multiple);
    let optional = q.field.as_ref().and_then(|f| f.optional.then_some(true));
    let checks_with_text = q.field.as_ref().and_then(|f| {
        (f.multiple && f.custom.as_deref().is_some_and(|c| !c.is_empty())).then_some(true)
    });

    Some(InteractivePrompt {
        id: q.id.clone(),
        agent: harness.to_owned(),
        kind: PromptKind::Question,
        title: english_of_card_text(&title_ct),
        question: question_text,
        body: None,
        options,
        multi_select,
        text_format: None,
        optional,
        checks_with_text,
        drafts_saved: None,
        custom_option_index: custom,
        queued: None,
        steps: None,
        answers: None,
        can_step_back: None,
        can_step_next: None,
        default_option_index: None,
        default_option_indices: None,
        default_custom_text: None,
        fallback: None,
        plan_file: None,
        screen_words: None,
        option_preview: None,
        own_text: Some(OwnText {
            title: Some(title_ct),
            question: own_question,
            body: None,
            labels: Some(labels),
            descriptions: None,
            steps: None,
        }),
    })
}

/// Answers an ACP card (`answerAcpPrompt` in `acp.ts`).
pub fn answer_acp_prompt(client: &mut dyn AcpClient, body: &PromptAnswer) -> QuestionRespondResult {
    let prompt_id = &body.prompt_id;
    if prompt_id.starts_with("question.") {
        if !client.pending().is_empty() || client.status() != "blocked" {
            return QuestionRespondResult::Changed;
        }
        let choices_len = client
            .current_question()
            .and_then(|q| q.field.as_ref())
            .map(|f| f.choices.len());
        let indices: Vec<usize> = if let Some(ref list) = body.option_indices {
            list.clone()
        } else {
            match body.option_index {
                None => Vec::new(),
                Some(idx) if body.custom_text.is_some() && choices_len == Some(idx) => Vec::new(),
                Some(idx) => vec![idx],
            }
        };
        let input = QuestionInput {
            indices,
            text: body.custom_text.clone(),
        };
        return client.respond_question(prompt_id, None, &input);
    }

    let pending = client.pending();
    let Some(asked) = pending.iter().find(|req| acp_card_id(req) == *prompt_id) else {
        return QuestionRespondResult::Changed;
    };
    let Some(option_index) = body.option_index else {
        return QuestionRespondResult::Invalid;
    };
    let visible = choices(asked).options;
    let Some(option) = visible.get(option_index) else {
        return QuestionRespondResult::Invalid;
    };
    match client.answer_approval(&asked.keeper_id, &option.option_id) {
        AnswerOutcome::Won => QuestionRespondResult::Answered,
        AnswerOutcome::Lost | AnswerOutcome::Gone => QuestionRespondResult::Changed,
    }
}
