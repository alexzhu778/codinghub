//! Incremental reader for agent session plans and context usage metadata.
//!
//! Direct port of `ovis/server/session-plan-reader.ts`, reusing
//! `ovis-claude-subagents`, `ovis-claude-transcript`, `ovis-conversation-and-ledgers`,
//! and `ovis-herdr-layout`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_claude_subagents::{plain, read_lines, remember};
use ovis_claude_transcript::claude_transcript::{
    claude_images, is_claude_stop_entry, is_command_entry, local_command_stdout, senpi_prompt,
    without_picture_bytes,
};
use ovis_claude_transcript::stubs::parse_iso_timestamp_ms;
use ovis_claude_transcript::transcript_records::{
    claude_handback, claude_peer_notice, is_context_clear,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_herdr_layout::types::PlanStep;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::files::format_system_time_iso;

/// Default per-poll byte budget across all transcripts (`32 MiB`).
pub const PLAN_BUDGET: isize = 32 * 1024 * 1024;
const LINE_BUDGET: usize = 8 * 1024 * 1024;
const MAX_STEPS: usize = 200;
const MAX_FILES: usize = 256;

const CHAIN_LINE: usize = 1024 * 1024;
const MAX_SINCE: usize = 10_000;
const MAX_PLACES: usize = 2_000;
const MAX_FIGURES: usize = 2_000;
const MAX_UUID: usize = 64;

const CLAUDE_STANDARD_WINDOW: u64 = 200_000;
const CLAUDE_LONG_WINDOW: u64 = 1_000_000;

/// Transcript source format supported by the session plan reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlanSource {
    #[serde(rename = "claude-transcript")]
    ClaudeTranscript,
    #[serde(rename = "codex-transcript")]
    CodexTranscript,
}

impl PlanSource {
    /// Wire string representation matching Ovis `PlanSource`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeTranscript => "claude-transcript",
            Self::CodexTranscript => "codex-transcript",
        }
    }
}

/// Mutable byte budget passed to [`read_plan`] and [`plan_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanBudget {
    pub left: isize,
}

impl Default for PlanBudget {
    fn default() -> Self {
        Self { left: PLAN_BUDGET }
    }
}

/// Result returned by [`plan_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReadState {
    pub steps: Option<Vec<PlanStep>>,
    pub behind: bool,
    pub metadata: Option<ConversationMetadata>,
}

#[derive(Debug, Clone)]
struct PendingCall {
    name: String,
    input: Map<String, Value>,
}

#[derive(Debug, Clone)]
struct Figure {
    at: usize,
    context: Option<PaneContext>,
}

#[derive(Debug, Clone)]
struct ForkedState {
    context: Option<PaneContext>,
}

#[derive(Debug, Clone)]
struct EchoState {
    line: HashSet<String>,
    forked: ForkedState,
    figures: Vec<Figure>,
}

#[derive(Debug, Clone)]
struct ClaudeChain {
    since: Option<HashSet<Option<String>>>,
    forked: Option<ForkedState>,
    last: Option<String>,
    echo: Option<EchoState>,
    count: usize,
    places: IndexMap<String, usize>,
    figures: Vec<Figure>,
}

impl ClaudeChain {
    fn new() -> Self {
        let mut since = HashSet::new();
        since.insert(None);
        Self {
            since: Some(since),
            forked: None,
            last: None,
            echo: None,
            count: 0,
            places: IndexMap::new(),
            figures: Vec::new(),
        }
    }

