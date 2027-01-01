//! 1:1 Rust port of `ovis/server/opencode-prompt.ts` plus OpenCode form and
//! permission prompt card construction and answer routing using `ovis_dialogs_core` types.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use base64::Engine as _;
use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_dialogs_core::shared::{
    InteractivePrompt, InteractivePromptOption, InteractivePromptStep, OpenCodePermissionDecision,
    PromptAnswer, PromptKind,
};
use ovis_pane_state::{HerdrPane, SessionSnapshot};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::OpenCodeError;
use crate::opencode::opencode_session_id;

/// Entry expiration TTL (`30 * 60_000` ms).
pub const PROMPT_ENTRY_TTL_MS: i64 = 30 * 60_000;

/// Maximum tracked pane prompt entries (`64`).
pub const PROMPT_ENTRY_MAX: usize = 64;

/// Maximum shell command length rendered on a permission card (`8_000` chars).
pub const MAX_PERMISSION_COMMAND_CHARS: usize = 8_000;

/// Option on an OpenCode question form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeFormFieldOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One field inside an OpenCode question form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeFormField {
    pub key: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<OpenCodeFormFieldOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<bool>,
}

/// OpenCode pending question form payload (`OpenCodeFormInfo`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeFormInfo {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    pub fields: Vec<OpenCodeFormField>,
}

/// Source reference on an OpenCode permission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodePermissionSource {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub source_type: Option<String>,
    #[serde(rename = "messageID", skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// OpenCode pending permission request (`OpenCodePermissionRequest`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodePermissionRequest {
    pub id: String,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub action: String,
    pub resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub save: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<OpenCodePermissionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    /// Resolved full shell command fetched from the message tool call (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_command: Option<String>,
}

/// Answer value buffered for a single form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OpenCodeFormAnswerValue {
    Single(String),
    Multi(Vec<String>),
}

/// Buffered multi-step answers for an active OpenCode question form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeFormDraft {
    pub form_id: String,
    pub step_index: usize,
    pub answers: IndexMap<String, OpenCodeFormAnswerValue>,
    pub updated_at: i64,
    /// Unsent draft edits saved during backward navigation (`step_back` / `step_index`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub unsent: HashMap<usize, (Vec<usize>, String)>,
}

/// Per-pane prompt state entry tracked by [`OpenCodePromptState`] (`OpenCodePromptEntry`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodePromptEntry {
    /// Internal identity token distinguishing replacement entries (mirrors JS object identity).
    #[serde(skip)]
    pub(crate) entry_token: u64,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub form: Option<String>,
    pub listed: Option<OpenCodeFormInfo>,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<OpenCodePermissionRequest>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<OpenCodeFormDraft>,
    pub revision: u64,
    pub issued: u64,
    pub applied: u64,
    pub updated_at: i64,
}

/// Snapshot of an entry's identity and revision captured by [`OpenCodePromptState::checkpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCodePromptCheckpoint {
    pub(crate) entry_token: u64,
    pub revision: u64,
}

/// Manages per-pane OpenCode prompt state, out-of-order snapshot reconciliation,
/// TTL pruning, and 64-entry LRU eviction (`OpenCodePromptState`).
#[derive(Debug, Default)]
pub struct OpenCodePromptState {
    pub entries: IndexMap<String, OpenCodePromptEntry>,
    snapshot_issued: u64,
    snapshot_applied: u64,
    latest_snapshot: Option<SessionSnapshot>,
    next_entry_token: u64,
}

impl OpenCodePromptState {
    /// Creates a new empty prompt state tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Captures the current identity token and revision of every entry (`checkpoint`).
    #[must_use]
    pub fn checkpoint(&self) -> HashMap<String, OpenCodePromptCheckpoint> {
        self.entries
            .iter()
            .map(|(id, entry)| {
                (
                    id.clone(),
                    OpenCodePromptCheckpoint {
                        entry_token: entry.entry_token,
                        revision: entry.revision,
                    },
                )
            })
            .collect()
    }

    /// Issues a monotonic snapshot ticket before an asynchronous `session.snapshot` call.
    pub fn begin_snapshot(&mut self) -> u64 {
        self.snapshot_issued += 1;
        self.snapshot_issued
    }

