//! 1:1 Rust port of Ovis `v0.5.16` `server/pi-ask-bridge.ts` and `shared/pi-ask-bridge.ts`.
//!
//! Validates `@eko24ive/pi-ask` forms, tracks multi-step draft state in a bounded 64-entry LRU
//! store, builds `ParsedPrompt` cards via `ovis-dialogs-core`, and submits answers through an
//! injectable `PiAskSubmitter` trait.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use indexmap::IndexMap;
use ovis_dialogs_core::shared::{
    CardTextVar, CardWords, HashedOverrides, ParsedPrompt, PromptAnswer, PromptDraft,
    PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind, finish_prompt, own, own_vars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{join_posix, js_trim};
use crate::error::{Result, StoreError};
use crate::pi::{PI_ASK_BRIDGE_DIRECTORY, PiProvider, pi_pane_agent_dirs, pi_transcript_path};

pub const PI_ASK_BRIDGE_VERSION: u32 = 1;
pub const MAX_QUESTIONS: usize = 20;
pub const MAX_OPTIONS: usize = 50;
pub const MAX_TEXT: usize = 12_000;
pub const MAX_ANSWERS_JSON: usize = 65_536;
pub const MAX_DRAFTS: usize = 64;

/// One option inside a `PiAskQuestion`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiAskOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

/// One question inside a `PiAskFlow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiAskQuestion {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub prompt: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub question_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    pub options: Vec<PiAskOption>,
}

/// An active `pi-ask` form flow reported by the web UI extension.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskFlow {
    pub flow_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub questions: Vec<PiAskQuestion>,
    pub created_at: f64,
}

/// Wire state returned by the Pi extension's `/v1/state` endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskBridgeState {
    pub version: u32,
    pub pid: u64,
    pub session_file: Option<String>,
    pub flows: Vec<Value>,
    pub open_calls: Option<Vec<String>>,
}

/// Remote answer for a single `pi-ask` question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskRemoteAnswer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_text: Option<String>,
}

/// Submit payload sent to `/v1/submit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskSubmitResponsePayload {
    pub kind: String,
    pub mode: String,
    pub answers: IndexMap<String, PiAskRemoteAnswer>,
}

/// Full submit request sent to `/v1/submit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskSubmitRequest {
    pub flow_id: String,
    pub created_at: f64,
    pub session_file: String,
    pub response: PiAskSubmitResponsePayload,
}

/// Reply returned by `/v1/submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PiAskSubmitReply {
    Ok {
        ok: bool,
    },
    Err {
        ok: bool,
        error: String,
        message: String,
    },
}

/// Activity state of `pi-ask` in a pane (`"active" | "inactive" | "absent" | "unknown"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PiAskActivity {
    Active,
    Inactive,
    Absent,
    Unknown,
}

/// Bound active `pi-ask` flow verified against the pane's transcript and live branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundPiAskFlow {
    pub socket: String,
    pub pid: u64,
    pub session_file: String,
    pub flow: PiAskFlow,
}

/// Metadata attached to a parsed `pi-ask-user` card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiAskUserForm {
    pub socket: String,
    pub pid: u64,
    pub session_file: String,
    pub transcript: String,
    pub flow: PiAskFlow,
    pub step_index: usize,
    pub revision: u64,
}