    fn reset_skipped() -> Self {
        Self {
            since: None,
            forked: Some(ForkedState { context: None }),
            last: None,
            echo: None,
            count: 0,
            places: IndexMap::new(),
            figures: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct ReadState {
    id: String,
    offset: u64,
    skipping: bool,
    catching: bool,
    behind: bool,
    steps: IndexMap<String, PlanStep>,
    calls: HashMap<String, PendingCall>,
    metadata: ConversationMetadata,
    claude: Option<ClaudeChain>,
}

fn reads_store() -> &'static Mutex<IndexMap<String, ReadState>> {
    static STORE: OnceLock<Mutex<IndexMap<String, ReadState>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(IndexMap::new()))
}

fn lock_reads() -> std::sync::MutexGuard<'static, IndexMap<String, ReadState>> {
    reads_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clear all cached incremental transcript reader states.
pub fn forget_plans() {
    lock_reads().clear();
}

/// Read the current plan steps for `path` (up to `budget` bytes).
#[must_use]
pub fn read_plan(
    source: PlanSource,
    path: &Path,
    budget: &mut PlanBudget,
) -> Option<Vec<PlanStep>> {
    plan_state(source, path, budget).steps
}

/// Incrementally read `path` up to `budget.left` bytes and return steps, behind flag, and metadata.
#[must_use]
pub fn plan_state(source: PlanSource, path: &Path, budget: &mut PlanBudget) -> PlanReadState {
    let Some(stat) = plain(path, None) else {
        return PlanReadState {
            steps: None,
            behind: false,
            metadata: None,
        };
    };

    let key = format!("{}\0{}", source.as_str(), path.to_string_lossy());
    let mut store = lock_reads();
    let mut state = match store.shift_remove(&key) {
        Some(existing) if existing.id == stat.id && existing.offset <= stat.size => existing,
        _ => ReadState {
            id: stat.id.clone(),
            offset: 0,
            skipping: false,
            catching: true,
            behind: true,
            steps: IndexMap::new(),
            calls: HashMap::new(),
            metadata: ConversationMetadata::default(),
            claude: if source == PlanSource::ClaudeTranscript {
                Some(ClaudeChain::new())
            } else {
                None
            },
        },
    };

    state.behind = state.offset < stat.size;
    while state.offset < stat.size && budget.left > 0 {
        let cur_offset = state.offset;
        let cur_skipping = state.skipping;
        let done = read_lines(
            path,
            cur_offset,
            &stat,
            LINE_BUDGET,
            |line, _| {
                match source {
                    PlanSource::ClaudeTranscript => claude_line(&mut state, line),
                    PlanSource::CodexTranscript => codex_line(&mut state, line),
                }
                context_line(&mut state, source, line);
            },
            cur_skipping,
        );
        if done.skipping && state.claude.is_some() {
            state.claude = Some(ClaudeChain::reset_skipped());
        }
        if done.failed {
            state.behind = true;
            break;
        }
        let consumed = done.offset.saturating_sub(state.offset);
        state.offset = done.offset;
        state.skipping = done.skipping;
        state.behind = done.more;
        budget.left = budget
            .left
            .saturating_sub(isize::try_from(consumed).unwrap_or(isize::MAX));
        if consumed == 0 || !done.more {
            break;
        }
    }

    if !state.behind {
        state.catching = false;
    }

    let steps = if state.catching || state.steps.is_empty() {
        None
    } else {
        Some(state.steps.values().cloned().collect())
    };
    let metadata = if state.catching {
        None
    } else {
        Some(on_branch(&state))
    };
    let behind = state.behind;
    remember(&mut store, key, state, MAX_FILES);
    PlanReadState {
        steps,
        behind,
        metadata,
    }
}

fn on_branch(read: &ReadState) -> ConversationMetadata {
    let Some(forked) = fork_of(read.claude.as_ref()) else {
        return read.metadata.clone();
    };
    let mut metadata = read.metadata.clone();
    metadata.context = forked.context.clone();
    metadata
}

fn fork_of(chain: Option<&ClaudeChain>) -> Option<&ForkedState> {
    let chain = chain?;
    if let Some(echo) = &chain.echo
        && let Some(last) = &chain.last
        && echo.line.contains(last)
    {
        return Some(&echo.forked);
    }
    chain.forked.as_ref()
}

fn claude_command_echo_record(entry: &Map<String, Value>) -> bool {
    let text = if entry.get("type").and_then(Value::as_str) == Some("system")
        && entry.get("subtype").and_then(Value::as_str) == Some("local_command")
    {
        entry.get("content").and_then(Value::as_str)
    } else if entry.get("type").and_then(Value::as_str) == Some("user")
        && entry.get("isMeta").and_then(Value::as_bool) != Some(true)
    {
        entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
    } else {
        None
    };
    let Some(raw) = text else {
        return false;
    };
    let trimmed = js_trim(raw);
    let after_msg = if let Some(rest) = trimmed.strip_prefix("<command-message>") {
        if let Some(end) = rest.find("</command-message>") {
            let inner = &rest[..end];
            if inner.contains('<') {
                return false;
            }
            js_trim(&rest[end + "</command-message>".len()..])
        } else {
            return false;
        }
    } else {
        trimmed
    };
    after_msg.starts_with("<command-name>/")
}

fn opens_claude_turn(entry_val: &Value, entry: &Map<String, Value>) -> bool {
    if claude_peer_notice(entry_val).is_some() {
        return claude_handback(entry_val).is_none();
    }
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    let content = entry
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"));
    if is_claude_stop_entry(entry, content) {
        return false;
    }
    if let Some(text) = content.and_then(Value::as_str) {
        return !is_command_entry(text, entry);
    }
    let Some(blocks) = content.and_then(Value::as_array) else {
        return false;
    };
    let sent = senpi_prompt(entry, content);
    let has_text = sent.own.iter().any(|block| {
        block
            .as_object()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .is_some_and(|t| {
                let trimmed = js_trim(t);
                !trimmed.is_empty() && !is_command_entry(trimmed, entry)
            })
    });
    if has_text {
        return true;
    }
    let has_tool_result = blocks.iter().any(|b| {
        b.as_object()
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str)
            == Some("tool_result")
    });
    if has_tool_result {
        return false;
    }
    let uuid = entry.get("uuid").and_then(Value::as_str);
    !claude_images(uuid, &sent.own, &[]).is_empty()
}

