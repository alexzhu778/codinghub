//! 1:1 Rust port of Ovis `server/codex-question.ts` (plus `askOf` request parsing).
//!
//! Binds parsed `codex-question` cards to pending Codex `request_user_input` server
//! requests, determines when a question is closed, and validates structured data answers.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

pub use ovis_approvals_ext::codex_status::{CodexAsk, CodexQuestion, CodexQuestionOption};

/// Option entry on a parsed prompt card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPromptOption {
    /// Option label.
    pub label: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
}

/// Subset of `CodexParsedPrompt` inspected and updated by `codex-question`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexParsedPrompt {
    /// Card identifier (re-hashed by [`with_served_ask`] when bound).
    pub id: String,
    /// Responder identifier (e.g. `"codex-question"`).
    pub responder: String,
    /// Displayed question text.
    pub question: String,
    /// Displayed options in order.
    pub options: Vec<ParsedPromptOption>,
    /// Whether the card represents multi-step native tabs (`nativeSteps !== undefined`).
    #[serde(default)]
    pub has_native_steps: bool,
    /// Bound Codex server request key, if any.
    #[serde(default)]
    pub served_ask: Option<String>,
}

/// User answer payload submitted for a prompt card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexPromptAnswer {
    /// Pane identifier.
    #[serde(default)]
    pub pane_id: Option<String>,
    /// Prompt identifier.
    #[serde(default)]
    pub prompt_id: Option<String>,
    /// Single selected option index.
    #[serde(default)]
    pub option_index: Option<i64>,
    /// Multiple selected option indices.
    #[serde(default)]
    pub option_indices: Option<Vec<i64>>,
    /// Custom free-form note text.
    #[serde(default)]
    pub custom_text: Option<String>,
    /// Navigate backward in multi-step prompt.
    #[serde(default)]
    pub step_back: Option<bool>,
    /// Navigate forward in multi-step prompt.
    #[serde(default)]
    pub step_next: Option<bool>,
    /// Jump to specific step index.
    #[serde(default)]
    pub step_index: Option<i64>,
    /// Draft text.
    #[serde(default)]
    pub draft: Option<String>,
}

/// Answer values map entry (`{ "answers": [...] }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAnswerValues {
    /// Selected answer labels.
    pub answers: Vec<String>,
}

/// Structured answers map sent back to Codex (`{ "<question_id>": { "answers": ["<label>"] } }`).
pub type CodexQuestionAnswers = IndexMap<String, CodexAnswerValues>;

/// Outcome of [`answer_served`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerServedOutcome {
    /// Answer was delivered as data to the Codex server.
    Sent,
    /// Question is already closed/resolved; no key may be sent.
    Gone,
    /// Answer must be handled by the TUI via keystrokes (`null` in TS).
    DelegateToTui,
}

/// Backend interface abstracting `server/approvals/codex.ts` served-question state.
pub trait CodexServedQuestionsBackend {
    /// Currently waiting question requests for `pane_id`.
    fn served_questions(&self, pane_id: &str) -> Vec<CodexAsk>;

    /// Recently answered question requests for `pane_id`.
    fn served_answered(&self, pane_id: &str) -> Vec<CodexAsk>;

    /// Whether the server explicitly reports no question waiting on `pane_id`.
    fn served_waits_on_none(&self, pane_id: &str) -> bool;

    /// Sends structured answers for `(pane_id, key)`; returns `true` if delivered.
    fn answer_served_question(
        &mut self,
        pane_id: &str,
        key: &str,
        answers: &CodexQuestionAnswers,
    ) -> bool;
}

/// Parses an `item/tool/requestUserInput` `params` JSON object into a [`CodexAsk`].
pub fn parse_codex_ask_request(key: impl Into<String>, params: &Value) -> Result<CodexAsk> {
    let key_str = key.into();
    let obj = params.as_object().ok_or_else(|| {
        Error::InvalidFormat("Codex ask params must be a JSON object".to_string())
    })?;
    let thread_id = obj
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::InvalidFormat("Missing threadId".to_string()))?;
    let turn_id = obj
        .get("turnId")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::InvalidFormat("Missing turnId".to_string()))?;
    let item_id = obj
        .get("itemId")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::InvalidFormat("Missing itemId".to_string()))?;
    let questions_arr = obj
        .get("questions")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| Error::InvalidFormat("Missing or empty questions array".to_string()))?;

    let mut questions = Vec::with_capacity(questions_arr.len());
    for q in questions_arr {
        let q_obj = q
            .as_object()
            .ok_or_else(|| Error::InvalidFormat("Question must be an object".to_string()))?;
        let id = q_obj
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidFormat("Question missing id".to_string()))?;
        let header = q_obj
            .get("header")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidFormat("Question missing header".to_string()))?;
        let question = q_obj
            .get("question")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidFormat("Question missing question text".to_string()))?;

        let options = match q_obj.get("options") {
            None | Some(Value::Null) => None,
            Some(Value::Array(opts)) => {
                let mut parsed_opts = Vec::with_capacity(opts.len());
                for opt in opts {
                    let opt_obj = opt.as_object().ok_or_else(|| {
                        Error::InvalidFormat("Option must be an object".to_string())
                    })?;
                    let label = opt_obj
                        .get("label")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::InvalidFormat("Option missing label".to_string()))?;
                    let description = opt_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            Error::InvalidFormat("Option missing description".to_string())
                        })?;
                    parsed_opts.push(CodexQuestionOption {
                        label: label.to_string(),
                        description: description.to_string(),
                    });
                }
                Some(parsed_opts)
            }
            Some(_) => {
                return Err(Error::InvalidFormat(
                    "Question options must be an array or null".to_string(),
                ));
            }
        };

        questions.push(CodexQuestion {
            id: id.to_string(),
            header: header.to_string(),
            question: question.to_string(),
            options,
            is_other: q_obj.get("isOther").and_then(Value::as_bool) == Some(true),
            is_secret: q_obj.get("isSecret").and_then(Value::as_bool) == Some(true),
        });
    }

    Ok(CodexAsk {
        key: key_str,
        thread_id: thread_id.to_string(),
        turn_id: turn_id.to_string(),
        item_id: item_id.to_string(),
        questions,
    })
}