/// Tracks open `ask_user` tool calls across Pi session entries (`shared/pi-ask-bridge.ts:piAskOpenCalls`).
pub fn pi_ask_open_calls(open: &[String], entry: &Value) -> Vec<String> {
    let Some(obj) = entry.as_object() else {
        return open.to_vec();
    };
    let entry_type = obj.get("type").and_then(Value::as_str);
    let without = |id: Option<&str>| -> Vec<String> {
        match id {
            Some(target) => open
                .iter()
                .filter(|c| c.as_str() != target)
                .cloned()
                .collect(),
            None => open.to_vec(),
        }
    };
    if entry_type == Some("custom") {
        if obj.get("customType").and_then(Value::as_str) == Some("ask:pending-dismissed") {
            let id = obj
                .get("data")
                .and_then(Value::as_object)
                .and_then(|d| d.get("toolCallId"))
                .and_then(Value::as_str);
            return without(id);
        }
        return open.to_vec();
    }
    if entry_type != Some("message") {
        return open.to_vec();
    }
    let Some(msg) = obj.get("message").and_then(Value::as_object) else {
        return open.to_vec();
    };
    let role = msg.get("role").and_then(Value::as_str);
    if role == Some("toolResult") {
        return without(msg.get("toolCallId").and_then(Value::as_str));
    }
    if role != Some("assistant") || msg.get("stopReason").and_then(Value::as_str) != Some("toolUse")
    {
        return open.to_vec();
    }
    let Some(content) = msg.get("content").and_then(Value::as_array) else {
        return open.to_vec();
    };
    let calls: Vec<String> = content
        .iter()
        .filter_map(|part| {
            let p = part.as_object()?;
            if p.get("type").and_then(Value::as_str) == Some("toolCall")
                && p.get("name").and_then(Value::as_str) == Some("ask_user")
            {
                p.get("id").and_then(Value::as_str).map(ToString::to_string)
            } else {
                None
            }
        })
        .collect();
    if calls.is_empty() {
        return open.to_vec();
    }
    let mut result: Vec<String> = open
        .iter()
        .filter(|c| !calls.contains(c))
        .cloned()
        .collect();
    result.extend(calls);
    result
}

fn is_bounded_string(value: Option<&Value>, max: usize) -> Option<String> {
    let s = value?.as_str()?;
    if s.encode_utf16().count() <= max {
        Some(s.to_string())
    } else {
        None
    }
}

fn optional_bounded_string(value: Option<&Value>) -> Option<Option<String>> {
    match value {
        None => Some(None),
        Some(v) => is_bounded_string(Some(v), MAX_TEXT).map(Some),
    }
}

/// Validates a raw JSON value as a `PiAskQuestion` (matching `validQuestion`).
pub fn valid_question(value: &Value) -> Option<PiAskQuestion> {
    let obj = value.as_object()?;
    let id = is_bounded_string(obj.get("id"), 256)?;
    if id.is_empty() {
        return None;
    }
    let prompt = is_bounded_string(obj.get("prompt"), MAX_TEXT)?;
    let label = optional_bounded_string(obj.get("label"))?;
    let question_type = match obj.get("type") {
        None => None,
        Some(v) => match v.as_str()? {
            "single" | "multi" | "preview" => Some(v.as_str()?.to_string()),
            _ => return None,
        },
    };
    let required = match obj.get("required") {
        None => None,
        Some(v) => Some(v.as_bool()?),
    };
    let options_arr = obj.get("options")?.as_array()?;
    if options_arr.len() > MAX_OPTIONS {
        return None;
    }
    let mut values = HashSet::new();
    let mut options = Vec::with_capacity(options_arr.len());
    for opt in options_arr {
        let o = opt.as_object()?;
        let val = is_bounded_string(o.get("value"), 1_024)?;
        let opt_label = is_bounded_string(o.get("label"), MAX_TEXT)?;
        let description = optional_bounded_string(o.get("description"))?;
        let preview = optional_bounded_string(o.get("preview"))?;
        let recommended = match o.get("recommended") {
            None => None,
            Some(v) => Some(v.as_bool()?),
        };
        if !values.insert(val.clone()) {
            return None;
        }
        options.push(PiAskOption {
            value: val,
            label: opt_label,
            description,
            preview,
            recommended,
        });
    }
    Some(PiAskQuestion {
        id,
        label,
        prompt,
        question_type,
        required,
        options,
    })
}