fn follow_chain(chain: &mut ClaudeChain, line: &str) -> Option<usize> {
    if !line.contains("\"uuid\"") {
        return None;
    }
    let text_owned;
    let text = if line.len() > CHAIN_LINE {
        text_owned = without_picture_bytes(line);
        text_owned.as_str()
    } else {
        line
    };
    let entry_val: Option<Value> = if text.len() <= CHAIN_LINE {
        serde_json::from_str::<Value>(text).ok()
    } else {
        None
    };
    let Some(val) = entry_val else {
        chain.since = None;
        chain.last = None;
        return None;
    };
    let Some(entry) = val.as_object() else {
        chain.since = None;
        chain.last = None;
        return None;
    };
    let uuid = entry.get("uuid").and_then(Value::as_str)?;
    if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    chain.last = Some(uuid.to_owned());
    let place = chain.count;
    chain.count += 1;

    if is_context_clear(&val, "claude-transcript") {
        let mut since = HashSet::new();
        since.insert(None);
        since.insert(Some(uuid.to_owned()));
        chain.since = Some(since);
        chain.forked = None;
        chain.echo = None;
        chain.places.clear();
        chain.figures.clear();
        return Some(place);
    }

    if uuid.len() <= MAX_UUID {
        remember(&mut chain.places, uuid.to_owned(), place, MAX_PLACES);
    }

    // `parent`: None means undefined (absent/invalid), Some(None) means null, Some(Some(s)) means string
    let parent: Option<Option<String>> = match entry.get("parentUuid") {
        Some(Value::Null) => match entry.get("logicalParentUuid").and_then(Value::as_str) {
            Some(logical) => Some(Some(logical.to_owned())),
            None => Some(None),
        },
        Some(Value::String(s)) => Some(Some(s.clone())),
        _ => None,
    };

    let answer = entry.get("type").and_then(Value::as_str) == Some("assistant");
    let off_chain = !answer
        && parent
            .as_ref()
            .is_some_and(|p| chain.since.as_ref().is_some_and(|since| !since.contains(p)));
    let has_echo = chain.echo.is_some();
    let prompt = !answer && (has_echo || off_chain) && opens_claude_turn(&val, entry);

    let mut promote_echo = false;
    if let Some(echo) = &mut chain.echo
        && let Some(Some(parent_str)) = &parent
        && echo.line.contains(parent_str)
    {
        if prompt {
            promote_echo = true;
        } else {
            echo.line.insert(uuid.to_owned());
            if echo.line.len() > MAX_SINCE {
                promote_echo = true;
            }
        }
    } else if prompt {
        chain.echo = None;
    }
    if promote_echo && let Some(echo) = chain.echo.take() {
        chain.forked = Some(echo.forked);
        chain.figures = echo.figures;
    }

    if off_chain && (prompt || claude_command_echo_record(entry)) {
        let at = parent
            .as_ref()
            .and_then(|p| p.as_deref())
            .and_then(|p| chain.places.get(p).copied());
        let figures: Vec<Figure> = match at {
            None => Vec::new(),
            Some(at_pos) => chain
                .figures
                .iter()
                .filter(|f| f.at <= at_pos)
                .cloned()
                .collect(),
        };
        let forked = ForkedState {
            context: figures.last().and_then(|f| f.context.clone()),
        };
        if prompt {
            chain.forked = Some(forked);
            chain.figures = figures;
        } else {
            let mut line_set = HashSet::new();
            line_set.insert(uuid.to_owned());
            chain.echo = Some(EchoState {
                line: line_set,
                forked,
                figures,
            });
        }
    }

    if answer {
        let mut since = HashSet::new();
        since.insert(Some(uuid.to_owned()));
        chain.since = Some(since);
    } else if let Some(since) = &mut chain.since {
        since.insert(Some(uuid.to_owned()));
        if since.len() > MAX_SINCE {
            chain.since = None;
        }
    }
    Some(place)
}