    /// Completes a previously issued snapshot ticket, preserving newer OpenCode pane state
    /// if an older snapshot arrives late (`snapshot` merge semantics).
    pub fn finish_snapshot(&mut self, issued: u64, snapshot: SessionSnapshot) -> SessionSnapshot {
        if issued > self.snapshot_applied {
            self.snapshot_applied = issued;
            self.latest_snapshot = Some(snapshot.clone());
        }
        let Some(ref latest) = self.latest_snapshot else {
            return snapshot;
        };
        if issued == self.snapshot_applied {
            return snapshot;
        }
        let native_ids: HashSet<String> = snapshot
            .panes
            .iter()
            .chain(latest.panes.iter())
            .filter(|p| p.agent.as_deref() == Some("opencode"))
            .map(|p| p.pane_id.clone())
            .collect();
        let mut panes: Vec<HerdrPane> = snapshot
            .panes
            .into_iter()
            .filter(|p| !native_ids.contains(p.pane_id.as_str()))
            .collect();
        panes.extend(
            latest
                .panes
                .iter()
                .filter(|p| native_ids.contains(p.pane_id.as_str()))
                .cloned(),
        );
        SessionSnapshot {
            panes,
            agents: snapshot.agents,
        }
    }

    /// Synchronous helper combining [`Self::begin_snapshot`] and [`Self::finish_snapshot`].
    pub fn snapshot_with<F>(&mut self, fetch: F) -> Result<SessionSnapshot, OpenCodeError>
    where
        F: FnOnce() -> Result<SessionSnapshot, OpenCodeError>,
    {
        let issued = self.begin_snapshot();
        let snap = fetch()?;
        Ok(self.finish_snapshot(issued, snap))
    }

    /// Removes entries whose `now_ms - entry.updated_at >= 30 * 60_000` (`prune`).
    pub fn prune(&mut self, now_ms: i64) {
        self.entries
            .retain(|_, entry| now_ms - entry.updated_at < PROMPT_ENTRY_TTL_MS);
    }

    /// Drops entries whose pane disappeared, switched agent, or switched session,
    /// skipping any entry modified since `before` (`reconcile`).
    pub fn reconcile(
        &mut self,
        panes: &[HerdrPane],
        before: &HashMap<String, OpenCodePromptCheckpoint>,
        now_ms: i64,
    ) {
        self.prune(now_ms);
        let to_remove: Vec<String> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let observed = before.get(id)?;
                if observed.entry_token != entry.entry_token || observed.revision != entry.revision
                {
                    return None;
                }
                let pane = panes.iter().find(|p| p.pane_id == *id);
                let still_same = pane.is_some_and(|p| {
                    p.agent.as_deref() == Some("opencode")
                        && opencode_session_id(p).as_deref() == Some(entry.session_id.as_str())
                });
                (!still_same).then(|| id.clone())
            })
            .collect();
        for id in to_remove {
            self.entries.shift_remove(&id);
        }
    }

    /// Ensures an entry exists for `(pane_id, session_id)`, replacing it if the session changed
    /// and evicting the oldest entry if the map exceeds 64 entries (`begin`).
    pub fn begin(
        &mut self,
        pane_id: &str,
        session_id: &str,
        now_ms: i64,
    ) -> &mut OpenCodePromptEntry {
        self.prune(now_ms);
        let needs_new = self
            .entries
            .get(pane_id)
            .is_none_or(|e| e.session_id != session_id);
        if needs_new {
            self.next_entry_token += 1;
            let entry = OpenCodePromptEntry {
                entry_token: self.next_entry_token,
                session_id: session_id.to_owned(),
                form: None,
                listed: None,
                available: false,
                permissions: None,
                draft: None,
                revision: 0,
                issued: 0,
                applied: 0,
                updated_at: now_ms,
            };
            self.entries.shift_remove(pane_id);
            self.entries.insert(pane_id.to_owned(), entry);
            if self.entries.len() > PROMPT_ENTRY_MAX {
                self.entries.shift_remove_index(0);
            }
        }
        // Entry was either already present or just inserted above.
        self.entries
            .entry(pane_id.to_owned())
            .or_insert_with(|| OpenCodePromptEntry {
                entry_token: self.next_entry_token,
                session_id: session_id.to_owned(),
                form: None,
                listed: None,
                available: false,
                permissions: None,
                draft: None,
                revision: 0,
                issued: 0,
                applied: 0,
                updated_at: now_ms,
            })
    }

    /// Removes a single pane's prompt state (`forget`).
    pub fn forget(&mut self, pane_id: &str) {
        self.entries.shift_remove(pane_id);
    }

    /// Clears all tracked prompt entries (`clear`).
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