/// Validates a raw JSON value as a `PiAskFlow` (matching `validFlow`).
pub fn valid_flow(value: &Value) -> Option<PiAskFlow> {
    let obj = value.as_object()?;
    let flow_id = is_bounded_string(obj.get("flowId"), 1_024)?;
    let tool_call_id = is_bounded_string(obj.get("toolCallId"), 1_024)?;
    if tool_call_id.is_empty() {
        return None;
    }
    let title = optional_bounded_string(obj.get("title"))?;
    let created_at = obj.get("createdAt")?.as_f64()?;
    let questions_arr = obj.get("questions")?.as_array()?;
    if questions_arr.is_empty() || questions_arr.len() > MAX_QUESTIONS {
        return None;
    }
    let mut questions = Vec::with_capacity(questions_arr.len());
    let mut seen_ids = HashSet::new();
    for q in questions_arr {
        let parsed = valid_question(q)?;
        if !seen_ids.insert(parsed.id.clone()) {
            return None;
        }
        questions.push(parsed);
    }
    let source = obj
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(PiAskFlow {
        flow_id,
        tool_call_id: Some(tool_call_id),
        source,
        title,
        questions,
        created_at,
    })
}

/// Checks whether two flows are identical (`sameFlow`).
pub fn same_flow(live: &PiAskFlow, read: &PiAskFlow) -> bool {
    live.flow_id == read.flow_id
        && live.tool_call_id == read.tool_call_id
        && live.created_at == read.created_at
        && live.title == read.title
        && live.questions == read.questions
}

fn same_file(left: &str, right: &str) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(l), Ok(r)) => l == r,
        _ => false,
    }
}

/// Injectable submitter for `POST /v1/submit` on the Pi extension socket.
pub trait PiAskSubmitter {
    fn submit(&self, socket: &Path, request: &PiAskSubmitRequest) -> Option<PiAskSubmitReply>;
}

/// Reports whether the pane's foreground Pi has an active `pi-ask` form (matching `piAskActivity`).
pub fn pi_ask_activity(pane_id: &str, provider: &dyn PiProvider) -> PiAskActivity {
    if provider.platform() == "win32" {
        return PiAskActivity::Absent;
    }
    let dirs_info = pi_pane_agent_dirs(pane_id, provider);
    let directories: Vec<String> = dirs_info
        .agent_dirs
        .iter()
        .map(|d| join_posix(d, PI_ASK_BRIDGE_DIRECTORY))
        .filter(|d| Path::new(d).exists())
        .collect();
    if directories.is_empty() {
        return PiAskActivity::Absent;
    }
    let Some(pids) = dirs_info.pids else {
        return PiAskActivity::Unknown;
    };
    let mut unknown = false;
    let mut answered = false;
    for dir in &directories {
        for &pid in &pids {
            let socket = join_posix(dir, &format!("{pid}.sock"));
            let socket_path = Path::new(&socket);
            if fs::symlink_metadata(socket_path).is_err() {
                continue;
            }
            if !provider.own_socket(socket_path) {
                unknown = true;
                continue;
            }
            let Some(state) = provider.bridge_state(socket_path) else {
                unknown = true;
                continue;
            };
            if state.version != PI_ASK_BRIDGE_VERSION || state.pid != pid {
                unknown = true;
            } else if !state.flows.is_empty()
                || state.open_calls.as_ref().is_some_and(|c| !c.is_empty())
            {
                return PiAskActivity::Active;
            } else {
                answered = true;
            }
        }
    }
    if unknown {
        return PiAskActivity::Unknown;
    }
    let Some(after_procs) = provider.foreground_processes_after(pane_id) else {
        return PiAskActivity::Unknown;
    };
    let mut before_set: Vec<u64> = pids
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut after_set: Vec<u64> = after_procs
        .iter()
        .filter_map(|p| p.pid)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    before_set.sort_unstable();
    after_set.sort_unstable();
    if before_set != after_set {
        return PiAskActivity::Unknown;
    }
    if answered {
        PiAskActivity::Inactive
    } else {
        PiAskActivity::Absent
    }
}