fn note_figure(figures: &mut Vec<Figure>, at: usize, context: Option<PaneContext>) {
    if figures.last().is_some_and(|f| f.context == context) {
        return;
    }
    figures.push(Figure { at, context });
    if figures.len() > MAX_FIGURES {
        figures.remove(0);
    }
}

fn context_of_tokens(
    used: u64,
    model: Option<&str>,
    window: Option<u64>,
    before: Option<PaneContext>,
) -> Option<PaneContext> {
    if used == 0 {
        return before;
    }
    if let Some(w) = window {
        return Some(PaneContext {
            used,
            window: Some(w),
        });
    }
    let long = model.is_some_and(|m| m.starts_with("claude"))
        && (used > CLAUDE_STANDARD_WINDOW
            || before.as_ref().and_then(|b| b.window) == Some(CLAUDE_LONG_WINDOW));
    Some(PaneContext {
        used,
        window: if long { Some(CLAUDE_LONG_WINDOW) } else { None },
    })
}

fn label_str(val: Option<&Value>) -> Option<String> {
    let raw = val?.as_str()?;
    let trimmed = js_trim(raw);
    if trimmed.is_empty() || raw.starts_with('<') {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn count_u64(val: Option<&Value>) -> u64 {
    let Some(num) = val.and_then(Value::as_f64) else {
        return 0;
    };
    if num.is_finite() && num > 0.0 {
        num as u64
    } else {
        0
    }
}

fn claude_command_setting(entry: &Map<String, Value>) -> (Option<String>, Option<String>) {
    if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return (None, None);
    }
    let local = entry.get("type").and_then(Value::as_str) == Some("system")
        && entry.get("subtype").and_then(Value::as_str) == Some("local_command");
    let answer = entry.get("type").and_then(Value::as_str) == Some("user")
        && entry.get("isMeta").and_then(Value::as_bool) != Some(true)
        && !entry.contains_key("origin")
        && !entry.contains_key("permissionMode");
    if !local && !answer {
        return (None, None);
    }
    let content = if local {
        entry.get("content")
    } else {
        entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
    };
    let Some(stdout) = local_command_stdout(content) else {
        return (None, None);
    };
    let Some(said) = stdout.split('\n').next().filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let command = entry
        .get("commandRun")
        .and_then(Value::as_object)
        .and_then(|c| label_str(c.get("command")));

    if let Some(rest) = said.strip_prefix("Set model to ")
        && (command.is_none() || command.as_deref() == Some("model"))
    {
        let raw_name = if let Some(after_tick) = rest.strip_prefix('`') {
            after_tick.split('`').next().unwrap_or("")
        } else if let Some(idx) = rest.find(" and saved ") {
            &rest[..idx]
        } else if let Some(idx) = rest.find(" for this session") {
            &rest[..idx]
        } else {
            rest
        };
        static MODEL_NAME_RE: OnceLock<Option<Regex>> = OnceLock::new();
        let re = MODEL_NAME_RE.get_or_init(|| {
            Regex::new(r"(?i)^(opus|sonnet|haiku) (\d+)(?:\.(0|\d+))?(?: \(1M context\))?(?: \(default\))?$").ok()
        });
        if let Some(caps) = re.as_ref().and_then(|r| r.captures(raw_name)) {
            let family = caps
                .get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            let major = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
            let minor = caps
                .get(3)
                .map(|m| format!("-{}", m.as_str()))
                .unwrap_or_default();
            let model = format!("claude-{family}-{major}{minor}");
            let effort = extract_model_effort(said);
            return (Some(model), effort);
        }
        return (None, None);
    }

    if let Some(rest) = said.strip_prefix("Set effort level to ")
        && (command.is_none() || command.as_deref() == Some("effort"))
    {
        let token = rest.split(' ').next().unwrap_or("");
        if matches!(token, "low" | "medium" | "high" | "xhigh" | "max") {
            return (None, Some(token.to_owned()));
        }
    }
    (None, None)
}

fn extract_model_effort(said: &str) -> Option<String> {
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        let suffix = format!(" with `{effort}` effort");
        if said.ends_with(&suffix) {
            return Some(effort.to_owned());
        }
    }
    None
}