// ---------------------------------------------------------------------------
// OpenCode auth, version check, form/permission card builders & answer logic
// ---------------------------------------------------------------------------

/// Formats the HTTP Basic `Authorization` header for OpenCode's service (`opencodeAuthHeader`).
#[must_use]
pub fn opencode_auth_header(password: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
    format!("Basic {encoded}")
}

/// Returns `true` if `version` is a 2.x OpenCode service whose permission API is supported.
#[must_use]
pub fn open_code_permissions_read(version: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^2\.\d+\.\d+").ok()).as_ref();
    re.is_some_and(|r| r.is_match(version))
}

/// Computes a stable digest over a form's ID and field definitions (ignoring unrelated metadata).
#[must_use]
pub fn form_fields_signature(form: &OpenCodeFormInfo) -> String {
    let payload = serde_json::to_string(&(&form.id, &form.fields)).unwrap_or_default();
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Validates that `form` is a question form with usable fields.
#[must_use]
pub fn is_valid_question_form(form: &OpenCodeFormInfo) -> bool {
    if form.id.is_empty() || form.fields.is_empty() {
        return false;
    }
    if let Some(ref meta) = form.metadata
        && let Some(kind) = meta.get("kind").and_then(Value::as_str)
        && kind != "question"
    {
        return false;
    }
    form.fields.iter().all(|f| !f.key.is_empty())
}

/// Builds an [`InteractivePrompt`] card for the current step of an OpenCode question form.
#[must_use]
pub fn build_opencode_form_card(
    form: &OpenCodeFormInfo,
    draft: Option<&OpenCodeFormDraft>,
) -> Option<InteractivePrompt> {
    if !is_valid_question_form(form) {
        return None;
    }
    let total = form.fields.len();
    let step_index = draft.map_or(0, |d| d.step_index.min(total.saturating_sub(1)));
    let field = form.fields.get(step_index)?;
    let multi_select = field.field_type == "multiselect";
    let allow_custom = field.custom.unwrap_or(field.field_type == "string");
    let optional = field.required == Some(false);

    let mut options: Vec<InteractivePromptOption> = field
        .options
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|opt| InteractivePromptOption {
            action: None,
            label: opt.label.clone(),
            description: opt.description.clone(),
            recommended: None,
        })
        .collect();
    let custom_option_index = if allow_custom {
        let idx = options.len();
        options.push(InteractivePromptOption {
            action: None,
            label: "Other".to_owned(),
            description: None,
            recommended: None,
        });
        Some(idx)
    } else {
        None
    };

    let steps = (total > 1).then(|| {
        form.fields
            .iter()
            .enumerate()
            .map(|(idx, f)| InteractivePromptStep {
                label: f.title.clone().unwrap_or_else(|| f.key.clone()),
                answered: draft.is_some_and(|d| d.answers.contains_key(&f.key)),
                current: idx == step_index,
                can_navigate: (idx < step_index).then_some(true),
            })
            .collect()
    });

    let mut default_option_index = None;
    let mut default_option_indices = None;
    let mut default_custom_text = None;

    if let Some(d) = draft {
        if let Some((indices, text)) = d.unsent.get(&step_index) {
            if !indices.is_empty() {
                default_option_indices = Some(indices.clone());
            }
            if !text.is_empty() {
                default_custom_text = Some(text.clone());
            }
        } else if let Some(saved) = d.answers.get(&field.key) {
            let field_opts = field.options.as_deref().unwrap_or(&[]);
            match saved {
                OpenCodeFormAnswerValue::Single(val) => {
                    if let Some(idx) = field_opts.iter().position(|o| o.value == *val) {
                        default_option_index = Some(idx);
                    } else if !val.is_empty() {
                        default_custom_text = Some(val.clone());
                    }
                }
                OpenCodeFormAnswerValue::Multi(vals) => {
                    let mut indices = Vec::new();
                    let mut custom_parts = Vec::new();
                    for v in vals {
                        if let Some(idx) = field_opts.iter().position(|o| o.value == *v) {
                            indices.push(idx);
                        } else {
                            custom_parts.push(v.as_str());
                        }
                    }
                    if !indices.is_empty() {
                        default_option_indices = Some(indices);
                    }
                    if !custom_parts.is_empty() {
                        default_custom_text = Some(custom_parts.join(", "));
                    }
                }
            }
        }
    }

    let sig = form_fields_signature(form);
    let question = field
        .description
        .clone()
        .or_else(|| field.title.clone())
        .unwrap_or_else(|| form.title.clone());

    Some(InteractivePrompt {
        id: format!("opencode-form:{}:{}:{step_index}", form.id, sig),
        agent: "opencode".to_owned(),
        kind: PromptKind::Question,
        title: form.title.clone(),
        question,
        body: None,
        options,
        multi_select,
        text_format: None,
        optional: optional.then_some(true),
        checks_with_text: (multi_select && allow_custom).then_some(true),
        drafts_saved: (total > 1).then_some(true),
        custom_option_index,
        queued: None,
        steps,
        answers: None,
        can_step_back: (step_index > 0).then_some(true),
        can_step_next: None,
        default_option_index,
        default_option_indices,
        default_custom_text,
        fallback: None,
        own_text: None,
        screen_words: None,
        option_preview: None,
        plan_file: None,
    })
}

