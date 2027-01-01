//! Elicitation question queue and parent-window handoff (`server/acp/questions.ts`).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::acp::messages::Row;
use crate::acp::question_form::{QuestionAudience, QuestionField, question_form, showable};
use crate::js_blank::js_trim;

/// Parent-audience response window before automatic handoff to the person (30 s).
pub const QUESTION_WINDOW_MS: i64 = 30_000;

/// Settled outcome recorded for a question receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionOutcome {
    Answered,
    Cancelled,
}

/// Active question currently at the head of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentQuestion {
    pub id: String,
    pub field: Option<QuestionField>,
    pub message: Option<String>,
    pub parent: bool,
}

/// Input provided when responding to the current question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionInput {
    pub indices: Vec<usize>,
    pub text: Option<String>,
}

/// Outbound elicitation reply payload to send through the keeper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum QuestionReply {
    Cancel,
    Accept { content: IndexMap<String, Value> },
}

/// Result of validating and advancing a question response before/after keeper dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionResponseStep {
    /// Question changed or no longer matches the receipt/audience.
    Changed,
    /// Input failed validation against the current field schema.
    Invalid,
    /// Multi-step form advanced to the next step locally.
    Advanced,
    /// Final step (or cancel) ready to dispatch to the keeper.
    Dispatch {
        keeper_id: String,
        reply: QuestionReply,
        expected_mode: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct PendingQuestion {
    id: String,
    receipt: String,
    fields: Vec<QuestionField>,
    message: Option<String>,
    content: IndexMap<String, Value>,
    deadline: i64,
    step: usize,
}

fn sha256_hex_16(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Queue of pending `elicitation/create` questions for an ACP session (`KeeperQuestions` in TS).
#[derive(Debug, Default)]
pub struct KeeperQuestions {
    pending: IndexMap<String, PendingQuestion>,
    settled: IndexMap<String, QuestionOutcome>,
}

impl KeeperQuestions {
    /// Creates an empty question queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a new `from-agent` `elicitation/create` row.
    pub fn add(
        &mut self,
        harness: &str,
        row: &Row,
        id: &str,
        params: &Map<String, Value>,
        live: bool,
        now_ms: i64,
    ) {
        let form = if row.raw.len() <= 65_536 {
            question_form(harness, params)
        } else {
            None
        };
        let fields = form.as_ref().map_or_else(Vec::new, |f| f.fields.clone());
        let deadline = match (form.as_ref().map(|f| f.audience), live, row.ts) {
            (Some(QuestionAudience::Parent), true, Some(ts)) if ts != 0 => {
                let d = now_ms.min(ts).saturating_add(QUESTION_WINDOW_MS);
                if d > now_ms { d } else { 0 }
            }
            _ => 0,
        };

        self.remove(id, None);

        let message = params
            .get("message")
            .and_then(Value::as_str)
            .filter(|m| m.len() <= 4096 && showable(m))
            .map(str::to_owned);

        let receipt = format!("question.{}.{}", row.seq, sha256_hex_16(&row.raw));
        self.pending.insert(
            id.to_owned(),
            PendingQuestion {
                id: id.to_owned(),
                receipt,
                fields,
                message,
                content: IndexMap::new(),
                deadline,
                step: 0,
            },
        );
    }

    /// Removes a pending question and optionally records its settled outcome.
    pub fn remove(&mut self, id: &str, outcome: Option<QuestionOutcome>) {
        if let Some(item) = self.pending.shift_remove(id)
            && let Some(out) = outcome
        {
            self.remember(format!("{}.{}", item.receipt, item.step), out);
        }
    }

    /// Clears all pending questions without recording outcomes.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    /// Looks up the settled outcome for a question receipt.
    #[must_use]
    pub fn outcome(&self, receipt: &str) -> Option<QuestionOutcome> {
        self.settled.get(receipt).copied()
    }

    fn remember(&mut self, receipt: String, outcome: QuestionOutcome) {
        self.settled.insert(receipt, outcome);
        if self.settled.len() > 256 {
            self.settled.shift_remove_index(0);
        }
    }

    /// Returns the current head question, expiring its parent deadline if `now_ms >= deadline`.
    #[must_use]
    pub fn current(&mut self, now_ms: i64) -> Option<CurrentQuestion> {
        let (_, item) = self.pending.first_mut()?;
        if item.deadline <= now_ms {
            item.deadline = 0;
        }
        Some(CurrentQuestion {
            id: format!("{}.{}", item.receipt, item.step),
            field: item.fields.get(item.step).cloned(),
            message: item.message.clone(),
            parent: item.deadline != 0,
        })
    }

    /// Peeks the current head question without mutating deadlines (computes `parent` from `now_ms`).
    #[must_use]
    pub fn peek_current(&self, now_ms: i64) -> Option<CurrentQuestion> {
        let (_, item) = self.pending.first()?;
        let parent = item.deadline > now_ms;
        Some(CurrentQuestion {
            id: format!("{}.{}", item.receipt, item.step),
            field: item.fields.get(item.step).cloned(),
            message: item.message.clone(),
            parent,
        })
    }

    /// Advances timers: hands off any pending question whose parent deadline has passed.
    /// Returns `true` if any deadline expired.
    pub fn tick(&mut self, now_ms: i64) -> bool {
        let mut changed = false;
        for item in self.pending.values_mut() {
            if item.deadline != 0 && item.deadline <= now_ms {
                item.deadline = 0;
                changed = true;
            }
        }
        changed
    }

    /// Explicitly hands off the current parent-audience question to the person.
    pub fn handoff(&mut self, receipt: &str, now_ms: i64) -> bool {
        let Some(q) = self.current(now_ms) else {
            return false;
        };
        if q.id != receipt || !q.parent {
            return false;
        }
        if let Some((_, item)) = self.pending.first_mut() {
            item.deadline = 0;
            return true;
        }
        false
    }

    /// Validates a response to `receipt` and either advances to the next step or produces a
    /// [`QuestionResponseStep::Dispatch`] payload.
    pub fn prepare_response(
        &mut self,
        receipt: &str,
        parent_mode: Option<&str>,
        input: &QuestionInput,
        now_ms: i64,
    ) -> QuestionResponseStep {
        let parent = parent_mode.is_some();
        let Some(q) = self.current(now_ms) else {
            return QuestionResponseStep::Changed;
        };
        if q.id != receipt || q.parent != parent {
            return QuestionResponseStep::Changed;
        }
        let Some((_, item)) = self.pending.first_mut() else {
            return QuestionResponseStep::Changed;
        };

        let Some(field) = q.field else {
            if !parent && input.indices.len() == 1 && input.indices[0] == 0 {
                return QuestionResponseStep::Dispatch {
                    keeper_id: item.id.clone(),
                    reply: QuestionReply::Cancel,
                    expected_mode: None,
                };
            }
            return QuestionResponseStep::Invalid;
        };

        let mut picks: Vec<String> = Vec::new();
        for &idx in &input.indices {
            let Some(choice) = field.choices.get(idx) else {
                return QuestionResponseStep::Invalid;
            };
            if picks.contains(&choice.value) {
                return QuestionResponseStep::Invalid;
            }
            picks.push(choice.value.clone());
        }

        let skip = !parent
            && field.optional
            && picks.is_empty()
            && (input.text.as_deref() == Some("") || (field.multiple && input.text.is_none()));
        if !skip
            && let Some(text) = input.text.as_deref()
            && (field.custom.is_none() || js_trim(text).is_empty() || text.len() > 4096)
        {
            return QuestionResponseStep::Invalid;
        }
        if (!field.multiple && picks.len() > 1)
            || (!skip && picks.is_empty() && input.text.is_none())
        {
            return QuestionResponseStep::Invalid;
        }

        let mut content = item.content.clone();
        if !picks.is_empty() {
            let val = if field.multiple {
                Value::Array(picks.into_iter().map(Value::String).collect())
            } else {
                Value::String(picks.into_iter().next().unwrap_or_default())
            };
            content.insert(field.key.clone(), val);
        }
        if !skip && let (Some(custom_key), Some(text)) = (&field.custom, &input.text) {
            content.insert(custom_key.clone(), Value::String(text.clone()));
        }

        if item.step + 1 == item.fields.len() {
            return QuestionResponseStep::Dispatch {
                keeper_id: item.id.clone(),
                reply: QuestionReply::Accept { content },
                expected_mode: parent_mode.map(str::to_owned),
            };
        }

        for (k, v) in content {
            item.content.insert(k, v);
        }
        let receipt_owned = receipt.to_owned();
        item.step += 1;
        self.remember(receipt_owned, QuestionOutcome::Answered);
        QuestionResponseStep::Advanced
    }
}