fn parse_plan_metadata_line(
    line: &str,
    source: PlanSource,
    before: &ConversationMetadata,
) -> ConversationMetadata {
    let mut metadata = before.clone();
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return metadata;
    };
    let Some(entry) = val.as_object() else {
        return metadata;
    };
    if is_context_clear(&val, source.as_str()) {
        metadata.model = None;
        metadata.reasoning_effort = None;
        metadata.context = None;
        metadata.provider = None;
        return metadata;
    }

    match source {
        PlanSource::CodexTranscript => {
            let entry_type = entry.get("type").and_then(Value::as_str);
            let payload = entry.get("payload").and_then(Value::as_object);
            if entry_type == Some("event_msg")
                && payload.and_then(|p| p.get("type")).and_then(Value::as_str)
                    == Some("token_count")
            {
                let info = payload
                    .and_then(|p| p.get("info"))
                    .and_then(Value::as_object);
                let window = count_u64(info.and_then(|i| i.get("model_context_window")));
                let used = count_u64(
                    info.and_then(|i| i.get("last_token_usage"))
                        .and_then(Value::as_object)
                        .and_then(|u| u.get("total_tokens")),
                );
                metadata.context = context_of_tokens(
                    used,
                    metadata.model.as_deref(),
                    if window > 0 { Some(window) } else { None },
                    metadata.context,
                );
                return metadata;
            }
            if !matches!(entry_type, Some("turn_context" | "session_meta")) {
                return metadata;
            }
            if let Some(payload) = payload {
                let settings = payload
                    .get("collaboration_mode")
                    .and_then(Value::as_object)
                    .and_then(|cm| cm.get("settings"))
                    .and_then(Value::as_object);
                let model = label_str(payload.get("model"))
                    .or_else(|| settings.and_then(|s| label_str(s.get("model"))));
                let effort_val = if payload.contains_key("effort") {
                    payload.get("effort")
                } else if payload.contains_key("reasoning_effort") {
                    payload.get("reasoning_effort")
                } else {
                    settings.and_then(|s| s.get("reasoning_effort"))
                };
                if let Some(m) = &model {
                    metadata.model = Some(m.clone());
                }
                if model.is_some() || effort_val.is_some() {
                    metadata.reasoning_effort = label_str(effort_val);
                }
            }
        }
        PlanSource::ClaudeTranscript => {
            let entry_type = entry.get("type").and_then(Value::as_str);
            let is_sidechain = entry.get("isSidechain").and_then(Value::as_bool) == Some(true);
            let message = entry.get("message").and_then(Value::as_object);
            if entry_type == Some("assistant") {
                if let Some(model) = message.and_then(|m| label_str(m.get("model"))) {
                    metadata.model = Some(model);
                }
                if entry.contains_key("effort") {
                    metadata.reasoning_effort = label_str(entry.get("effort"));
                }
            }
            let (cmd_model, cmd_effort) = claude_command_setting(entry);
            if let Some(m) = cmd_model {
                metadata.model = Some(m);
            }
            if let Some(e) = cmd_effort {
                metadata.reasoning_effort = Some(e);
            }
            if !is_sidechain
                && matches!(entry_type, Some("user" | "permission-mode"))
                && let Some(mode) = label_str(entry.get("permissionMode"))
            {
                metadata.permission_mode = Some(mode);
            }
            if entry_type == Some("assistant")
                && !is_sidechain
                && message.and_then(|m| label_str(m.get("model"))).is_some()
            {
                let usage = message
                    .and_then(|m| m.get("usage"))
                    .and_then(Value::as_object);
                let used = count_u64(usage.and_then(|u| u.get("input_tokens")))
                    .saturating_add(count_u64(
                        usage.and_then(|u| u.get("cache_creation_input_tokens")),
                    ))
                    .saturating_add(count_u64(
                        usage.and_then(|u| u.get("cache_read_input_tokens")),
                    ));
                metadata.context =
                    context_of_tokens(used, metadata.model.as_deref(), None, metadata.context);
            }
        }
    }

    metadata
}