/// Builds an [`InteractivePrompt`] approval card for an OpenCode permission request.
#[must_use]
pub fn build_opencode_permission_card(
    req: &OpenCodePermissionRequest,
    session_id: &str,
) -> Option<(InteractivePrompt, Vec<OpenCodePermissionDecision>)> {
    if req.session_id != session_id || req.id.is_empty() || req.action.is_empty() {
        return None;
    }
    let body = if req.action == "shell" {
        let cmd = req.resolved_command.as_deref()?;
        if cmd.is_empty() || cmd.len() > MAX_PERMISSION_COMMAND_CHARS {
            return None;
        }
        format!("$ {cmd}")
    } else if !req.resources.is_empty() {
        req.resources.join("\n")
    } else {
        req.action.clone()
    };

    let options = vec![
        InteractivePromptOption {
            action: None,
            label: "Allow once".to_owned(),
            description: None,
            recommended: None,
        },
        InteractivePromptOption {
            action: None,
            label: "Allow always".to_owned(),
            description: None,
            recommended: None,
        },
        InteractivePromptOption {
            action: None,
            label: "Reject".to_owned(),
            description: None,
            recommended: None,
        },
    ];
    let decisions = vec![
        OpenCodePermissionDecision::Once,
        OpenCodePermissionDecision::Always,
        OpenCodePermissionDecision::Reject,
    ];
    let prompt = InteractivePrompt {
        id: format!("opencode-permission:{}:{}", req.session_id, req.id),
        agent: "opencode".to_owned(),
        kind: PromptKind::Approval,
        title: format!("Allow {}", req.action),
        question: format!("Allow {}?", req.action),
        body: Some(body),
        options,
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
        own_text: None,
        screen_words: None,
        option_preview: None,
        plan_file: None,
    };
    Some((prompt, decisions))
}

/// Outcome of applying a [`PromptAnswer`] to an OpenCode question form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormAnswerOutcome {
    /// Draft updated (moved to next step, stepped back, or jumped to an earlier step).
    Buffered(OpenCodeFormDraft),
    /// All steps answered; ready to POST `{ answer }` to OpenCode's service.
    Submit(IndexMap<String, OpenCodeFormAnswerValue>),
}