/// Returns whether `ask` is the single non-secret question shown whole by `card`
/// with the exact same question text and option labels in the same order.
#[must_use]
pub fn shows(card: &CodexParsedPrompt, ask: &CodexAsk) -> bool {
    if ask.questions.len() != 1 {
        return false;
    }
    let question = &ask.questions[0];
    if question.is_secret || question.question != card.question {
        return false;
    }
    let Some(ref ask_options) = question.options else {
        return false;
    };
    if ask_options.len() != card.options.len() {
        return false;
    }
    ask_options
        .iter()
        .zip(card.options.iter())
        .all(|(a, b)| a.label == b.label)
}

fn is_question(card: &CodexParsedPrompt) -> bool {
    card.responder == "codex-question"
}

#[derive(Serialize)]
struct BoundCardHashPayload<'a> {
    card: &'a str,
    thread: &'a str,
    request: &'a str,
}

fn bound_card_id(card_id: &str, thread_id: &str, request_key: &str) -> String {
    let payload = serde_json::to_string(&BoundCardHashPayload {
        card: card_id,
        thread: thread_id,
        request: request_key,
    })
    .unwrap_or_default();
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex.chars().take(12).collect()
}

/// Binds `card` to the unique waiting server request it shows, re-hashing `id` to cover
/// `(card.id, ask.thread_id, ask.key)` and setting `served_ask`.
#[must_use]
pub fn with_served_ask(
    pane_id: &str,
    card: &CodexParsedPrompt,
    backend: &dyn CodexServedQuestionsBackend,
) -> CodexParsedPrompt {
    if !is_question(card) || card.has_native_steps {
        return card.clone();
    }
    let waiting: Vec<CodexAsk> = backend
        .served_questions(pane_id)
        .into_iter()
        .filter(|ask| shows(card, ask))
        .collect();
    if waiting.len() != 1 {
        return card.clone();
    }
    let ask = &waiting[0];
    let mut bound = card.clone();
    bound.id = bound_card_id(&card.id, &ask.thread_id, &ask.key);
    bound.served_ask = Some(ask.key.clone());
    bound
}

/// Returns whether the pane's Codex server says the question shown by `card` no longer accepts answers.
#[must_use]
pub fn question_closed(
    pane_id: &str,
    card: &CodexParsedPrompt,
    backend: &dyn CodexServedQuestionsBackend,
) -> bool {
    if !is_question(card) {
        return false;
    }
    if let Some(ref served_key) = card.served_ask {
        return !backend
            .served_questions(pane_id)
            .iter()
            .any(|ask| &ask.key == served_key);
    }
    backend.served_waits_on_none(pane_id)
        || (!card.has_native_steps
            && backend
                .served_answered(pane_id)
                .iter()
                .any(|ask| shows(card, ask)))
}

/// Converts a single-option [`CodexPromptAnswer`] into Codex's structured answer payload,
/// or returns `None` for any answer that must stay with the TUI.
#[must_use]
pub fn served_answers(ask: &CodexAsk, body: &CodexPromptAnswer) -> Option<CodexQuestionAnswers> {
    let question = ask.questions.first()?;
    let idx = body.option_index.and_then(|i| usize::try_from(i).ok())?;
    let option = question.options.as_ref()?.get(idx)?;
    if body.option_indices.is_some()
        || body.custom_text.is_some()
        || body.step_back.is_some()
        || body.step_next.is_some()
        || body.step_index.is_some()
        || body.draft.is_some()
    {
        return None;
    }
    let mut out = CodexQuestionAnswers::new();
    out.insert(
        question.id.clone(),
        CodexAnswerValues {
            answers: vec![option.label.clone()],
        },
    );
    Some(out)
}

/// Attempts to answer `card` as structured data via the Codex server.
pub fn answer_served(
    pane_id: &str,
    card: &CodexParsedPrompt,
    body: &CodexPromptAnswer,
    backend: &mut dyn CodexServedQuestionsBackend,
) -> AnswerServedOutcome {
    if question_closed(pane_id, card, backend) {
        return AnswerServedOutcome::Gone;
    }
    let Some(ref served_key) = card.served_ask else {
        return AnswerServedOutcome::DelegateToTui;
    };
    let ask = backend
        .served_questions(pane_id)
        .into_iter()
        .find(|waiting| &waiting.key == served_key);
    let Some(ask) = ask else {
        return AnswerServedOutcome::DelegateToTui;
    };
    let Some(answers) = served_answers(&ask, body) else {
        return AnswerServedOutcome::DelegateToTui;
    };
    if backend.answer_served_question(pane_id, &ask.key, &answers) {
        AnswerServedOutcome::Sent
    } else {
        AnswerServedOutcome::Gone
    }
}