fn has_context_mark(source: PlanSource, line: &str) -> bool {
    match source {
        PlanSource::ClaudeTranscript => {
            line.contains("\"usage\"")
                || line.contains("command-name>")
                || line.contains("local-command-stdout>")
        }
        PlanSource::CodexTranscript => {
            line.contains("\"token_count\"")
                || line.contains("\"turn_context\"")
                || line.contains("\"session_meta\"")
        }
    }
}

fn context_line(read: &mut ReadState, source: PlanSource, line: &str) {
    let place = read
        .claude
        .as_mut()
        .and_then(|chain| follow_chain(chain, line));
    if has_context_mark(source, line) {
        let before = read.metadata.context.clone();
        read.metadata = parse_plan_metadata_line(line, source, &read.metadata);
        if let Some(ctx) = &read.metadata.context
            && read.metadata.context != before
            && let Some(chain) = &mut read.claude
        {
            if let Some(forked) = &mut chain.forked {
                forked.context = context_of_tokens(
                    ctx.used,
                    read.metadata.model.as_deref(),
                    None,
                    forked.context.clone(),
                );
            }
            if let Some(echo) = &mut chain.echo {
                echo.forked.context = context_of_tokens(
                    ctx.used,
                    read.metadata.model.as_deref(),
                    None,
                    echo.forked.context.clone(),
                );
            }
        }
    }
    if let Some(chain) = &mut read.claude
        && let Some(place_idx) = place
    {
        let main_ctx = match &chain.forked {
            Some(forked) => forked.context.clone(),
            None => read.metadata.context.clone(),
        };
        note_figure(&mut chain.figures, place_idx, main_ctx);
        if let Some(echo) = &mut chain.echo {
            let echo_ctx = echo.forked.context.clone();
            note_figure(&mut echo.figures, place_idx, echo_ctx);
        }
    }
}

fn words(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?;
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(300).collect();
    Some(truncated)
}