/// Binds the pane's sole active `pi-ask` flow if all facts agree (matching `bindPiAsk`).
pub fn bind_pi_ask(
    pane_id: &str,
    transcript_path: &str,
    agent_dir: Option<&str>,
    provider: &dyn PiProvider,
) -> Option<BoundPiAskFlow> {
    if provider.platform() == "win32" {
        return None;
    }
    let agent_dir = agent_dir?;
    let directory = join_posix(agent_dir, PI_ASK_BRIDGE_DIRECTORY);
    if !Path::new(&directory).exists() {
        return None;
    }
    let fg = provider.foreground_processes(pane_id).unwrap_or_default();
    let mut unique_pids = Vec::new();
    let mut seen = HashSet::new();
    for p in fg {
        if let Some(pid) = p.pid
            && seen.insert(pid)
        {
            unique_pids.push(pid);
        }
    }
    let sockets: Vec<(u64, String)> = unique_pids
        .into_iter()
        .map(|pid| (pid, join_posix(&directory, &format!("{pid}.sock"))))
        .filter(|(_, s)| provider.own_socket(Path::new(s)))
        .collect();
    if sockets.len() != 1 {
        return None;
    }
    let (pid, socket) = sockets.into_iter().next()?;
    let state = provider.bridge_state(Path::new(&socket))?;
    if state.version != PI_ASK_BRIDGE_VERSION || state.pid != pid {
        return None;
    }
    let session_file = state.session_file?;
    if !same_file(&session_file, transcript_path) {
        return None;
    }
    let open = state.open_calls?;
    let waiting: Vec<&Value> = state
        .flows
        .iter()
        .filter(|flow| {
            flow.as_object()
                .and_then(|o| o.get("toolCallId"))
                .and_then(Value::as_str)
                .is_some_and(|id| open.iter().any(|o| o == id))
        })
        .collect();
    if waiting.len() != 1 {
        return None;
    }
    let flow = valid_flow(waiting[0])?;
    Some(BoundPiAskFlow {
        socket,
        pid,
        session_file,
        flow,
    })
}

#[derive(Debug, Clone)]
struct Draft {
    flow_id: String,
    identity: String,
    step_index: usize,
    answers: IndexMap<String, PiAskRemoteAnswer>,
    revision: u64,
}

/// Result of answering or navigating a `pi-ask-user` prompt step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAskAnswerOutcome {
    pub ok: bool,
    pub answered: bool,
}

/// Validates one step's answer against `question` (matching `stepAnswer`).
pub fn step_answer(
    question: &PiAskQuestion,
    indices: Option<&[usize]>,
    text: Option<&str>,
) -> std::result::Result<Option<PiAskRemoteAnswer>, String> {
    let multi = question.question_type.as_deref() == Some("multi");
    if let Some(t) = text
        && t.encode_utf16().count() > MAX_TEXT
    {
        return Err("Custom text must be a string.".to_string());
    }
    let custom_text = text
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let mut values = Vec::new();
    if let Some(idxs) = indices {
        let mut seen = HashSet::new();
        for &idx in idxs {
            if idx >= question.options.len() {
                return Err("An option index is outside the displayed range.".to_string());
            }
            if seen.insert(idx) {
                values.push(question.options[idx].value.clone());
            }
        }
    }
    if !multi && (values.len() > 1 || (values.len() == 1 && custom_text.is_some())) {
        return Err("This question takes one choice.".to_string());
    }
    if values.is_empty() && custom_text.is_none() {
        return Ok(None);
    }
    if !multi {
        if let Some(ct) = custom_text {
            return Ok(Some(PiAskRemoteAnswer {
                values: None,
                custom_text: Some(ct),
            }));
        }
        return Ok(Some(PiAskRemoteAnswer {
            values: Some(values),
            custom_text: None,
        }));
    }
    Ok(Some(PiAskRemoteAnswer {
        values: Some(values),
        custom_text,
    }))
}

/// Bounded 64-entry draft store for multi-step `pi-ask-user` cards.
#[derive(Debug, Default)]
pub struct PiAskDraftStore {
    drafts: IndexMap<String, Draft>,
}

