//! Codex JSONL rollout transcript parser and output helpers.
//!
//! Port of `ovis/server/codex.ts` lines 1–374.

use std::collections::HashMap;
use std::sync::OnceLock;

use indexmap::IndexMap;
use js_blank::{is_js_blank, js_trim, js_trim_end};
use ovis_agent_rules::skill_activity::{
    SkillStatus, codex_read_call, codex_read_skills, selected_skill,
};
use ovis_agent_rules::tool_output::{ToolPart as RuleToolPart, trim_output as trim_rule_output};
use ovis_claude_transcript::stubs::{
    ConversationPart, ConversationTurn, TextPhase, ToolImage, ToolPart, ToolState, TurnRole,
    utf16_slice_prefix,
};
use ovis_claude_transcript::transcript_records::TranscriptParser;
use ovis_conversation_and_ledgers::codex_images::{
    codex_image_parts, codex_output_pictures, parse_codex_tool_image_ref,
};
use ovis_conversation_and_ledgers::datetime::parse_iso_date_ms;
use regex::Regex;
use serde_json::{Map, Value};

use crate::patch::{patch_files, patch_text};

fn as_object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn as_str(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn is_js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn agents_instructions_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)^# AGENTS\.md instructions(?: for [^\r\n]+)?\r?\n\s*<INSTRUCTIONS>.*</INSTRUCTIONS>(?:\s*<environment_context>.*</environment_context>)?$").ok()
    })
    .as_ref()
}

fn image_envelope_open_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^<image name=\[Image #\d+\](?: path="[^"\r\n]+")?>$"#).ok())
        .as_ref()
}

fn question_reply_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?s)^<send_user_message_question_reply>\s*(.*?)\s*</send_user_message_question_reply>$",
        )
        .ok()
    })
    .as_ref()
}

fn context_only(text: &str) -> bool {
    let value = js_trim(text);
    if agents_instructions_regex().is_some_and(|re| re.is_match(value)) {
        return true;
    }
    for tag in [
        "environment_context",
        "permissions instructions",
        "turn_aborted",
        "subagent_notification",
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if value.starts_with(&open)
            && value.ends_with(&close)
            && value.len() >= open.len() + close.len()
        {
            return true;
        }
    }
    false
}

/// Extracts answers from a `<send_user_message_question_reply>` JSON payload.
pub(crate) fn question_reply(text: &str) -> Option<String> {
    let caps = question_reply_regex()?.captures(js_trim(text))?;
    let body = caps.get(1)?.as_str();
    let Value::Array(items) = serde_json::from_str::<Value>(body).ok()? else {
        return None;
    };
    let answers: Vec<String> = items
        .iter()
        .filter_map(|item| {
            let answer = js_trim(as_str(item.as_object().and_then(|o| o.get("answer"))));
            (!answer.is_empty()).then(|| answer.to_string())
        })
        .collect();
    (!answers.is_empty()).then(|| answers.join("\n"))
}

fn question_titles(args: &Map<String, Value>) -> Vec<String> {
    let Some(Value::Array(questions)) = args.get("questions") else {
        return Vec::new();
    };
    questions
        .iter()
        .filter_map(|q| {
            let obj = q.as_object()?;
            let title = as_str(obj.get("title"));
            if !title.is_empty() {
                return Some(title.to_string());
            }
            let question = as_str(obj.get("question"));
            (!question.is_empty()).then(|| question.to_string())
        })
        .collect()
}

/// Extracts concatenated text from a Codex content or tool output value.
///
/// Mirrors `codexOutputText` in `ovis/server/codex.ts`.
#[must_use]
pub fn codex_output_text(value: &Value) -> String {
    content_text(value, false)
}

