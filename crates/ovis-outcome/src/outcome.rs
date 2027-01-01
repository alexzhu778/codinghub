//! Pure-Rust port of `work/ovis/server/outcome.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use ovis_dialogs_core::shared::{PromptKind, skill_syntax};
use ovis_dialogs_core::{
    DialogReader, DialogReaderKind, ParsedPrompt, ReaderContext, clean_line, strip_ansi,
    without_claude_side_panel,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::protocol::{
    CommandEvidenceKind, CommandForm, CommandFormMatch, CommandInteraction, CommandOutcome,
    CommandOutcomeEvidence, CommandOutcomeState, CommandSource, CommandTrigger, CommandVisibility,
    SlashCommand,
};
use crate::time::{format_iso_date, parse_iso_date};

pub const WINDOW_MS: i64 = 10 * 60_000;
pub const RESULT_RESERVATION_CAP: usize = 64;

pub const PI_EVIDENCE_TYPES: &[&str] = &["model_change", "thinking_level_change", "compaction"];

fn cached_regex<'a>(cell: &'a OnceLock<Option<Regex>>, pattern: &str) -> Option<&'a Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

fn invocation_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?:^|\s)([/$@])([^\s/$@]\S*)")
}

fn valid_unknown_command_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[\p{L}\p{N}_:-]+$")
}

fn whitespace_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\s+")
}

fn claude_command_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?s)^(?:<command-name>(/[^<]+)</command-name>\s*<command-message>[^<]*</command-message>|<command-message>[^<]*</command-message>\s*<command-name>(/[^<]+)</command-name>)(?:\s*<command-args>(.*)</command-args>)?$",
    )
}

fn claude_compact_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^/compact(?:\s|$)")
}

fn default_echo_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[❯›>]\s+(.+)$")
}