impl PiAskDraftStore {
    pub fn new() -> Self {
        Self {
            drafts: IndexMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }

    /// Builds the `ParsedPrompt` card and `PiAskUserForm` state for the current step
    /// (matching `piAskUserPrompt`).
    pub fn pi_ask_user_prompt(
        &mut self,
        pane_id: &str,
        transcript: &str,
        bound: &BoundPiAskFlow,
    ) -> (ParsedPrompt, PiAskUserForm) {
        let flow = &bound.flow;
        let identity_json =
            serde_json::to_string(&(flow.title.as_deref(), &flow.questions)).unwrap_or_default();
        let identity = format!("{}:{identity_json}", format_js_number(flow.created_at));
        let needs_new = match self.drafts.get(pane_id) {
            Some(d) => d.flow_id != flow.flow_id || d.identity != identity,
            None => true,
        };
        if needs_new {
            let next_rev = self
                .drafts
                .get(pane_id)
                .map(|d| d.revision + 1)
                .unwrap_or(1);
            self.drafts.shift_remove(pane_id);
            self.drafts.insert(
                pane_id.to_string(),
                Draft {
                    flow_id: flow.flow_id.clone(),
                    identity,
                    step_index: 0,
                    answers: IndexMap::new(),
                    revision: next_rev,
                },
            );
            if self.drafts.len() > MAX_DRAFTS {
                self.drafts.shift_remove_index(0);
            }
        }
        let draft = match self.drafts.get(pane_id) {
            Some(d) => d.clone(),
            None => Draft {
                flow_id: flow.flow_id.clone(),
                identity: String::new(),
                step_index: 0,
                answers: IndexMap::new(),
                revision: 1,
            },
        };
        let step_index = draft.step_index.min(flow.questions.len().saturating_sub(1));
        let question = &flow.questions[step_index];

        let mut options: Vec<PromptDraftOption> = question
            .options
            .iter()
            .map(|opt| {
                let label = if opt.recommended == Some(true) {
                    format!("{} (Recommended)", opt.label)
                } else {
                    opt.label.clone()
                };
                let mut desc_parts = Vec::new();
                if let Some(d) = &opt.description
                    && !d.is_empty()
                {
                    desc_parts.push(d.as_str());
                }
                if let Some(p) = &opt.preview
                    && !p.is_empty()
                {
                    desc_parts.push(p.as_str());
                }
                let description = if desc_parts.is_empty() {
                    None
                } else {
                    Some(CardWords::Plain(desc_parts.join("\n")))
                };
                PromptDraftOption::new(CardWords::Plain(label), description)
            })
            .collect();
        options.push(PromptDraftOption::new(
            CardWords::Owned(own("Type your own answer")),
            None,
        ));
        let custom = options.len() - 1;
        let saved = draft.answers.get(&question.id);
        let indices: Vec<usize> = saved
            .and_then(|s| s.values.as_ref())
            .map(|vals| {
                vals.iter()
                    .filter_map(|v| question.options.iter().position(|o| &o.value == v))
                    .collect()
            })
            .unwrap_or_default();
        let multi = question.question_type.as_deref() == Some("multi");

        let steps = if flow.questions.len() > 1 {
            Some(
                flow.questions
                    .iter()
                    .enumerate()
                    .map(|(idx, step)| {
                        let label = match &step.label {
                            Some(l) if !l.is_empty() => CardWords::Plain(l.clone()),
                            _ => CardWords::Owned(own_vars(
                                "Question {n}",
                                vec![("n", CardTextVar::Num((idx + 1) as i64))],
                            )),
                        };
                        PromptDraftStep {
                            label,
                            answered: draft.answers.contains_key(&step.id),
                            current: idx == step_index,
                            can_navigate: if idx != step_index { Some(true) } else { None },
                        }
                    })
                    .collect(),
            )
        } else {
            None
        };

        let title = match &flow.title {
            Some(t) if !t.is_empty() => CardWords::Plain(t.clone()),
            _ => CardWords::Owned(own("Question")),
        };

        let prompt_draft = PromptDraft {
            kind: PromptKind::Question,
            title,
            question: CardWords::Plain(question.prompt.clone()),
            body: None,
            options,
            multi_select: multi,
            checks_with_text: if multi { Some(true) } else { None },
            optional: Some(true),
            drafts_saved: Some(true),
            custom_option_index: Some(custom),
            steps,
            can_step_back: Some(step_index > 0),
            can_step_next: Some(step_index + 1 < flow.questions.len()),
            default_option_index: if !multi && indices.len() == 1 {
                Some(indices[0])
            } else {
                None
            },
            default_option_indices: if multi && !indices.is_empty() {
                Some(indices)
            } else {
                None
            },
            default_custom_text: saved.and_then(|s| s.custom_text.clone()),
            ..PromptDraft::default()
        };

        let internal = PromptInternal {
            responder: "pi-ask-user".to_string(),
            menu_labels: Vec::new(),
            selected_index: 0,
            checked_option_indices: Vec::new(),
            custom_menu_index: Some(custom),
            reject_with_escape_index: None,
            ..PromptInternal::default()
        };

        let hashed = HashedOverrides {
            call: Some(format!(
                "{}:{}:{}",
                flow.flow_id,
                format_js_number(flow.created_at),
                draft.revision
            )),
            ..HashedOverrides::default()
        };

        let parsed = finish_prompt("pi", prompt_draft, internal, hashed);
        let form = PiAskUserForm {
            socket: bound.socket.clone(),
            pid: bound.pid,
            session_file: bound.session_file.clone(),
            transcript: transcript.to_string(),
            flow: flow.clone(),
            step_index,
            revision: draft.revision,
        };
        (parsed, form)
    }

    /// Processes a navigation or answer submission for `form` (matching `answerPiAskUser`).
    pub fn answer_pi_ask_user(
        &mut self,
        pane_id: &str,
        form: &PiAskUserForm,
        body: &PromptAnswer,
        session_dir: &str,
        provider: &dyn PiProvider,
        submitter: &dyn PiAskSubmitter,
    ) -> Result<PiAskAnswerOutcome> {
        let Some(draft) = self.drafts.get_mut(pane_id) else {
            return Err(StoreError::PromptChanged(
                "The prompt changed before the answer was sent.".to_string(),
            ));
        };
        if draft.flow_id != form.flow.flow_id || draft.revision != form.revision {
            return Err(StoreError::PromptChanged(
                "The prompt changed before the answer was sent.".to_string(),
            ));
        }
        let Some(question) = form.flow.questions.get(form.step_index) else {
            return Err(StoreError::InvalidAnswer(
                "Invalid question index.".to_string(),
            ));
        };

        let is_nav = body.step_back == Some(true)
            || body.step_next == Some(true)
            || body.step_index.is_some();
        if is_nav {
            let nav_count = usize::from(body.step_back == Some(true))
                + usize::from(body.step_next == Some(true))
                + usize::from(body.step_index.is_some());
            if body.option_index.is_some()
                || body.option_indices.is_some()
                || body.custom_text.is_some()
                || nav_count != 1
            {
                return Err(StoreError::InvalidAnswer(
                    "Exactly one supported navigation action is required.".to_string(),
                ));
            }
            let target_isize: isize = if let Some(idx) = body.step_index {
                idx as isize
            } else if body.step_next == Some(true) {
                form.step_index as isize + 1
            } else {
                form.step_index as isize - 1
            };
            if target_isize < 0
                || (target_isize as usize) >= form.flow.questions.len()
                || (target_isize as usize) == form.step_index
            {
                return Err(StoreError::InvalidAnswer(
                    "Invalid question to navigate to.".to_string(),
                ));
            }
            if let Some(d) = &body.draft {
                let indices: &[usize] = if question.question_type.as_deref() != Some("multi")
                    && !js_trim(&d.custom_text).is_empty()
                {
                    &[]
                } else {
                    &d.option_indices
                };
                let edits = step_answer(question, Some(indices), Some(&d.custom_text))
                    .map_err(StoreError::InvalidAnswer)?;
                match edits {
                    None => {
                        draft.answers.shift_remove(&question.id);
                    }
                    Some(ans) => {
                        draft.answers.insert(question.id.clone(), ans);
                    }
                }
            }
            draft.step_index = target_isize as usize;
            draft.revision += 1;
            return Ok(PiAskAnswerOutcome {
                ok: true,
                answered: false,
            });
        }

        if body.draft.is_some() {
            return Err(StoreError::InvalidAnswer(
                "Exactly one answer is required.".to_string(),
            ));
        }

        let multi = question.question_type.as_deref() == Some("multi");
        let answer_res = if let Some(idx) = body.option_index {
            if body.option_indices.is_some() || body.custom_text.is_some() || multi {
                Err("A valid option index is required.".to_string())
            } else {
                step_answer(question, Some(&[idx]), None)
            }
        } else if body.option_indices.is_some() && !multi {
            Err("This question takes one choice.".to_string())
        } else {
            let saved_indices: Option<Vec<usize>> = if multi && body.option_indices.is_none() {
                let idxs = draft
                    .answers
                    .get(&question.id)
                    .and_then(|a| a.values.as_ref())
                    .map(|vals| {
                        vals.iter()
                            .filter_map(|v| question.options.iter().position(|o| &o.value == v))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(idxs)
            } else {
                body.option_indices.clone()
            };
            step_answer(
                question,
                saved_indices.as_deref(),
                body.custom_text.as_deref(),
            )
        };
        let answer = answer_res.map_err(StoreError::InvalidAnswer)?;

        let mut answers = draft.answers.clone();
        match answer {
            None => {
                answers.shift_remove(&question.id);
            }
            Some(ans) => {
                answers.insert(question.id.clone(), ans);
            }
        }
        let encoded = serde_json::to_string(&answers)
            .map_err(|e| StoreError::InvalidFormat(e.to_string()))?;
        if encoded.encode_utf16().count() > MAX_ANSWERS_JSON {
            return Err(StoreError::InvalidAnswer(
                "The form answers are too large.".to_string(),
            ));
        }
        draft.answers = answers.clone();

        if form.step_index + 1 < form.flow.questions.len() {
            draft.step_index = form.step_index + 1;
            draft.revision += 1;
            return Ok(PiAskAnswerOutcome {
                ok: true,
                answered: false,
            });
        }

        // Final step: re-bind from the pane to confirm the very same flow and foreground PID
        let transcript = pi_transcript_path(pane_id, session_dir, false, provider);
        let card = match transcript {
            Some(crate::pi::PiTranscriptPath::Written {
                path, agent_dir, ..
            }) if same_file(&path, &form.transcript) => {
                bind_pi_ask(pane_id, &path, agent_dir.as_deref(), provider)
            }
            _ => None,
        };
        let fg_has_pid = provider
            .foreground_processes_after(pane_id)
            .unwrap_or_default()
            .iter()
            .any(|p| p.pid == Some(form.pid));
        let still_same = card.as_ref().is_some_and(|c| {
            c.socket == form.socket
                && c.pid == form.pid
                && same_flow(&c.flow, &form.flow)
                && fg_has_pid
        });
        if !still_same {
            self.drafts.shift_remove(pane_id);
            return Err(StoreError::PromptChanged(
                "The prompt changed before the answer was sent.".to_string(),
            ));
        }

        let req = PiAskSubmitRequest {
            flow_id: form.flow.flow_id.clone(),
            created_at: form.flow.created_at,
            session_file: form.session_file.clone(),
            response: PiAskSubmitResponsePayload {
                kind: "answer".to_string(),
                mode: "submit".to_string(),
                answers,
            },
        };
        let Some(reply) = submitter.submit(Path::new(&form.socket), &req) else {
            return Err(StoreError::BridgeUnconfirmed(
                "pi did not confirm the answer. Check the question in the terminal before sending again."
                    .to_string(),
            ));
        };
        match reply {
            PiAskSubmitReply::Ok { ok: true } => {
                self.drafts.shift_remove(pane_id);
                Ok(PiAskAnswerOutcome {
                    ok: true,
                    answered: true,
                })
            }
            PiAskSubmitReply::Err {
                ok: false,
                error,
                message,
            } => {
                if error == "timeout" {
                    return Err(StoreError::BridgeUnconfirmed(
                        "pi did not confirm the answer. Check the question in the terminal before sending again."
                            .to_string(),
                    ));
                }
                if error == "flow_not_found" {
                    self.drafts.shift_remove(pane_id);
                    return Err(StoreError::PromptChanged(
                        "The prompt changed before the answer was sent.".to_string(),
                    ));
                }
                Err(StoreError::ReplyFailed(format!(
                    "pi-ask did not take the answer: {message}"
                )))
            }
            _ => Err(StoreError::BridgeUnconfirmed(
                "pi did not confirm the answer. Check the question in the terminal before sending again."
                    .to_string(),
            )),
        }
    }
}

fn format_js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}