pub(crate) fn content_text(value: &Value, user: bool) -> String {
    match value {
        Value::String(s) => {
            if user && context_only(s) {
                String::new()
            } else {
                s.clone()
            }
        }
        Value::Array(arr) => {
            let mut out = Vec::new();
            for (index, raw) in arr.iter().enumerate() {
                let Some(part) = raw.as_object() else {
                    continue;
                };
                let prev_type = index
                    .checked_sub(1)
                    .and_then(|i| arr.get(i))
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let next_type = arr
                    .get(index + 1)
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let part_type = as_str(part.get("type"));
                let text = as_str(part.get("text"));
                let image_envelope = user
                    && part_type == "input_text"
                    && ((image_envelope_open_regex().is_some_and(|re| re.is_match(text))
                        && matches!(next_type, "input_image" | "local_image"))
                        || (text == "</image>"
                            && matches!(prev_type, "input_image" | "local_image")));
                if image_envelope {
                    continue;
                }
                if matches!(
                    part_type,
                    "input_text" | "output_text" | "text" | "summary_text"
                ) && let Some(text_str) = part.get("text").and_then(Value::as_str)
                    && !(user && context_only(text_str))
                {
                    out.push(text_str);
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

fn entries(text: &str) -> Vec<Map<String, Value>> {
    text.split('\n')
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|v| as_object(&v))
        .collect()
}

#[derive(Debug, Clone)]
struct CitationLine {
    index: usize,
    quote_depth: usize,
    indent: usize,
    list_indent: Option<usize>,
    blank: bool,
}

#[derive(Debug, Clone)]
enum CitationToken {
    Line(CitationLine),
    Fence {
        index: usize,
        marker: String,
        info: String,
        line: CitationLine,
    },
    Ticks {
        index: usize,
        size: usize,
    },
    Citation {
        index: usize,
    },
}

impl CitationToken {
    const fn index(&self) -> usize {
        match self {
            Self::Line(line) => line.index,
            Self::Fence { index, .. } | Self::Ticks { index, .. } | Self::Citation { index } => {
                *index
            }
        }
    }
}

fn list_marker_len(content: &str) -> Option<usize> {
    let bytes = content.as_bytes();
    let first = *bytes.first()?;
    let after_marker = if matches!(first, b'-' | b'+' | b'*') {
        1
    } else if first.is_ascii_digit() {
        let mut i = 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if matches!(bytes.get(i), Some(b'.' | b')')) {
            i + 1
        } else {
            return None;
        }
    } else {
        return None;
    };
    let mut ws = after_marker;
    while matches!(bytes.get(ws), Some(b' ' | b'\t')) {
        ws += 1;
    }
    (ws > after_marker).then_some(ws)
}

fn fence_marker(body: &str) -> Option<&str> {
    let bytes = body.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let mut len = 1;
    while bytes.get(len) == Some(&first) {
        len += 1;
    }
    (len >= 3).then_some(&body[..len])
}

/// Strips `<oai-mem-citation>...</oai-mem-citation>` tags outside Markdown code spans and fenced code blocks.
///
/// Mirrors `withoutMemoryCitations` in `ovis/server/codex.ts`.
#[must_use]
pub fn without_memory_citations(text: &str) -> String {
    const OPENING: &str = "<oai-mem-citation>";
    const CLOSING: &str = "</oai-mem-citation>";
    if !text.contains(OPENING) {
        return js_trim_end(text).to_string();
    }

    let mut tokens: Vec<CitationToken> = Vec::new();
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    loop {
        let line_start = pos;
        while pos < bytes.len() && bytes[pos] != b'\r' && bytes[pos] != b'\n' {
            pos += 1;
        }
        let source = &text[line_start..pos];

        // Match sticky `/[ \t]*>[ \t]?/y` repeatedly.
        let mut offset = 0usize;
        let mut quote_depth = 0usize;
        let src_bytes = source.as_bytes();
        loop {
            let mut probe = offset;
            while matches!(src_bytes.get(probe), Some(b' ' | b'\t')) {
                probe += 1;
            }
            if src_bytes.get(probe) == Some(&b'>') {
                probe += 1;
                if matches!(src_bytes.get(probe), Some(b' ' | b'\t')) {
                    probe += 1;
                }
                offset = probe;
                quote_depth += 1;
            } else {
                break;
            }
        }

        let mut indent = 0usize;
        while matches!(src_bytes.get(offset + indent), Some(b' ' | b'\t')) {
            indent += 1;
        }
        let content = &source[offset + indent..];
        let list_len = list_marker_len(content);
        let line = CitationLine {
            index: line_start,
            quote_depth,
            indent,
            list_indent: list_len.map(|l| indent + l),
            blank: is_js_blank(content),
        };
        tokens.push(CitationToken::Line(line.clone()));

        let body = &content[list_len.unwrap_or(0)..];
        if let Some(marker) = fence_marker(body) {
            let info = &body[marker.len()..];
            if !marker.starts_with('`') || !info.contains('`') {
                tokens.push(CitationToken::Fence {
                    index: line_start + offset + indent + list_len.unwrap_or(0),
                    marker: marker.to_string(),
                    info: info.to_string(),
                    line,
                });
            }
        }

        // Scan `/\`+|<oai-mem-citation>/g` within `source`.
        let mut scan = 0usize;
        while scan < src_bytes.len() {
            if src_bytes[scan] == b'`' {
                let start = scan;
                while scan < src_bytes.len() && src_bytes[scan] == b'`' {
                    scan += 1;
                }
                tokens.push(CitationToken::Ticks {
                    index: line_start + start,
                    size: scan - start,
                });
            } else if src_bytes[scan..].starts_with(OPENING.as_bytes()) {
                tokens.push(CitationToken::Citation {
                    index: line_start + scan,
                });
                scan += OPENING.len();
            } else {
                scan += 1;
            }
        }

        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'\r' {
            pos += 1;
            if pos < bytes.len() && bytes[pos] == b'\n' {
                pos += 1;
            }
        } else if bytes[pos] == b'\n' {
            pos += 1;
        }
    }

    let mut closes: HashMap<usize, usize> = HashMap::new();
    let mut pairs: Vec<Option<usize>> = vec![None; tokens.len()];
    for i in (0..tokens.len()).rev() {
        match &tokens[i] {
            CitationToken::Ticks { index, size } => {
                let mut backslashes = 0usize;
                let mut at = *index;
                while at > 0 && bytes[at - 1] == b'\\' {
                    backslashes += 1;
                    at -= 1;
                }
                let length = size.saturating_sub(backslashes % 2);
                pairs[i] = if length > 0 {
                    closes.get(&length).copied()
                } else {
                    None
                };
                closes.insert(*size, i);
            }
            CitationToken::Line(_) => {
                closes.clear();
            }
            CitationToken::Fence { .. } | CitationToken::Citation { .. } => {}
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    let mut list_indents: Vec<usize> = Vec::new();
    let mut quote_depth = 0usize;
    let mut kept = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            CitationToken::Line(line) => {
                if line.quote_depth != quote_depth {
                    list_indents.clear();
                    quote_depth = line.quote_depth;
                }
                if !line.blank {
                    while list_indents.last().is_some_and(|&top| top > line.indent) {
                        list_indents.pop();
                    }
                    if let Some(li) = line.list_indent {
                        list_indents.push(li);
                    }
                }
            }
            CitationToken::Fence { marker, line, .. } => {
                let within = line
                    .list_indent
                    .or_else(|| list_indents.last().copied())
                    .unwrap_or(0);
                let indent: isize = if line.list_indent.is_none() {
                    line.indent as isize - within as isize
                } else {
                    0
                };
                if (0..=3).contains(&indent) {
                    let fence_quote = line.quote_depth;
                    let fence_char = marker.as_bytes().first().copied();
                    let fence_len = marker.len();
                    i += 1;
                    while i < tokens.len() {
                        match &tokens[i] {
                            CitationToken::Line(end_line)
                                if end_line.quote_depth < fence_quote
                                    || (within > 0
                                        && end_line.quote_depth == fence_quote
                                        && !end_line.blank
                                        && end_line.indent < within) =>
                            {
                                i -= 1;
                                break;
                            }
                            CitationToken::Fence {
                                marker: end_marker,
                                info: end_info,
                                line: end_line,
                                ..
                            } if end_line.quote_depth == fence_quote
                                && end_marker.as_bytes().first().copied() == fence_char
                                && end_marker.len() >= fence_len
                                && end_info.bytes().all(|b| b == b' ' || b == b'\t') =>
                            {
                                while i + 1 < tokens.len()
                                    && !matches!(tokens[i + 1], CitationToken::Line(_))
                                {
                                    i += 1;
                                }
                                break;
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                }
            }
            CitationToken::Ticks { .. } => {
                if let Some(pair) = pairs[i] {
                    i = pair;
                }
            }
            CitationToken::Citation { index } => {
                let idx = *index;
                if let Some(slice) = text.get(kept..idx) {
                    parts.push(slice);
                }
                let search_from = idx + OPENING.len();
                kept = match text[search_from..].find(CLOSING) {
                    Some(rel) => search_from + rel + CLOSING.len(),
                    None => text.len(),
                };
                while i + 1 < tokens.len() && tokens[i + 1].index() < kept {
                    i += 1;
                }
            }
        }
        i += 1;
    }
    if let Some(tail) = text.get(kept..) {
        parts.push(tail);
    }
    let joined = parts.concat();
    js_trim_end(&joined).to_string()
}

fn script_completed_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Script completed\b").ok())
        .as_ref()
}

fn script_failed_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Script failed\b").ok())
        .as_ref()
}

fn exit_code_line_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^(?:Process exited with code|Exit code:) (\d+)\r?$").ok())
        .as_ref()
}

fn exit_code_json_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""exit_code":\s*(\d+)"#).ok())
        .as_ref()
}

/// Whether a Codex tool output indicates that the call failed.
///
/// Mirrors `codexCallFailed` in `ovis/server/codex.ts`.
#[must_use]
pub fn codex_call_failed(output: &str) -> bool {
    let head = utf16_slice_prefix(output, 2000);
    if script_completed_regex().is_some_and(|re| re.is_match(head)) {
        return false;
    }
    if script_failed_regex().is_some_and(|re| re.is_match(head))
        || head.contains("apply_patch verification failed")
    {
        return true;
    }
    let code = exit_code_line_regex()
        .and_then(|re| re.captures(head))
        .or_else(|| exit_code_json_regex().and_then(|re| re.captures(head)))
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str());
    code.is_some_and(|c| c != "0")
}

#[derive(Debug, Clone)]
struct MessageRecord {
    role: TurnRole,
    text: String,
    source: &'static str,
    ts: String,
    paired: bool,
    turn_idx: usize,
    part_idx: usize,
}

/// Mutable state for streaming Codex JSONL rollout parsing.
#[derive(Debug, Clone, Default)]
pub struct CodexParseState {
    turns: Vec<ConversationTurn>,
    tools: HashMap<String, (usize, usize)>,
    messages: Vec<MessageRecord>,
    started_at: Option<String>,
    skill_events: IndexMap<String, ()>,
    active_turn_id: Option<String>,
}

impl CodexParseState {
    /// Creates a fresh empty parse state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Streaming parser for native Codex JSONL rollouts.
///
/// Implements [`TranscriptParser`] and mirrors `createCodexTranscriptParser` in `ovis/server/codex.ts`.
#[derive(Debug, Clone, Default)]
pub struct CodexTranscriptParser {
    state: CodexParseState,
}

impl CodexTranscriptParser {
    /// Creates a new parser with empty state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a new parser initialized from an existing [`CodexParseState`].
    #[must_use]
    pub const fn with_state(state: CodexParseState) -> Self {
        Self { state }
    }

    /// Returns a reference to the internal parse state.
    #[must_use]
    pub const fn state(&self) -> &CodexParseState {
        &self.state
    }

    fn assistant_turn_idx(&mut self, ts: &str) -> usize {
        let needs_new = self
            .state
            .turns
            .last()
            .is_none_or(|t| t.role != TurnRole::Assistant);
        if needs_new {
            let turn_ts = self
                .state
                .started_at
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| (!ts.is_empty()).then_some(ts))
                .map(ToString::to_string);
            self.state.turns.push(ConversationTurn {
                role: TurnRole::Assistant,
                ts: turn_ts,
                end_ts: None,
                parts: Vec::new(),
            });
        }
        let idx = self.state.turns.len() - 1;
        if !ts.is_empty() {
            self.state.turns[idx].end_ts = Some(ts.to_string());
        }
        idx
    }

    fn push_message(
        &mut self,
        role: TurnRole,
        text: &str,
        source: &'static str,
        ts: &str,
        phase: Option<TextPhase>,
        images: Vec<ConversationPart>,
    ) {
        let body = if role == TurnRole::User {
            question_reply(text).unwrap_or_else(|| text.to_string())
        } else {
            without_memory_citations(text)
        };
        if is_js_blank(&body) && images.is_empty() {
            return;
        }

        let dup_pos = self
            .state
            .messages
            .iter()
            .enumerate()
            .rev()
            .take(8)
            .find_map(|(idx, other)| {
                let ts_close = other.ts == ts
                    || match (parse_iso_date_ms(&other.ts), parse_iso_date_ms(ts)) {
                        (Some(a), Some(b)) => a.abs_diff(b) <= 1000,
                        _ => false,
                    };
                (!other.paired
                    && other.role == role
                    && other.text == body
                    && other.source != source
                    && ts_close)
                    .then_some(idx)
            });

        if let Some(dup_idx) = dup_pos {
            let (turn_idx, part_idx) = {
                let dup = &mut self.state.messages[dup_idx];
                dup.paired = true;
                (dup.turn_idx, dup.part_idx)
            };
            if let Some(turn) = self.state.turns.get_mut(turn_idx) {
                if let Some(p) = phase
                    && let Some(ConversationPart::Text {
                        phase: existing_phase,
                        ..
                    }) = turn.parts.get_mut(part_idx)
                {
                    *existing_phase = Some(p);
                }
                if !images.is_empty()
                    && (source == "event"
                        || !turn
                            .parts
                            .iter()
                            .any(|part| matches!(part, ConversationPart::Image { .. })))
                {
                    let non_images: Vec<ConversationPart> = turn
                        .parts
                        .drain(..)
                        .filter(|part| !matches!(part, ConversationPart::Image { .. }))
                        .collect();
                    let mut new_parts = images;
                    new_parts.extend(non_images);
                    turn.parts = new_parts;
                }
            }
            return;
        }

        let part = ConversationPart::Text {
            text: body.clone(),
            phase,
            failed: None,
        };
        let (turn_idx, part_idx) = if role == TurnRole::User {
            let mut parts = images;
            let text_idx = parts.len();
            if !is_js_blank(&body) {
                parts.push(part);
            }
            self.state.turns.push(ConversationTurn {
                role: TurnRole::User,
                ts: (!ts.is_empty()).then(|| ts.to_string()),
                end_ts: None,
                parts,
            });
            (self.state.turns.len() - 1, text_idx)
        } else {
            let turn_idx = self.assistant_turn_idx(ts);
            let part_idx = self.state.turns[turn_idx].parts.len();
            self.state.turns[turn_idx].parts.push(part);
            (turn_idx, part_idx)
        };

        self.state.messages.push(MessageRecord {
            role,
            text: body,
            source,
            ts: ts.to_string(),
            paired: false,
            turn_idx,
            part_idx,
        });
        if self.state.messages.len() > 8 {
            self.state.messages.remove(0);
        }
    }

    fn parse_phase(value: Option<&Value>) -> Option<TextPhase> {
        match value.and_then(Value::as_str) {
            Some("commentary") => Some(TextPhase::Commentary),
            Some("final_answer") => Some(TextPhase::FinalAnswer),
            _ => None,
        }
    }

    fn apply_trim_output(tool: &mut ToolPart, output: &str, reference: &str) {
        let mut rule_tool = RuleToolPart {
            name: tool.name.clone(),
            output: std::mem::take(&mut tool.output),
            output_ref: tool.output_ref.take(),
            output_size: tool.output_size.take(),
        };
        trim_rule_output(&mut rule_tool, output, reference, None);
        tool.output = rule_tool.output;
        tool.output_ref = rule_tool.output_ref;
        tool.output_size = rule_tool.output_size;
    }

    /// Feeds a chunk of JSONL lines into the parser.
    pub fn write_chunk(&mut self, text: &str) {
        for entry in entries(text) {
            let entry_val = Value::Object(entry.clone());
            let payload = entry.get("payload").map(as_object).unwrap_or_default();
            let ts = as_str(entry.get("timestamp")).to_string();
            let entry_type = as_str(entry.get("type"));

            if entry_type == "event_msg" {
                let payload_type = as_str(payload.get("type"));
                if payload_type == "item_completed" {
                    let turn_matches = match (&self.state.active_turn_id, payload.get("turn_id")) {
                        (None, _) => true,
                        (Some(_), v) if !is_js_truthy(v) => true,
                        (Some(active), Some(Value::String(tid))) => tid == active,
                        (Some(_), _) => false,
                    };
                    if turn_matches {
                        let item_val = payload.get("item").cloned().unwrap_or(Value::Null);
                        let id = as_str(item_val.as_object().and_then(|o| o.get("id"))).to_string();
                        let skills = codex_read_skills(&item_val);
                        if !id.is_empty()
                            && !skills.is_empty()
                            && !self.state.skill_events.contains_key(&id)
                        {
                            self.state.skill_events.insert(id, ());
                            if self.state.skill_events.len() > 512 {
                                self.state.skill_events.shift_remove_index(0);
                            }
                            for skill in skills {
                                let turn_idx = self.assistant_turn_idx(&ts);
                                let existing_idx = self.state.turns[turn_idx]
                                    .parts
                                    .iter()
                                    .enumerate()
                                    .rev()
                                    .find_map(|(idx, part)| match part {
                                        ConversationPart::Tool(tool)
                                            if tool
                                                .skill
                                                .as_ref()
                                                .is_some_and(|s| s.path == skill.path) =>
                                        {
                                            Some(idx)
                                        }
                                        _ => None,
                                    });
                                if let Some(idx) = existing_idx {
                                    if let ConversationPart::Tool(tool) =
                                        &mut self.state.turns[turn_idx].parts[idx]
                                        && let Some(ref mut existing_skill) = tool.skill
                                    {
                                        existing_skill.status = skill.status;
                                    }
                                } else {
                                    self.state.turns[turn_idx]
                                        .parts
                                        .push(ConversationPart::Skill { skill });
                                }
                            }
                        }
                    }
                }

                if payload_type == "task_started" {
                    let started = as_str(payload.get("started_at"));
                    self.state.started_at = if !started.is_empty() {
                        Some(started.to_string())
                    } else if !ts.is_empty() {
                        Some(ts.clone())
                    } else {
                        None
                    };
                    let tid = as_str(payload.get("turn_id"));
                    self.state.active_turn_id = (!tid.is_empty()).then(|| tid.to_string());
                }

                let own_turn = if !is_js_truthy(payload.get("turn_id")) {
                    true
                } else if let Some(ref active) = self.state.active_turn_id {
                    payload.get("turn_id").and_then(Value::as_str) == Some(active.as_str())
                } else {
                    !is_js_truthy(payload.get("root_turn_id"))
                        || payload.get("turn_id") == payload.get("root_turn_id")
                };

                if payload_type == "task_complete" && own_turn {
                    let failure = as_str(
                        payload
                            .get("error")
                            .and_then(Value::as_object)
                            .and_then(|e| e.get("message")),
                    );
                    if !failure.is_empty() {
                        let turn_idx = self.assistant_turn_idx(&ts);
                        self.state.turns[turn_idx]
                            .parts
                            .push(ConversationPart::Text {
                                text: format!("Error: {failure}"),
                                phase: None,
                                failed: Some(true),
                            });
                    }
                }

                if payload_type == "task_complete" || payload_type == "turn_aborted" {
                    if let Some(last) = self.state.turns.last_mut()
                        && last.role == TurnRole::Assistant
                        && !ts.is_empty()
                    {
                        last.end_ts = Some(ts.clone());
                    }
                    self.state.started_at = None;
                    let person_turn = if is_js_truthy(payload.get("turn_id"))
                        && is_js_truthy(payload.get("root_turn_id"))
                    {
                        payload.get("turn_id") == payload.get("root_turn_id")
                    } else {
                        own_turn
                    };
                    if payload_type == "turn_aborted"
                        && as_str(payload.get("reason")) == "interrupted"
                        && person_turn
                    {
                        self.state.turns.push(ConversationTurn {
                            role: TurnRole::User,
                            ts: (!ts.is_empty()).then(|| ts.clone()),
                            end_ts: None,
                            parts: vec![ConversationPart::Notice {
                                text: "Stopped".to_string(),
                                source: Some("stopped".to_string()),
                            }],
                        });
                    }
                }

                if payload_type == "user_message"
                    && (!is_js_truthy(payload.get("kind"))
                        || as_str(payload.get("kind")) == "plain")
                {
                    let msg_val = payload.get("message").unwrap_or(&Value::Null);
                    let images = codex_image_parts(&entry_val)
                        .into_iter()
                        .map(|img| ConversationPart::Image {
                            media_type: img.media_type,
                            ref_id: img.ref_id,
                        })
                        .collect();
                    self.push_message(
                        TurnRole::User,
                        &content_text(msg_val, true),
                        "event",
                        &ts,
                        None,
                        images,
                    );
                }

                if payload_type == "agent_message" {
                    let msg_val = payload.get("message").unwrap_or(&Value::Null);
                    self.push_message(
                        TurnRole::Assistant,
                        &content_text(msg_val, false),
                        "event",
                        &ts,
                        Self::parse_phase(payload.get("phase")),
                        Vec::new(),
                    );
                }
                continue;
            }

            if entry_type != "response_item" {
                continue;
            }

            let payload_type = as_str(payload.get("type"));
            if payload_type == "message" {
                let role = as_str(payload.get("role"));
                if role == "user" {
                    let content_blocks: Vec<Value> = match payload.get("content") {
                        Some(Value::Array(arr)) => arr.clone(),
                        other => {
                            let mut blk = Map::new();
                            blk.insert("type".to_string(), Value::String("input_text".to_string()));
                            blk.insert("text".to_string(), other.cloned().unwrap_or(Value::Null));
                            vec![Value::Object(blk)]
                        }
                    };
                    let mut skills = Vec::new();
                    let mut visible = Vec::new();
                    for block in content_blocks {
                        let block_text = as_str(block.as_object().and_then(|o| o.get("text")));
                        if let Some(skill) = selected_skill(block_text) {
                            skills.push(skill);
                        } else {
                            visible.push(block);
                        }
                    }
                    let images = codex_image_parts(&entry_val)
                        .into_iter()
                        .map(|img| ConversationPart::Image {
                            media_type: img.media_type,
                            ref_id: img.ref_id,
                        })
                        .collect();
                    let visible_val = Value::Array(visible);
                    self.push_message(
                        TurnRole::User,
                        &content_text(&visible_val, true),
                        "response",
                        &ts,
                        None,
                        images,
                    );
                    for skill in skills {
                        let turn_idx = self.assistant_turn_idx(&ts);
                        let exists = self.state.turns[turn_idx].parts.iter().any(|part| {
                            matches!(
                                part,
                                ConversationPart::Skill { skill: s }
                                    if s.name == skill.name && s.path == skill.path
                            )
                        });
                        if !exists {
                            self.state.turns[turn_idx]
                                .parts
                                .push(ConversationPart::Skill { skill });
                        }
                    }
                } else if role == "assistant" {
                    let body = content_text(payload.get("content").unwrap_or(&Value::Null), false);
                    if as_str(payload.get("channel")) == "analysis" {
                        if !is_js_blank(&body) {
                            let turn_idx = self.assistant_turn_idx(&ts);
                            self.state.turns[turn_idx]
                                .parts
                                .push(ConversationPart::Thinking { text: body });
                        }
                    } else if !is_js_truthy(payload.get("recipient"))
                        || as_str(payload.get("recipient")) == "all"
                    {
                        self.push_message(
                            TurnRole::Assistant,
                            &body,
                            "response",
                            &ts,
                            Self::parse_phase(payload.get("phase")),
                            Vec::new(),
                        );
                    }
                }
            } else if payload_type == "reasoning" {
                let body = content_text(payload.get("summary").unwrap_or(&Value::Null), false);
                if !is_js_blank(&body) {
                    let turn_idx = self.assistant_turn_idx(&ts);
                    self.state.turns[turn_idx]
                        .parts
                        .push(ConversationPart::Thinking { text: body });
                }
            } else if payload_type == "function_call" || payload_type == "custom_tool_call" {
                let raw_name = as_str(payload.get("name"));
                let name = if raw_name.is_empty() {
                    "tool"
                } else {
                    raw_name
                };
                let raw = if payload_type == "function_call" {
                    payload.get("arguments")
                } else {
                    payload.get("input")
                };
                let mut args = raw.map(as_object).unwrap_or_default();
                if let Some(Value::String(s)) = raw
                    && let Ok(parsed) = serde_json::from_str::<Value>(s)
                    && let Value::Object(map) = parsed
                {
                    args = map;
                }
                let patch = raw.and_then(Value::as_str).and_then(patch_text);
                let summary_raw = if let Some(ref p) = patch
                    && !patch_files(p).is_empty()
                {
                    patch_files(p).join(", ")
                } else if name.starts_with("request_user_input")
                    && !question_titles(&args).is_empty()
                {
                    question_titles(&args).join(" · ")
                } else {
                    [
                        "cmd",
                        "command",
                        "file_path",
                        "path",
                        "pattern",
                        "description",
                        "url",
                    ]
                    .iter()
                    .find_map(|key| args.get(*key).and_then(Value::as_str))
                    .unwrap_or("")
                    .to_string()
                };
                let summary_src = if summary_raw.is_empty() {
                    name
                } else {
                    summary_raw.as_str()
                };
                let summary = utf16_slice_prefix(summary_src, 120).to_string();
                let input = if !args.is_empty() {
                    serde_json::to_string_pretty(&args).unwrap_or_default()
                } else {
                    as_str(raw).to_string()
                };
                let skill = codex_read_call(name, &args);
                let call_id_str = payload.get("call_id").and_then(Value::as_str);
                let (call_id, state) = match call_id_str {
                    Some(id) if !id.is_empty() => (Some(id.to_string()), Some(ToolState::Pending)),
                    _ => (None, None),
                };
                let part = ToolPart {
                    name: name.to_string(),
                    summary,
                    input,
                    output: String::new(),
                    error: None,
                    skill,
                    output_ref: None,
                    output_size: None,
                    images: None,
                    call_id,
                    state,
                };
                let turn_idx = self.assistant_turn_idx(&ts);
                let part_idx = self.state.turns[turn_idx].parts.len();
                self.state.turns[turn_idx]
                    .parts
                    .push(ConversationPart::Tool(part));
                if let Some(id) = call_id_str {
                    self.state
                        .tools
                        .insert(id.to_string(), (turn_idx, part_idx));
                }
            } else if payload_type == "function_call_output"
                || payload_type == "custom_tool_call_output"
            {
                let call_id = as_str(payload.get("call_id")).to_string();
                let Some((turn_idx, part_idx)) = self.state.tools.remove(&call_id) else {
                    continue;
                };
                let output_val = payload.get("output").unwrap_or(&Value::Null);
                let output = content_text(output_val, false);
                if let Some(ConversationPart::Tool(tool)) = self
                    .state
                    .turns
                    .get_mut(turn_idx)
                    .and_then(|t| t.parts.get_mut(part_idx))
                {
                    Self::apply_trim_output(tool, &output, &call_id);
                    if codex_call_failed(&output) {
                        tool.error = Some(true);
                    }
                    let pictures: Vec<ToolImage> = codex_output_pictures(output_val)
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, pic)| {
                            let ref_id = format!("codex-tool:{call_id}:{index}");
                            if parse_codex_tool_image_ref(&ref_id).is_some() {
                                Some(ToolImage {
                                    media_type: pic.media_type,
                                    ref_id,
                                })
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !pictures.is_empty() {
                        tool.images = Some(pictures);
                    }
                    if let Some(ref mut skill) = tool.skill {
                        skill.status = if tool.error == Some(true) {
                            SkillStatus::Failed
                        } else {
                            SkillStatus::Loaded
                        };
                    }
                    tool.state = None;
                }
                if let Some(last) = self.state.turns.last_mut()
                    && last.role == TurnRole::Assistant
                    && !ts.is_empty()
                {
                    last.end_ts = Some(ts);
                }
            }
        }
    }

    /// Returns a cloned snapshot of all non-empty turns, optionally previewing an uncommitted `tail`.
    #[must_use]
    pub fn snapshot_turns(&self, tail: &str) -> Vec<ConversationTurn> {
        if !is_js_blank(tail) {
            let mut preview = self.clone();
            preview.write_chunk(tail);
            return preview.snapshot_turns("");
        }
        self.state
            .turns
            .iter()
            .filter(|turn| !turn.parts.is_empty())
            .cloned()
            .collect()
    }
}

impl TranscriptParser for CodexTranscriptParser {
    fn write(&mut self, text: &str) {
        self.write_chunk(text);
    }

    fn snapshot(&self, tail: &str) -> Vec<ConversationTurn> {
        self.snapshot_turns(tail)
    }
}

/// Constructs a streaming [`CodexTranscriptParser`] with optional initial [`CodexParseState`].
#[must_use]
pub fn create_codex_transcript_parser(state: Option<CodexParseState>) -> CodexTranscriptParser {
    match state {
        Some(s) => CodexTranscriptParser::with_state(s),
        None => CodexTranscriptParser::new(),
    }
}

/// Parses a complete Codex JSONL rollout and returns up to the last `max_turns` turns.
///
/// Mirrors `parseCodexTranscript` in `ovis/server/codex.ts` (default `max_turns = 100`).
#[must_use]
pub fn parse_codex_transcript(text: &str, max_turns: usize) -> Vec<ConversationTurn> {
    let mut parser = create_codex_transcript_parser(None);
    parser.write(text);
    let turns = parser.snapshot("");
    if max_turns == 0 {
        return Vec::new();
    }
    let start = turns.len().saturating_sub(max_turns);
    turns[start..].to_vec()
}