fn id_of(value: Option<&Value>) -> Option<String> {
    let val = value?;
    if let Some(n) = val.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = val.as_u64() {
        return Some(n.to_string());
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
    {
        return Some(f.to_string());
    }
    words(Some(val))
}

fn stamp(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?;
    let ms = parse_iso_timestamp_ms(raw)?;
    let time = if ms >= 0 {
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64)
    } else {
        std::time::UNIX_EPOCH.checked_sub(std::time::Duration::from_millis(ms.unsigned_abs()))?
    };
    Some(format_system_time_iso(time))
}

fn is_valid_status(status: &str) -> bool {
    matches!(status, "pending" | "in_progress" | "completed")
}

fn claude_line(read: &mut ReadState, line: &str) {
    let calling =
        line.contains("\"name\":\"TaskCreate\"") || line.contains("\"name\":\"TaskUpdate\"");
    let answering = !read.calls.is_empty() && line.contains("\"tool_result\"");
    if !calling && !answering {
        return;
    }
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(entry) = val.as_object() else {
        return;
    };
    let Some(content) = entry
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for value in content {
        let Some(block) = value.as_object() else {
            continue;
        };
        let block_type = block.get("type").and_then(Value::as_str);
        if block_type == Some("tool_use")
            && let Some(name) = block.get("name").and_then(Value::as_str)
            && matches!(name, "TaskCreate" | "TaskUpdate")
            && let Some(id) = block.get("id").and_then(Value::as_str)
        {
            let input = block
                .get("input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            read.calls.insert(
                id.to_owned(),
                PendingCall {
                    name: name.to_owned(),
                    input,
                },
            );
            continue;
        }
        if block_type != Some("tool_result") {
            continue;
        }
        let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(call) = read.calls.remove(tool_use_id) else {
            continue;
        };
        if block.get("is_error").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let answer = entry.get("toolUseResult").and_then(Value::as_object);
        let at = stamp(entry.get("timestamp"));
        if call.name == "TaskCreate" {
            claude_created(read, &call.input, answer, block.get("content"));
        } else {
            claude_updated(read, &call.input, answer, at);
        }
    }
    if read.calls.len() > MAX_STEPS {
        read.calls.clear();
    }
}

fn claude_created(
    read: &mut ReadState,
    input: &Map<String, Value>,
    answer: Option<&Map<String, Value>>,
    content: Option<&Value>,
) {
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.as_object()?.get("text")?.as_str())
            .collect::<String>(),
        _ => String::new(),
    };
    let id = answer
        .and_then(|a| a.get("task"))
        .and_then(Value::as_object)
        .and_then(|t| id_of(t.get("id")))
        .or_else(|| parse_task_created_id(&text));
    let Some(id) = id else {
        return;
    };
    if read.steps.values().all(|step| step.status == "completed") {
        read.steps.clear();
    }
    if read.steps.len() >= MAX_STEPS {
        return;
    }
    let label = words(input.get("subject")).unwrap_or_else(|| format!("#{id}"));
    let active = words(input.get("activeForm"));
    read.steps.insert(
        id.clone(),
        PlanStep {
            id,
            label,
            active,
            status: "pending".to_owned(),
            blocked_by: Vec::new(),
            owner: None,
            started_at: None,
            ended_at: None,
        },
    );
}

fn parse_task_created_id(text: &str) -> Option<String> {
    let rest = text.strip_prefix("Task #")?;
    let end = rest.find(js_blank::is_js_whitespace)?;
    let id = &rest[..end];
    if id.is_empty() {
        return None;
    }
    let after = &rest[end..];
    if after.starts_with(" created") {
        Some(id.to_owned())
    } else {
        None
    }
}