fn inline_command_token_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"[/$@]\S.*$")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvocation {
    pub name: String,
    pub argument: String,
    pub form: Option<CommandForm>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEvidence {
    pub offset: usize,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettledScreen {
    pub screen: String,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSend {
    pub id: String,
    pub text: String,
    pub at: i64,
    pub agent: String,
    pub identity: String,
    pub screen: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<i64>,
    pub form: Option<CommandForm>,
    pub invocations: Vec<CommandInvocation>,
    #[serde(rename = "resultEchoes", skip_serializing_if = "Option::is_none")]
    pub result_echoes: Option<IndexMap<String, Option<usize>>>,
    #[serde(rename = "resultEchoLimit", skip_serializing_if = "Option::is_none")]
    pub result_echo_limit: Option<IndexMap<String, Option<usize>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<CommandOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unattached: Option<Vec<String>>,
    #[serde(rename = "countedCut", skip_serializing_if = "Option::is_none")]
    pub counted_cut: Option<bool>,
    #[serde(rename = "dialogId", skip_serializing_if = "Option::is_none")]
    pub dialog_id: Option<String>,
    #[serde(rename = "dialogObserved", skip_serializing_if = "Option::is_none")]
    pub dialog_observed: Option<bool>,
    #[serde(rename = "closedAt", skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    #[serde(rename = "transcriptClosedAt", skip_serializing_if = "Option::is_none")]
    pub transcript_closed_at: Option<i64>,
    #[serde(rename = "transcriptStore", skip_serializing_if = "Option::is_none")]
    pub transcript_store: Option<String>,
    #[serde(rename = "transcriptEcho", skip_serializing_if = "Option::is_none")]
    pub transcript_echo: Option<usize>,
    #[serde(rename = "transcriptEvidence", skip_serializing_if = "Option::is_none")]
    pub transcript_evidence: Option<TranscriptEvidence>,
    #[serde(
        rename = "transcriptAmbiguous",
        skip_serializing_if = "Option::is_none"
    )]
    pub transcript_ambiguous: Option<bool>,
    #[serde(rename = "waitingSince", skip_serializing_if = "Option::is_none")]
    pub waiting_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<SettledScreen>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDialog {
    pub id: String,
    pub reader: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalEvidenceKind {
    #[serde(rename = "dialog")]
    Dialog,
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "side-store")]
    SideStore,
}

impl From<ExternalEvidenceKind> for CommandEvidenceKind {
    fn from(kind: ExternalEvidenceKind) -> Self {
        match kind {
            ExternalEvidenceKind::Dialog => Self::Dialog,
            ExternalEvidenceKind::Native => Self::Native,
            ExternalEvidenceKind::SideStore => Self::SideStore,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalEvidence {
    pub kind: ExternalEvidenceKind,
    pub at: i64,
    #[serde(rename = "catalogChanged", skip_serializing_if = "Option::is_none")]
    pub catalog_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandTranscriptRecord {
    pub offset: usize,
    pub entry: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TranscriptInput {
    Text(String),
    Records(Vec<CommandTranscriptRecord>),
}

#[derive(Debug, Clone, Default)]
pub struct OutcomeObservation {
    pub now: i64,
    pub next_at: Option<i64>,
    pub screen: Option<String>,
    pub result_screen: Option<String>,
    pub top: Option<i64>,
    pub transcript: Option<TranscriptInput>,
    pub transcript_at: Option<i64>,
    pub readers: Vec<DialogReader>,
    pub dialog: Option<ObservedDialog>,
    pub waiting_since: Option<i64>,
    pub settled_since: Option<i64>,
    pub evidence: Option<ExternalEvidence>,
}

fn normalize(text: &str) -> String {
    match whitespace_re() {
        Some(re) => re.replace_all(text, " ").trim().to_string(),
        None => text.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn utf16_slice_prefix(s: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in s.char_indices() {
        let len16 = ch.len_utf16();
        if units + len16 > max_units {
            break;
        }
        units += len16;
        end_byte = idx + ch.len_utf8();
    }
    s[..end_byte].to_string()
}

fn utf16_slice_suffix(s: &str, max_units: usize) -> String {
    let total_units: usize = s.chars().map(char::len_utf16).sum();
    if total_units <= max_units {
        return s.to_string();
    }
    let skip_units = total_units - max_units;
    let mut units = 0usize;
    let mut start_byte = s.len();
    for (idx, ch) in s.char_indices() {
        if units >= skip_units {
            start_byte = idx;
            break;
        }
        units += ch.len_utf16();
        if units >= skip_units {
            start_byte = idx + ch.len_utf8();
            break;
        }
    }
    s[start_byte..].to_string()
}

/// Extract command invocations from user input text according to the agent's
/// skill syntax and slash-command catalog.
pub fn command_invocations(
    agent: &str,
    text: &str,
    commands: &[SlashCommand],
) -> Vec<CommandInvocation> {
    let syntax = skill_syntax(Some(agent));
    let mut matches = Vec::new();
    let trimmed = text.trim();
    let Some(inv_re) = invocation_re() else {
        return matches;
    };

    for caps in inv_re.captures_iter(trimmed) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let trigger = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let name = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let leading = full.start() == 0;
        let name_lower = name.to_lowercase();

        let row = commands.iter().find(|row| {
            if row.name.to_lowercase() != name_lower {
                return false;
            }
            if trigger == "@" {
                return agent == "opencode" && row.trigger == Some(CommandTrigger::At);
            }
            if leading {
                if syntax.skill_triggers.len() > 1 {
                    return trigger == "/"
                        || (trigger == "$" && row.source == CommandSource::Skill);
                }
                let row_trigger = row.trigger.map(CommandTrigger::as_str).unwrap_or("/");
                return row_trigger == trigger;
            }
            if row.source != CommandSource::Skill
                || (trigger != "/" && trigger != "$")
                || !syntax.inline.iter().any(|t| t == trigger)
            {
                return false;
            }
            if agent == "codex" {
                return row.trigger == Some(CommandTrigger::Dollar);
            }
            if agent == "claude" {
                return row.trigger.is_none();
            }
            if agent == "omp" {
                return row.name.starts_with("skill:");
            }
            true
        });

        if !leading && row.is_none() {
            continue;
        }
        if leading && trigger == "$" && !syntax.skill_triggers.iter().any(|t| t == "$") {
            continue;
        }
        if trigger == "@" && (agent != "opencode" || row.is_none()) {
            continue;
        }
        if row.is_none() && (!leading || trigger == "@") {
            continue;
        }
        if row.is_none() && !valid_unknown_command_re().is_some_and(|re| re.is_match(name)) {
            continue;
        }

        let argument = trimmed[full.end()..].trim().to_string();
        let forms: &[CommandForm] = row.and_then(|r| r.forms.as_deref()).unwrap_or(&[]);
        let sub = argument
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_lowercase();
        let bare = forms
            .iter()
            .find(|f| f.match_kind == CommandFormMatch::Bare)
            .cloned();

        let form = if row.and_then(|r| r.visibility) == Some(CommandVisibility::Terminal)
            || (agent == "omp" && name == "btw")
        {
            Some(CommandForm {
                match_kind: CommandFormMatch::Bare,
                interaction: CommandInteraction::Terminal,
                dialog: None,
            })
        } else if argument.is_empty() {
            bare
        } else {
            forms
                .iter()
                .find(|f| match &f.match_kind {
                    CommandFormMatch::Sub { sub: form_sub } => form_sub.to_lowercase() == sub,
                    _ => false,
                })
                .cloned()
                .or_else(|| {
                    forms
                        .iter()
                        .find(|f| f.match_kind == CommandFormMatch::Other)
                        .cloned()
                })
                .or(bare)
        };

        matches.push(CommandInvocation {
            name: name.to_string(),
            argument,
            form,
        });
    }

    matches
}

/// Parse newline-delimited JSON transcript lines into byte-offset-indexed records.
pub fn command_transcript_records(text: &str, start: usize) -> Vec<CommandTranscriptRecord> {
    let mut records = Vec::new();
    let mut offset = start;
    for line in text.split('\n') {
        if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) {
            let entry_type = entry.get("type").and_then(Value::as_str);
            let custom_type = entry.get("customType").and_then(Value::as_str);
            if matches!(
                entry_type,
                Some(
                    "system"
                        | "user"
                        | "message"
                        | "response_item"
                        | "event_msg"
                        | "model_change"
                        | "thinking_level_change"
                        | "compaction"
                        | "compacted"
                )
            ) || (entry_type == Some("custom") && custom_type == Some("context_clear"))
            {
                records.push(CommandTranscriptRecord { offset, entry });
            } else if entry_type == Some("custom_message") && custom_type == Some("skill-prompt") {
                let mut details_out = Map::new();
                if let Some(Value::Object(details)) = entry.get("details") {
                    if let Some(name) = details.get("name") {
                        details_out.insert("name".to_string(), name.clone());
                    }
                    if let Some(args) = details.get("args") {
                        details_out.insert("args".to_string(), args.clone());
                    }
                }
                let mut compact = Map::new();
                if let Some(v) = entry.get("type") {
                    compact.insert("type".to_string(), v.clone());
                }
                if let Some(v) = entry.get("customType") {
                    compact.insert("customType".to_string(), v.clone());
                }
                if let Some(v) = entry.get("id") {
                    compact.insert("id".to_string(), v.clone());
                }
                if let Some(v) = entry.get("parentId") {
                    compact.insert("parentId".to_string(), v.clone());
                }
                if let Some(v) = entry.get("timestamp") {
                    compact.insert("timestamp".to_string(), v.clone());
                }
                compact.insert("details".to_string(), Value::Object(details_out));
                records.push(CommandTranscriptRecord {
                    offset,
                    entry: compact,
                });
            } else if let Some(uuid) = entry.get("uuid").filter(|v| v.is_string()) {
                let mut compact = Map::new();
                compact.insert("uuid".to_string(), uuid.clone());
                if let Some(parent_uuid) = entry.get("parentUuid") {
                    compact.insert("parentUuid".to_string(), parent_uuid.clone());
                }
                records.push(CommandTranscriptRecord {
                    offset,
                    entry: compact,
                });
            } else if let Some(id) = entry.get("id").filter(|v| v.is_string()) {
                let mut compact = Map::new();
                compact.insert("id".to_string(), id.clone());
                if let Some(parent_id) = entry.get("parentId") {
                    compact.insert("parentId".to_string(), parent_id.clone());
                }
                records.push(CommandTranscriptRecord {
                    offset,
                    entry: compact,
                });
            }
        }
        offset += line.len() + 1;
    }
    records
}

fn claude_command(entry: &Map<String, Value>) -> Option<String> {
    let entry_type = entry.get("type").and_then(Value::as_str);
    let content = if entry_type == Some("system")
        && entry.get("subtype").and_then(Value::as_str) == Some("local_command")
    {
        entry.get("content").and_then(Value::as_str)
    } else if entry_type == Some("user") && !is_truthy(entry.get("isMeta")) {
        entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
    } else {
        None
    }?;
    let caps = claude_command_re()?.captures(content.trim())?;
    let cmd = caps.get(1).or_else(|| caps.get(2))?.as_str();
    let args = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    Some(normalize(&format!("{cmd} {args}")))
}

fn command_echo(agent: &str, entry: &Map<String, Value>) -> Option<String> {
    match agent {
        "claude" => claude_command(entry),
        _ => None,
    }
}

fn echo_text(_agent: &str, text: &str) -> String {
    normalize(text)
}

fn entry_timestamp(entry: &Map<String, Value>) -> Option<i64> {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_iso_date)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EchoFilter {
    Any,
    None,
    Exact(usize),
}

impl EchoFilter {
    fn matches(self, offset: usize) -> bool {
        match self {
            Self::Any => true,
            Self::None => false,
            Self::Exact(target) => offset == target,
        }
    }
}

fn is_claude_local_command_output(content: &str) -> bool {
    let trimmed = content.trim();
    for tag in ["stdout", "stderr"] {
        let open = format!("<local-command-{tag}>");
        let close = format!("</local-command-{tag}>");
        if let Some(rest) = trimmed.strip_prefix(&open)
            && let Some(inner) = rest.strip_suffix(&close)
            && !inner.is_empty()
        {
            return true;
        }
    }
    false
}

fn claude_output_echoes(records: &[CommandTranscriptRecord]) -> HashMap<usize, usize> {
    let mut by_id: HashMap<&str, Option<usize>> = HashMap::new();
    for (idx, record) in records.iter().enumerate() {
        if let Some(id) = record.entry.get("uuid").and_then(Value::as_str) {
            if by_id.contains_key(id) {
                by_id.insert(id, None);
            } else {
                by_id.insert(id, Some(idx));
            }
        }
    }

    let mut pending: Vec<usize> = Vec::new();
    let mut outputs: HashMap<usize, usize> = HashMap::new();
    let mut completed: HashSet<usize> = HashSet::new();

    for record in records {
        let entry = &record.entry;
        let offset = record.offset;
        if claude_command(entry).is_some() {
            pending.push(offset);
            continue;
        }
        let is_local = entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("local_command");
        let is_output = is_local
            && entry
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(is_claude_local_command_output);
        if !is_output {
            let is_user = entry.get("type").and_then(Value::as_str) == Some("user")
                && !is_truthy(entry.get("isMeta"));
            if is_user || is_local {
                pending.clear();
            }
            continue;
        }

        let mut echo: Option<usize> = None;
        match entry.get("parentUuid") {
            None | Some(Value::Null) => {
                if !pending.is_empty() {
                    echo = Some(pending.remove(0));
                }
            }
            Some(mut parent) => {
                let mut seen: HashSet<&str> = HashSet::new();
                while let Some(parent_str) = parent.as_str() {
                    if !seen.insert(parent_str) {
                        break;
                    }
                    let Some(Some(ancestor_idx)) = by_id.get(parent_str) else {
                        break;
                    };
                    let ancestor = &records[*ancestor_idx];
                    if ancestor.offset >= offset {
                        break;
                    }
                    if claude_command(&ancestor.entry).is_some() {
                        echo = Some(ancestor.offset);
                        break;
                    }
                    match ancestor.entry.get("parentUuid") {
                        Some(next_parent) => parent = next_parent,
                        None => break,
                    }
                }
                if let Some(echo_offset) = echo
                    && let Some(pos) = pending.iter().position(|&o| o == echo_offset)
                {
                    pending.remove(pos);
                }
            }
        }

        if let Some(echo_offset) = echo
            && completed.insert(echo_offset)
        {
            outputs.insert(offset, echo_offset);
        }
    }

    outputs
}

fn transcript_evidence(
    sent: &CommandSend,
    records: &[CommandTranscriptRecord],
    until: i64,
    used: &HashSet<usize>,
    echo_filter: EchoFilter,
    outputs: Option<&HashMap<usize, usize>>,
) -> Option<TranscriptEvidence> {
    let invocation = sent.invocations.first();

    let normalized_sent = normalize(&sent.text);
    let own_echo: Option<usize> = if sent.agent == "claude" {
        let matching: Vec<usize> = records
            .iter()
            .filter(|r| {
                echo_filter.matches(r.offset)
                    && entry_timestamp(&r.entry).is_some_and(|time| time > sent.at && time < until)
                    && claude_command(&r.entry).as_deref() == Some(normalized_sent.as_str())
            })
            .map(|r| r.offset)
            .collect();
        if matching.len() == 1 {
            Some(matching[0])
        } else {
            None
        }
    } else {
        None
    };

    let owned_outputs;
    let output_echoes: &HashMap<usize, usize> = match outputs {
        Some(map) => map,
        None => {
            owned_outputs = if sent.agent == "claude" {
                claude_output_echoes(records)
            } else {
                HashMap::new()
            };
            &owned_outputs
        }
    };

    for record in records {
        let offset = record.offset;
        let entry = &record.entry;
        let Some(time) = entry_timestamp(entry) else {
            continue;
        };
        if time <= sent.at || time >= until {
            continue;
        }
        let evidence = TranscriptEvidence { offset, at: time };
        let entry_type = entry.get("type").and_then(Value::as_str);

        if sent.agent == "claude" {
            if claude_compact_re().is_some_and(|re| re.is_match(&normalized_sent)) {
                let trigger = entry
                    .get("compactMetadata")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("trigger"))
                    .and_then(Value::as_str);
                if entry_type == Some("system")
                    && entry.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
                    && trigger != Some("auto")
                    && !used.contains(&offset)
                {
                    return Some(evidence);
                }
                continue;
            }
            let local = entry_type == Some("system")
                && entry.get("subtype").and_then(Value::as_str) == Some("local_command");
            let is_user = entry_type == Some("user") && !is_truthy(entry.get("isMeta"));
            if is_user || local {
                let content = if local {
                    entry.get("content").and_then(Value::as_str)
                } else {
                    entry
                        .get("message")
                        .and_then(Value::as_object)
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                };
                let Some(content) = content else {
                    continue;
                };
                if local
                    && let Some(own) = own_echo
                    && !used.contains(&offset)
                    && output_echoes.get(&offset) == Some(&own)
                {
                    return Some(evidence);
                }
                if !local
                    && claude_command(entry).is_none()
                    && !used.contains(&offset)
                    && normalize(content) == normalized_sent
                {
                    return Some(evidence);
                }
            }
            continue;
        }

        let Some(inv) = invocation else {
            continue;
        };
        let name = inv.name.to_lowercase();
        let argument = inv.argument.split_whitespace().next().unwrap_or("");
        if used.contains(&offset) {
            continue;
        }
        if matches!(sent.agent.as_str(), "pi" | "omp")
            && entry_type.is_some_and(|t| PI_EVIDENCE_TYPES.contains(&t))
        {
            if entry_type == Some("model_change")
                && matches!(name.as_str(), "model" | "models" | "switch")
                && !argument.is_empty()
            {
                let model = entry
                    .get("model")
                    .and_then(Value::as_str)
                    .or_else(|| entry.get("modelId").and_then(Value::as_str));
                let provider = entry.get("provider").and_then(Value::as_str);
                let qualified = match (provider, model) {
                    (Some(p), Some(m)) => Some(format!("{p}/{m}")),
                    (Some(p), None) => Some(format!("{p}/undefined")),
                    (None, Some(m)) => Some(m.to_string()),
                    (None, None) => None,
                };
                let short_model = model.map(|m| match m.find('/') {
                    Some(idx) => &m[idx + 1..],
                    None => m,
                });
                if model == Some(argument)
                    || qualified.as_deref() == Some(argument)
                    || short_model == Some(argument)
                {
                    return Some(evidence);
                }
            }
            if entry_type == Some("thinking_level_change")
                && matches!(name.as_str(), "thinking" | "effort" | "efforts")
                && entry.get("thinkingLevel").and_then(Value::as_str) == Some(argument)
            {
                return Some(evidence);
            }
            if sent.agent == "omp"
                && entry_type == Some("compaction")
                && entry.get("method").and_then(Value::as_str) == Some("handoff")
                && name == "handoff"
            {
                return Some(evidence);
            }
        }
    }

    None
}

fn screen_lines(screen: &str) -> Vec<String> {
    let stripped = strip_ansi(screen);
    stripped
        .split('\n')
        .map(|line| {
            line.strip_suffix('\r')
                .unwrap_or(line)
                .trim_end()
                .to_string()
        })
        .collect()
}

struct ReadAlike {
    lines: Vec<Vec<String>>,
    cut: bool,
}

fn read_alike(agent: &str, screens: &[&str]) -> ReadAlike {
    if agent == "claude" {
        let cut: Vec<String> = screens
            .iter()
            .map(|s| without_claude_side_panel(s))
            .collect();
        if cut
            .iter()
            .zip(screens.iter())
            .all(|(text, orig)| text.as_str() != *orig)
        {
            return ReadAlike {
                lines: cut.iter().map(|s| screen_lines(s)).collect(),
                cut: true,
            };
        }
    }
    ReadAlike {
        lines: screens.iter().map(|s| screen_lines(s)).collect(),
        cut: false,
    }
}

fn default_echo_of(line: &str, command: &str) -> bool {
    let cleaned = clean_line(line);
    let Some(caps) = default_echo_re().and_then(|re| re.captures(&cleaned)) else {
        return false;
    };
    let captured = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    normalize(captured) == normalize(command)
}

fn reader_echo_of(reader: &DialogReader, line: &str, command: &str) -> bool {
    reader
        .echo_of(line, command)
        .unwrap_or_else(|| default_echo_of(line, command))
}

fn without_chrome(lines: &[String], agent: &str, readers: &[DialogReader]) -> Option<Vec<String>> {
    let reader = readers.iter().find(|r| {
        r.kind == Some(DialogReaderKind::Result)
            && r.chrome_start.is_some()
            && r.matches_agent(agent)
    });
    let start = reader.and_then(|r| r.chrome_start(lines)).unwrap_or(-1);
    if start < -1 || (start >= 0 && (start as usize) > lines.len()) {
        return None;
    }
    if start == -1 {
        return Some(lines.to_vec());
    }
    let start_idx = start as usize;
    let has_echo_in_chrome = lines[start_idx..].iter().any(|line| {
        let cleaned = clean_line(line);
        let command = inline_command_token_re()
            .and_then(|re| re.find(&cleaned))
            .map(|m| m.as_str());
        let Some(command) = command else {
            return false;
        };
        readers.iter().any(|candidate| {
            candidate.matches_agent(agent) && reader_echo_of(candidate, line, command)
        })
    });
    if has_echo_in_chrome {
        return None;
    }
    Some(lines[..start_idx].to_vec())
}

/// Strip ANSI sequences and persistent bottom chrome for dialog-settling comparison.
pub fn dialog_settling_screen(screen: &str, agent: &str, readers: &[DialogReader]) -> String {
    let lines = screen_lines(screen);
    match without_chrome(&lines, agent, readers) {
        Some(trimmed) => trimmed.join("\n"),
        None => lines.join("\n"),
    }
}

fn anchor_end(snapshot: &[String], lines: &[String]) -> Option<usize> {
    let before: Vec<&str> = snapshot
        .iter()
        .map(String::as_str)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if before.is_empty() {
        return None;
    }
    let shown: Vec<(&str, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if line.trim().is_empty() {
                None
            } else {
                Some((line.as_str(), index))
            }
        })
        .collect();
    let mut best = before.len().min(3) - 1;
    let mut end: Option<usize> = None;
    for at in 0..shown.len() {
        let mut matched = 0usize;
        while matched < before.len()
            && matched <= at
            && before[before.len() - 1 - matched] == shown[at - matched].0
        {
            matched += 1;
        }
        if matched > best {
            best = matched;
            end = Some(shown[at].1);
        } else if matched == best {
            end = None;
        }
    }
    end
}

fn scrolled_anchor(snapshot: &[String], lines: &[String], shift: i64) -> Option<usize> {
    let mut last: isize = snapshot.len() as isize - 1;
    while last >= 0 && snapshot[last as usize].trim().is_empty() {
        last -= 1;
    }
    if shift < 0 || (last as i64) < shift {
        return None;
    }
    let shift_usize = usize::try_from(shift).ok()?;
    let last_usize = last as usize;
    if last_usize - shift_usize >= lines.len() {
        return None;
    }
    for index in shift_usize..=last_usize {
        if snapshot[index] != lines[index - shift_usize] {
            return None;
        }
    }
    Some(last_usize - shift_usize)
}

fn send_anchor(
    snapshot: &[String],
    lines: &[String],
    snapshot_top: Option<i64>,
    top: Option<i64>,
) -> Option<usize> {
    if let (Some(st), Some(t)) = (snapshot_top, top)
        && let Some(shift) = t.checked_sub(st)
        && let Some(anchor) = scrolled_anchor(snapshot, lines, shift)
    {
        return Some(anchor);
    }
    anchor_end(snapshot, lines)
}

fn block_below(
    full_lines: &[String],
    lines: &[String],
    echo: usize,
    reader: &DialogReader,
) -> String {
    let next = lines.iter().enumerate().position(|(index, line)| {
        if index <= echo {
            return false;
        }
        let cleaned = clean_line(line);
        let command = inline_command_token_re()
            .and_then(|re| re.find(&cleaned))
            .map(|m| m.as_str());
        command.is_some_and(|cmd| reader_echo_of(reader, line, cmd))
    });
    let end = match next {
        Some(idx) => (idx + 1).min(full_lines.len()),
        None => full_lines.len(),
    };
    if echo + 1 >= end {
        String::new()
    } else {
        full_lines[echo + 1..end].join("\n")
    }
}

struct RecognizedResult {
    text: String,
    catalog_changed: Option<bool>,
}

fn result_below(
    sent: &CommandSend,
    below: &str,
    reader: &DialogReader,
) -> Option<RecognizedResult> {
    let ctx = ReaderContext {
        agent: sent.agent.clone(),
        omo_ask: None,
        omo_trusted: false,
        omo_open: Vec::new(),
        sent: Some(sent.text.clone()),
        working: false,
    };
    let parsed = reader.parse(below, &ctx)?;
    let raw_result = parsed.result_text.as_deref()?;
    let block = strip_ansi(raw_result).replace("\r\n", "\n");
    if block.is_empty() {
        return None;
    }
    let idx = below.find(&block)?;
    if !below[..idx].trim().is_empty() {
        return None;
    }
    Some(RecognizedResult {
        text: block,
        catalog_changed: if parsed.catalog_changed == Some(true) {
            Some(true)
        } else {
            None
        },
    })
}

fn printed_past_earlier(
    sent: &CommandSend,
    same: &[&CommandSend],
    reader: &DialogReader,
    readers: &[DialogReader],
    sent_lines: &[String],
    same_lines: &[Vec<String>],
    alike_cut: bool,
) -> bool {
    let counted = |s: &CommandSend| s.counted_cut.is_none() || s.counted_cut == Some(alike_cut);
    let known_pair = same.iter().enumerate().rev().find(|(_, candidate)| {
        candidate.top.is_some()
            && counted(candidate)
            && candidate
                .result_echoes
                .as_ref()
                .and_then(|m| m.get(&reader.id))
                .and_then(|v| *v)
                .is_some()
            && candidate
                .result_echo_limit
                .as_ref()
                .and_then(|m| m.get(&reader.id))
                .and_then(|v| *v)
                .is_some()
    });
    let Some((known_idx, known)) = known_pair else {
        return false;
    };
    let Some(owed) = known
        .result_echo_limit
        .as_ref()
        .and_then(|m| m.get(&reader.id))
        .and_then(|v| *v)
    else {
        return false;
    };
    let (Some(known_top), Some(sent_top)) = (known.top, sent.top) else {
        return false;
    };
    let Some(before) = without_chrome(&same_lines[known_idx], &sent.agent, readers) else {
        return false;
    };
    let Some(lines) = without_chrome(sent_lines, &sent.agent, readers) else {
        return false;
    };
    let mut last: isize = before.len() as isize - 1;
    while last >= 0 && before[last as usize].trim().is_empty() {
        last -= 1;
    }
    let end = known_top + (last as i64) - sent_top;
    let complete = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            (*index as i64) > end
                && reader_echo_of(reader, line, &sent.text)
                && result_below(
                    sent,
                    &block_below(sent_lines, &lines, *index, reader),
                    reader,
                )
                .is_some()
        })
        .count();
    complete >= owed
}

/// Reserve per-reader echo ordinals for a newly submitted command relative to
/// prior sends in the window.
pub fn reserve_result_echoes(
    sent: &mut CommandSend,
    previous: &[CommandSend],
    readers: &[DialogReader],
) -> IndexMap<String, Option<usize>> {
    let mut reservations: IndexMap<String, Option<usize>> = IndexMap::new();
    let normalized_sent = normalize(&sent.text);
    let same: Vec<&CommandSend> = previous
        .iter()
        .filter(|candidate| {
            candidate.agent == sent.agent
                && candidate.identity == sent.identity
                && normalize(&candidate.text) == normalized_sent
        })
        .collect();
    let prior = same.last().copied();
    let mut screen_refs: Vec<&str> = Vec::with_capacity(1 + same.len());
    screen_refs.push(&sent.screen);
    for candidate in &same {
        screen_refs.push(&candidate.screen);
    }
    let alike = read_alike(&sent.agent, &screen_refs);
    if prior.is_some() {
        sent.counted_cut = Some(alike.cut);
    }
    let counted = |s: &CommandSend| s.counted_cut.is_none() || s.counted_cut == Some(alike.cut);
    let sent_lines = &alike.lines[0];
    let same_lines = &alike.lines[1..];
    let lines = without_chrome(sent_lines, &sent.agent, readers);

    for reader in readers {
        let Some(ref lines_vec) = lines else {
            reservations.insert(reader.id.clone(), None);
            continue;
        };
        let Some(prior) = prior else {
            reservations.insert(reader.id.clone(), Some(1));
            continue;
        };
        let prior_ordinal = prior.result_echoes.as_ref().and_then(|m| m.get(&reader.id));
        let prior_limit = prior
            .result_echo_limit
            .as_ref()
            .and_then(|m| m.get(&reader.id));
        let past = || -> Option<usize> {
            if printed_past_earlier(
                sent, &same, reader, readers, sent_lines, same_lines, alike.cut,
            ) {
                Some(1)
            } else {
                None
            }
        };
        if matches!(prior_ordinal, Some(None)) || matches!(prior_limit, Some(None)) {
            reservations.insert(reader.id.clone(), past());
            continue;
        }
        if past() == Some(1) {
            reservations.insert(reader.id.clone(), Some(1));
            continue;
        }
        let prior_lines = &same_lines[same.len() - 1];
        let Some(before) = without_chrome(prior_lines, &sent.agent, readers) else {
            reservations.insert(reader.id.clone(), None);
            continue;
        };
        let anchor = send_anchor(&before, lines_vec, prior.top, sent.top);
        let Some(anchor) = anchor else {
            let val = if prior.outcome.as_ref().map(|o| o.state)
                == Some(CommandOutcomeState::ResultObserved)
            {
                Some(1)
            } else {
                past()
            };
            reservations.insert(reader.id.clone(), val);
            continue;
        };
        if !counted(prior) {
            reservations.insert(reader.id.clone(), past());
            continue;
        }
        let echoed = lines_vec[anchor + 1..]
            .iter()
            .filter(|line| reader_echo_of(reader, line, &sent.text))
            .count();
        let base = prior_limit
            .and_then(|v| *v)
            .or_else(|| prior_ordinal.and_then(|v| *v))
            .unwrap_or(1);
        reservations.insert(reader.id.clone(), Some(base.saturating_sub(echoed) + 1));
    }

    reservations
}

type ReservationKey = (String, String, String);

fn reservation_key(sent: &CommandSend) -> ReservationKey {
    (
        sent.agent.clone(),
        sent.identity.clone(),
        normalize(&sent.text),
    )
}

#[derive(Debug, Clone)]
struct TranscriptClaim {
    store: String,
    offset: usize,
    until: i64,
}

#[derive(Debug, Default, Clone)]
pub struct CommandReservations {
    sends: Vec<CommandSend>,
    transcript_claims: Vec<TranscriptClaim>,
    transcript_echoes: Vec<TranscriptClaim>,
    dropped: HashMap<ReservationKey, i64>,
    overflow_until: i64,
}

impl CommandReservations {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sends(&self) -> &[CommandSend] {
        &self.sends
    }

    pub fn sends_mut(&mut self) -> &mut [CommandSend] {
        &mut self.sends
    }

    pub fn get(&self, id: &str) -> Option<&CommandSend> {
        self.sends.iter().find(|s| s.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut CommandSend> {
        self.sends.iter_mut().find(|s| s.id == id)
    }

    pub fn prune(&mut self, now: i64) {
        let mut ambiguous_targets: Vec<(i64, ReservationKey)> = Vec::new();
        for expired in &self.sends {
            if expired.at + WINDOW_MS > now
                || expired.transcript_evidence.is_some()
                || expired.outcome.as_ref().map(|o| o.state)
                    == Some(CommandOutcomeState::ResultObserved)
            {
                continue;
            }
            ambiguous_targets.push((expired.at, reservation_key(expired)));
        }
        for pending in &mut self.sends {
            let key = reservation_key(pending);
            if ambiguous_targets
                .iter()
                .any(|(exp_at, exp_key)| pending.at > *exp_at && *exp_key == key)
            {
                pending.transcript_ambiguous = Some(true);
            }
        }
        self.sends.retain(|sent| sent.at + WINDOW_MS > now);
        self.transcript_claims.retain(|claim| claim.until > now);
        self.transcript_echoes.retain(|claim| claim.until > now);
        self.dropped.retain(|_, until| *until > now);
    }

    fn mark_ambiguous(sent: &mut CommandSend) {
        sent.transcript_ambiguous = Some(true);
        let cleared: IndexMap<String, Option<usize>> = sent
            .result_echoes
            .as_ref()
            .map(|m| m.keys().map(|id| (id.clone(), None)).collect())
            .unwrap_or_default();
        sent.result_echo_limit = Some(cleared);
    }

    pub fn close(&mut self, text: &str, at: i64) {
        let normalized_text = normalize(text);
        for sent in &mut self.sends {
            if sent.closed_at.is_none() {
                sent.closed_at = Some(at);
            }
            if normalized_text != normalize(&sent.text) && sent.transcript_closed_at.is_none() {
                sent.transcript_closed_at = Some(at);
            }
            sent.dialog_id = None;
        }
    }

    pub fn observe_transcript(
        &mut self,
        identity: &str,
        store: &str,
        records: &[CommandTranscriptRecord],
        through: Option<&str>,
    ) {
        let Some(through_id) = through else {
            return;
        };
        let Some(end) = self.sends.iter().position(|sent| sent.id == through_id) else {
            return;
        };
        let matching_indices: Vec<usize> = (0..=end)
            .filter(|&i| self.sends[i].identity == identity)
            .collect();
        let mut used: HashSet<usize> = self
            .transcript_claims
            .iter()
            .filter(|claim| claim.store == store)
            .map(|claim| claim.offset)
            .collect();
        let mut echoes: HashSet<usize> = self
            .transcript_echoes
            .iter()
            .filter(|claim| claim.store == store)
            .map(|claim| claim.offset)
            .collect();
        let outputs = claude_output_echoes(records);

        for &idx in &matching_indices {
            if self.sends[idx].transcript_ambiguous == Some(true)
                || self.sends[idx].transcript_evidence.is_some()
                || self.sends[idx]
                    .transcript_store
                    .as_deref()
                    .is_some_and(|s| s != store)
            {
                continue;
            }
            self.sends[idx].transcript_store = Some(store.to_string());
            let echoed = self.sends[idx].agent == "claude";

            if echoed {
                let sent_agent = self.sends[idx].agent.clone();
                let sent_at = self.sends[idx].at;
                let sent_echo = self.sends[idx].transcript_echo;
                let expected_echo_text = echo_text(&sent_agent, &self.sends[idx].text);

                let candidates: Vec<&CommandTranscriptRecord> = records
                    .iter()
                    .filter(|r| {
                        let time = entry_timestamp(&r.entry);
                        (!echoes.contains(&r.offset) || Some(r.offset) == sent_echo)
                            && time.is_some_and(|t| t > sent_at && t < sent_at + WINDOW_MS)
                            && command_echo(&sent_agent, &r.entry).as_deref()
                                == Some(expected_echo_text.as_str())
                    })
                    .collect();

                let pending: Vec<usize> = matching_indices
                    .iter()
                    .copied()
                    .filter(|&other_idx| {
                        let other = &self.sends[other_idx];
                        other.agent == sent_agent
                            && echo_text(&other.agent, &other.text) == expected_echo_text
                            && other.transcript_evidence.is_none()
                            && other.transcript_ambiguous != Some(true)
                            && (other_idx == idx || other.transcript_echo.is_none())
                            && (other.transcript_store.is_none()
                                || other.transcript_store.as_deref() == Some(store))
                            && candidates.iter().any(|r| {
                                entry_timestamp(&r.entry)
                                    .is_some_and(|t| t > other.at && t < other.at + WINDOW_MS)
                            })
                    })
                    .collect();

                if candidates.len() > pending.len() {
                    for other_idx in pending {
                        self.sends[other_idx].transcript_ambiguous = Some(true);
                    }
                    continue;
                }
                if candidates.len() < pending.len() {
                    continue;
                }
                if let Some(echo) = candidates.first()
                    && self.sends[idx].transcript_echo.is_none()
                {
                    if self.transcript_echoes.len() >= RESULT_RESERVATION_CAP {
                        self.sends[idx].transcript_ambiguous = Some(true);
                        continue;
                    }
                    self.sends[idx].transcript_echo = Some(echo.offset);
                    echoes.insert(echo.offset);
                    if let Some(ts) = entry_timestamp(&echo.entry) {
                        self.transcript_echoes.push(TranscriptClaim {
                            store: store.to_string(),
                            offset: echo.offset,
                            until: ts + WINDOW_MS,
                        });
                    }
                }
            }

            let echo_filter = if echoed {
                match self.sends[idx].transcript_echo {
                    Some(off) => EchoFilter::Exact(off),
                    None => EchoFilter::None,
                }
            } else {
                EchoFilter::Any
            };

            let evidence = transcript_evidence(
                &self.sends[idx],
                records,
                self.sends[idx].at + WINDOW_MS,
                &used,
                echo_filter,
                Some(&outputs),
            );
            let Some(evidence) = evidence else {
                continue;
            };
            if self.transcript_claims.len() >= RESULT_RESERVATION_CAP {
                self.sends[idx].transcript_ambiguous = Some(true);
                continue;
            }
            used.insert(evidence.offset);
            self.transcript_claims.push(TranscriptClaim {
                store: store.to_string(),
                offset: evidence.offset,
                until: evidence.at + WINDOW_MS,
            });
            self.sends[idx].transcript_evidence = Some(evidence);
        }
    }

    pub fn add(&mut self, mut sent: CommandSend, readers: &[DialogReader]) {
        self.prune(sent.at);
        let key = reservation_key(&sent);
        let echoes = reserve_result_echoes(&mut sent, &self.sends, readers);
        sent.result_echo_limit = Some(echoes.clone());
        sent.result_echoes = Some(echoes);

        for prior in &mut self.sends {
            if reservation_key(prior) != key {
                continue;
            }
            let base = prior
                .result_echo_limit
                .as_ref()
                .or(prior.result_echoes.as_ref());
            let updated: IndexMap<String, Option<usize>> = base
                .map(|m| {
                    m.iter()
                        .map(|(id, count)| (id.clone(), count.map(|c| c + 1)))
                        .collect()
                })
                .unwrap_or_default();
            prior.result_echo_limit = Some(updated);
        }

        if self.overflow_until > sent.at || self.dropped.get(&key).copied().unwrap_or(0) > sent.at {
            Self::mark_ambiguous(&mut sent);
        }

        self.sends.push(sent);
        if self.sends.len() <= RESULT_RESERVATION_CAP {
            return;
        }
        let dropped = self.sends.remove(0);
        let dropped_key = reservation_key(&dropped);
        let prev_until = self.dropped.get(&dropped_key).copied().unwrap_or(0);
        let until = (dropped.at + WINDOW_MS).max(prev_until);
        if self.dropped.len() >= RESULT_RESERVATION_CAP && !self.dropped.contains_key(&dropped_key)
        {
            let max_dropped = self.dropped.values().copied().max().unwrap_or(0);
            self.overflow_until = self.overflow_until.max(until).max(max_dropped);
            self.dropped.clear();
            for pending in &mut self.sends {
                Self::mark_ambiguous(pending);
            }
        } else {
            self.dropped.insert(dropped_key.clone(), until);
            for pending in &mut self.sends {
                if reservation_key(pending) == dropped_key {
                    Self::mark_ambiguous(pending);
                }
            }
        }
    }
}

fn owned_command_screen(
    sent: &CommandSend,
    screen: &str,
    reader: &DialogReader,
    readers: &[DialogReader],
    top: Option<i64>,
) -> Option<String> {
    let alike = read_alike(&sent.agent, &[screen, &sent.screen]);
    if sent.counted_cut.is_some_and(|cut| cut != alike.cut) {
        return None;
    }
    let full_lines = &alike.lines[0];
    let sent_lines = &alike.lines[1];
    let lines = without_chrome(full_lines, &sent.agent, readers)?;
    let before = without_chrome(sent_lines, &sent.agent, readers)?;
    let anchor = send_anchor(&before, &lines, sent.top, top)?;
    let ordinal = sent.result_echoes.as_ref().and_then(|m| m.get(&reader.id));
    let reserved = sent
        .result_echo_limit
        .as_ref()
        .and_then(|m| m.get(&reader.id));
    if matches!(ordinal, Some(None)) || matches!(reserved, Some(None)) {
        return None;
    }
    let ord = ordinal.and_then(|v| *v).unwrap_or(1);
    let lim = reserved.and_then(|v| *v).unwrap_or(ord);
    let echoes: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            if index > anchor && reader_echo_of(reader, line, &sent.text) {
                Some(index)
            } else {
                None
            }
        })
        .collect();
    if echoes.len() > lim {
        return None;
    }
    let echo = *echoes.get(ord.checked_sub(1)?)?;
    Some(block_below(full_lines, &lines, echo, reader))
}

/// Check whether a parsed TUI dialog belongs to the given command send.
pub fn owns_command_dialog(
    sent: &CommandSend,
    prompt: &ParsedPrompt,
    screen: &str,
    reader: &DialogReader,
    readers: &[DialogReader],
) -> bool {
    if matches!(prompt.prompt.kind, PromptKind::Approval | PromptKind::Plan)
        || reader.id == "claude-confirm"
    {
        return false;
    }
    if let Some(dialog) = sent.form.as_ref().and_then(|f| f.dialog.as_deref()) {
        return dialog == reader.id;
    }
    let Some(below) = owned_command_screen(sent, screen, reader, readers, None) else {
        return false;
    };
    let ctx = ReaderContext {
        agent: sent.agent.clone(),
        omo_ask: None,
        omo_trusted: false,
        omo_open: Vec::new(),
        sent: Some(sent.text.clone()),
        working: false,
    };
    reader
        .parse(&below, &ctx)
        .is_some_and(|parsed| parsed.prompt.id == prompt.prompt.id)
}

fn recognized_result(
    sent: &CommandSend,
    screen: &str,
    readers: &[DialogReader],
    top: Option<i64>,
) -> Option<RecognizedResult> {
    for reader in readers {
        if reader.kind != Some(DialogReaderKind::Result)
            || !reader.matches_agent(&sent.agent)
            || sent
                .form
                .as_ref()
                .and_then(|f| f.dialog.as_deref())
                .is_some_and(|d| d != reader.id)
        {
            continue;
        }
        let Some(below) = owned_command_screen(sent, screen, reader, readers, top) else {
            continue;
        };
        if let Some(result) = result_below(sent, &below, reader) {
            return Some(result);
        }
    }
    None
}

/// Compute the current `CommandOutcome` for a command send given an observation.
pub fn command_outcome(
    pane_id: &str,
    sent: &CommandSend,
    observation: &OutcomeObservation,
) -> CommandOutcome {
    let now = observation.now;
    let mut until = sent.at.saturating_add(WINDOW_MS);
    if let Some(closed_at) = sent.closed_at {
        until = until.min(closed_at);
    }
    if let Some(next_at) = observation.next_at {
        until = until.min(next_at);
    }

    let previous = sent.outcome.as_ref();
    let mut state =
        if sent.form.as_ref().map(|f| f.interaction) == Some(CommandInteraction::Terminal) {
            CommandOutcomeState::TerminalRequired
        } else {
            CommandOutcomeState::Accepted
        };
    let mut evidence = previous.map(|p| p.evidence.clone()).unwrap_or_default();
    let mut catalog_changed = previous.and_then(|p| p.catalog_changed);
    let mut result_text = previous.and_then(|p| p.result_text.clone());

    if previous.map(|p| p.state) == Some(CommandOutcomeState::ResultObserved) {
        state = CommandOutcomeState::ResultObserved;
    } else if state != CommandOutcomeState::TerminalRequired {
        let owned_records;
        let records: &[CommandTranscriptRecord] = match observation.transcript.as_ref() {
            Some(TranscriptInput::Text(text)) => {
                owned_records = command_transcript_records(text, 0);
                &owned_records
            }
            Some(TranscriptInput::Records(recs)) => recs,
            None => &[],
        };
        let empty_used = HashSet::new();
        let recorded = observation.transcript_at.or_else(|| {
            transcript_evidence(sent, records, until, &empty_used, EchoFilter::Any, None)
                .map(|ev| ev.at)
        });
        let valid_external = observation.evidence.as_ref().filter(|ext| {
            let limit = if ext.named == Some(true) {
                sent.at.saturating_add(WINDOW_MS)
            } else {
                until
            };
            ext.at > sent.at && ext.at < limit
        });
        let result = if now < sent.at.saturating_add(WINDOW_MS) {
            let screen_for_result = observation
                .result_screen
                .as_deref()
                .or(observation.screen.as_deref())
                .unwrap_or("");
            recognized_result(
                sent,
                screen_for_result,
                &observation.readers,
                observation.top,
            )
        } else {
            None
        };

        if recorded.is_some() || valid_external.is_some() || result.is_some() {
            state = CommandOutcomeState::ResultObserved;
            let kind = if recorded.is_some() {
                CommandEvidenceKind::Transcript
            } else if let Some(ext) = valid_external {
                ext.kind.into()
            } else {
                CommandEvidenceKind::RecognizedResult
            };
            let at_ms = recorded
                .or_else(|| valid_external.map(|e| e.at))
                .unwrap_or(now);
            evidence = vec![CommandOutcomeEvidence {
                kind,
                at: format_iso_date(at_ms),
            }];
            catalog_changed = valid_external
                .and_then(|e| e.catalog_changed)
                .or_else(|| result.as_ref().and_then(|r| r.catalog_changed));
            result_text = if recorded.is_none() && valid_external.is_none() {
                result.map(|r| utf16_slice_prefix(&r.text, 2000))
            } else {
                None
            };
        } else if sent.form.as_ref().map(|f| f.interaction) == Some(CommandInteraction::Dialog)
            && previous.map(|p| p.state) == Some(CommandOutcomeState::TerminalRequired)
        {
            state = CommandOutcomeState::TerminalRequired;
        } else if observation.next_at.is_some() || now >= until {
            state = CommandOutcomeState::Unknown;
        } else if let Some(dialog) = observation.dialog.as_ref()
            && sent
                .form
                .as_ref()
                .and_then(|f| f.dialog.as_deref())
                .is_none_or(|d| d == dialog.reader)
        {
            state = CommandOutcomeState::InteractionRequired;
        } else if sent.form.as_ref().map(|f| f.interaction) == Some(CommandInteraction::Dialog)
            && sent.dialog_observed != Some(true)
            && observation.dialog.is_none()
            && let Some(settled_since) = observation.settled_since
            && settled_since >= sent.at
            && now - settled_since >= 2000
        {
            state = CommandOutcomeState::TerminalRequired;
        } else if let Some(waiting_since) = observation.waiting_since
            && now - waiting_since >= 2000
        {
            state = CommandOutcomeState::TerminalRequired;
        }
    }

    let raw_preview = if !sent.screen.is_empty()
        && now < until
        && let Some(screen) = observation.screen.as_deref()
        && screen != sent.screen
    {
        Some(utf16_slice_suffix(&strip_ansi(screen), 2000))
    } else {
        None
    };

    let changed = match previous {
        None => true,
        Some(prev) => {
            prev.state != state
                || prev.preview != raw_preview
                || prev.catalog_changed != catalog_changed
        }
    };

    let updated_at = if changed {
        format_iso_date(now)
    } else if let Some(prev) = previous {
        prev.updated_at.clone()
    } else {
        format_iso_date(now)
    };

    CommandOutcome {
        id: sent.id.clone(),
        pane_id: pane_id.to_string(),
        text: sent.text.clone(),
        state,
        evidence,
        preview: raw_preview.filter(|p| !p.is_empty()),
        result_text: result_text.filter(|r| !r.is_empty()),
        catalog_changed: catalog_changed.filter(|&c| c),
        note: sent.note.as_ref().filter(|n| !n.is_empty()).cloned(),
        unattached_skills: sent.unattached.as_ref().filter(|u| !u.is_empty()).cloned(),
        created_at: format_iso_date(sent.at),
        updated_at,
    }
}