/// Validates and applies a [`PromptAnswer`] against `form` and its current `draft`.
pub fn apply_opencode_form_answer(
    form: &OpenCodeFormInfo,
    draft: Option<&OpenCodeFormDraft>,
    answer: &PromptAnswer,
    now_ms: i64,
) -> Result<FormAnswerOutcome, OpenCodeError> {
    if !is_valid_question_form(form) {
        return Err(OpenCodeError::PromptChanged(
            "Form is no longer valid.".to_owned(),
        ));
    }
    if answer.step_next == Some(true) {
        return Err(OpenCodeError::InvalidAnswer(
            "Stepping forward without answering is not supported.".to_owned(),
        ));
    }
    let mut current_draft = draft
        .filter(|d| d.form_id == form.id)
        .cloned()
        .unwrap_or_else(|| OpenCodeFormDraft {
            form_id: form.id.clone(),
            step_index: 0,
            answers: IndexMap::new(),
            updated_at: now_ms,
            unsent: HashMap::new(),
        });

    let step_index = current_draft.step_index;
    if answer.step_back == Some(true) {
        if step_index == 0 {
            return Err(OpenCodeError::InvalidAnswer(
                "Cannot step back from the first step.".to_owned(),
            ));
        }
        if let Some(ref d) = answer.draft {
            current_draft.unsent.insert(
                step_index,
                (d.option_indices.clone(), d.custom_text.clone()),
            );
        }
        current_draft.step_index = step_index - 1;
        current_draft.updated_at = now_ms;
        return Ok(FormAnswerOutcome::Buffered(current_draft));
    }

    if let Some(target) = answer.step_index {
        let valid = target < step_index;
        if !valid {
            return Err(OpenCodeError::InvalidAnswer(
                "Invalid step index to step back to.".to_owned(),
            ));
        }
        if let Some(ref d) = answer.draft {
            current_draft.unsent.insert(
                step_index,
                (d.option_indices.clone(), d.custom_text.clone()),
            );
        }
        current_draft.step_index = target;
        current_draft.updated_at = now_ms;
        return Ok(FormAnswerOutcome::Buffered(current_draft));
    }

    let field = form
        .fields
        .get(step_index)
        .ok_or_else(|| OpenCodeError::PromptChanged("Step out of range.".to_owned()))?;
    let field_opts = field.options.as_deref().unwrap_or(&[]);
    let optional = field.required == Some(false);
    let multi = field.field_type == "multiselect";
    let allow_custom = field.custom != Some(false);

    let value = if multi {
        let mut selected = Vec::new();
        if let Some(ref indices) = answer.option_indices {
            for &idx in indices {
                if idx >= field_opts.len() {
                    return Err(OpenCodeError::InvalidAnswer(
                        "An option index is outside the displayed range.".to_owned(),
                    ));
                }
                let val = field_opts[idx].value.clone();
                if !selected.contains(&val) {
                    selected.push(val);
                }
            }
        }
        if let Some(ref custom) = answer.custom_text
            && !is_js_blank(custom)
        {
            if !allow_custom {
                return Err(OpenCodeError::InvalidAnswer(
                    "Custom text is not allowed for this field.".to_owned(),
                ));
            }
            selected.push(custom.clone());
        }
        if selected.is_empty() && !optional {
            return Err(OpenCodeError::InvalidAnswer(
                "At least one option or custom text is required.".to_owned(),
            ));
        }
        OpenCodeFormAnswerValue::Multi(selected)
    } else if let Some(idx) = answer.option_index {
        if idx < field_opts.len() {
            OpenCodeFormAnswerValue::Single(field_opts[idx].value.clone())
        } else if idx == field_opts.len() && allow_custom {
            let custom = answer.custom_text.as_deref().unwrap_or("");
            if is_js_blank(custom) && !optional {
                return Err(OpenCodeError::InvalidAnswer(
                    "Custom answer text is required.".to_owned(),
                ));
            }
            OpenCodeFormAnswerValue::Single(custom.to_owned())
        } else {
            return Err(OpenCodeError::InvalidAnswer(
                "A valid option index is required.".to_owned(),
            ));
        }
    } else if let Some(ref custom) = answer.custom_text {
        if !field_opts.is_empty() && !allow_custom {
            return Err(OpenCodeError::InvalidAnswer(
                "Custom text is not allowed for this field.".to_owned(),
            ));
        }
        if is_js_blank(custom) && !optional {
            return Err(OpenCodeError::InvalidAnswer(
                "An answer is required.".to_owned(),
            ));
        }
        OpenCodeFormAnswerValue::Single(custom.clone())
    } else if optional {
        OpenCodeFormAnswerValue::Single(String::new())
    } else {
        return Err(OpenCodeError::InvalidAnswer(
            "A valid option index is required.".to_owned(),
        ));
    };

    current_draft.answers.insert(field.key.clone(), value);
    current_draft.unsent.remove(&step_index);
    current_draft.updated_at = now_ms;

    if step_index + 1 >= form.fields.len() {
        Ok(FormAnswerOutcome::Submit(current_draft.answers))
    } else {
        current_draft.step_index = step_index + 1;
        Ok(FormAnswerOutcome::Buffered(current_draft))
    }
}