fn claude_updated(
    read: &mut ReadState,
    input: &Map<String, Value>,
    answer: Option<&Map<String, Value>>,
    at: Option<String>,
) {
    if answer
        .and_then(|a| a.get("success"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return;
    }
    let Some(id) = id_of(input.get("taskId")) else {
        return;
    };
    if !read.steps.contains_key(&id) {
        return;
    }
    let status = input.get("status").and_then(Value::as_str);
    if status == Some("deleted") {
        read.steps.shift_remove(&id);
        for other in read.steps.values_mut() {
            other.blocked_by.retain(|before| before != &id);
        }
        return;
    }

    let valid_ids = |value: Option<&Value>, steps: &IndexMap<String, PlanStep>| -> Vec<String> {
        let Some(arr) = value.and_then(Value::as_array) else {
            return Vec::new();
        };
        arr.iter()
            .filter_map(|item| {
                let other = id_of(Some(item))?;
                if other != id && steps.contains_key(&other) {
                    Some(other)
                } else {
                    None
                }
            })
            .collect()
    };
    let add_blocked_by = valid_ids(input.get("addBlockedBy"), &read.steps);
    let add_blocks = valid_ids(input.get("addBlocks"), &read.steps);

    if let Some(step) = read.steps.get_mut(&id) {
        if let Some(st) = status
            && is_valid_status(st)
            && st != step.status
        {
            step.status = st.to_owned();
            if step.status == "in_progress" {
                if step.started_at.is_none() {
                    step.started_at = at.clone();
                }
                step.ended_at = None;
            } else if step.status == "completed" {
                step.ended_at = at.clone();
            } else if step.status == "pending" {
                step.ended_at = None;
            }
        }
        if let Some(label) = words(input.get("subject")) {
            step.label = label;
        }
        if let Some(active) = words(input.get("activeForm")) {
            step.active = Some(active);
        }
        if input.get("owner").and_then(Value::as_str).is_some() {
            step.owner = words(input.get("owner"));
        }
        for before in add_blocked_by {
            if !step.blocked_by.contains(&before) {
                step.blocked_by.push(before);
            }
        }
    }
    for after in add_blocks {
        if let Some(other) = read.steps.get_mut(&after)
            && !other.blocked_by.contains(&id)
        {
            other.blocked_by.push(id.clone());
        }
    }
}

fn codex_line(read: &mut ReadState, line: &str) {
    if !line.contains("update_plan") {
        return;
    }
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(entry) = val.as_object() else {
        return;
    };
    let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
        return;
    };
    if payload.get("type").and_then(Value::as_str) != Some("function_call")
        || payload.get("name").and_then(Value::as_str) != Some("update_plan")
    {
        return;
    }
    let Some(args_str) = payload.get("arguments").and_then(Value::as_str) else {
        return;
    };
    let Ok(args_val) = serde_json::from_str::<Value>(args_str) else {
        return;
    };
    let Some(items) = args_val
        .as_object()
        .and_then(|a| a.get("plan"))
        .and_then(Value::as_array)
    else {
        return;
    };

    let at = stamp(entry.get("timestamp"));
    let before: HashMap<String, PlanStep> = read
        .steps
        .values()
        .map(|step| (step.label.clone(), step.clone()))
        .collect();
    read.steps.clear();
    for item in items.iter().take(MAX_STEPS) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(label) = words(obj.get("step")) else {
            continue;
        };
        let raw_status = obj.get("status").and_then(Value::as_str);
        let status = match raw_status {
            Some(s) if is_valid_status(s) => s,
            _ => "pending",
        };
        let known = before.get(&label);
        let prev_len = read.steps.len();
        let id = (prev_len + 1).to_string();
        let started_at = if status == "pending" {
            None
        } else {
            known
                .and_then(|k| k.started_at.clone())
                .or_else(|| at.clone())
        };
        let ended_at = if status == "completed" {
            known
                .and_then(|k| k.ended_at.clone())
                .or_else(|| at.clone())
        } else {
            None
        };
        let blocked_by = if prev_len > 0 {
            vec![prev_len.to_string()]
        } else {
            Vec::new()
        };
        read.steps.insert(
            id.clone(),
            PlanStep {
                id,
                label,
                active: None,
                status: status.to_owned(),
                blocked_by,
                owner: None,
                started_at,
                ended_at,
            },
        );
    }
}

