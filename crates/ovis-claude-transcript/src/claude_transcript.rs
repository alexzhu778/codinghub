//! Port of `work/ovis/server/claude-transcript.ts`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start};
use crate::stubs::{
    ConversationPart, ConversationTurn, JS_WS, MAX_IMAGE_BYTES, OmoTaskResult, POLL_TOOL,
    PlainFile, REPL_TOOL, ReplOutput, SkillStatus, SubagentDetail, TaskStatus, TextPhase,
    ToolImage, ToolPart, ToolState, TurnRole, base64_size, claude_command_echo, compile_re,
    inline_image_type, invoked_skill, json_number_from_f64, parse_iso_timestamp_ms, read_bytes,
    repl_deliveries, repl_dispatched, repl_output, task_notification, trim_output, utf16_len,
    utf16_slice_prefix, virtual_call_output,
};
use crate::transcript_records::{
    MAX_TURNS, OMO_TASK_RESULT_MAX, TranscriptParser, agent_task_result, claude_handback,
    claude_handback_pointer, claude_peer_id, claude_peer_notice, is_context_clear, is_js_truthy,
    record, tool_summary,
};

const LOCAL_COMMAND_MAX_CHARS: usize = 4000;
const NOTICE_JOIN_MS: i64 = 1000;
pub const DEFAULT_TAIL_BYTES: u64 = 256 * 1024;
pub const DEFAULT_HEAD_BYTES: u64 = 64 * 1024;

/// Whether `text` is Claude Code's stop marker (Esc).
#[must_use]
pub fn claude_stop_mark(text: &str) -> bool {
    let trimmed = js_trim(text);
    trimmed == "[Request interrupted by user]"
        || trimmed == "[Request interrupted by user for tool use]"
}

/// Whether a user entry is Claude Code's own stop mark (Esc), never a human-typed prompt.
#[must_use]
pub fn is_claude_stop_entry(entry: &Map<String, Value>, content: Option<&Value>) -> bool {
    if entry.contains_key("origin") || entry.contains_key("permissionMode") {
        return false;
    }
    let Some(arr) = content.and_then(Value::as_array) else {
        return false;
    };
    if arr.len() != 1 {
        return false;
    }
    let Some(only) = arr[0].as_object() else {
        return false;
    };
    only.get("type").and_then(Value::as_str) == Some("text")
        && only
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(claude_stop_mark)
}

#[must_use]
pub fn is_command_entry(text: &str, entry: &Map<String, Value>) -> bool {
    if claude_command_echo(text).is_some() {
        return false;
    }
    text.starts_with("<command-")
        || text.starts_with("<local-command")
        || text.starts_with("<task-")
        || (!entry.contains_key("origin")
            && !entry.contains_key("permissionMode")
            && js_trim_start(text).starts_with("<bash-std")
            && tagged_streams(text, "bash").is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    Stdout,
    Stderr,
}

fn cap_notice(text: &str) -> String {
    if utf16_len(text) > LOCAL_COMMAND_MAX_CHARS {
        format!(
            "{}\u{2026}",
            utf16_slice_prefix(text, LOCAL_COMMAND_MAX_CHARS)
        )
    } else {
        text.to_owned()
    }
}

/// Strip ANSI/VT terminal control sequences in a single linear pass.
#[must_use]
pub fn strip_terminal_controls(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < len {
        let ch = chars[i];
        let code = ch as u32;
        if code != 0x1b {
            if code == 0x09 || code == 0x0a || (code >= 0x20 && code != 0x7f) {
                out.push(ch);
            }
            i += 1;
            continue;
        }
        let kind = chars.get(i + 1).copied();
        match kind {
            Some(']' | 'P' | 'X' | '^' | '_') => {
                i += 2;
                while i < len && (chars[i] as u32) != 0x07 && (chars[i] as u32) != 0x1b {
                    i += 1;
                }
                if i < len && (chars[i] as u32) == 0x07 {
                    i += 1;
                } else if chars.get(i + 1).copied() == Some('\\') {
                    i += 2;
                }
            }
            Some('[') => {
                i += 2;
                while i < len && (0x30..=0x3f).contains(&(chars[i] as u32)) {
                    i += 1;
                }
                while i < len && (0x20..=0x2f).contains(&(chars[i] as u32)) {
                    i += 1;
                }
                if i < len && (0x40..=0x7e).contains(&(chars[i] as u32)) {
                    i += 1;
                }
            }
            _ => {
                i += 1;
                while i < len && (0x20..=0x2f).contains(&(chars[i] as u32)) {
                    i += 1;
                }
                if i < len && (0x30..=0x7e).contains(&(chars[i] as u32)) {
                    i += 1;
                }
            }
        }
    }
    out
}

fn bash_streams(content: &str) -> Option<Vec<(StreamKind, String)>> {
    static SEP_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let envelope = js_trim(content);

    if let Some(inner) = envelope
        .strip_prefix("<bash-stdout>")
        .and_then(|s| s.strip_suffix("</bash-stderr>"))
    {
        let sep_re = SEP_RE
            .get_or_init(|| compile_re(&format!(r"</bash-stdout>{JS_WS}*<bash-stderr>")))
            .as_ref()?;
        let candidates: Vec<_> = sep_re.find_iter(inner).collect();
        let first = candidates.first()?;
        if candidates.len() == 1 {
            let stdout_raw = strip_terminal_controls(&inner[..first.start()]);
            let stderr_raw = strip_terminal_controls(&inner[first.end()..]);
            return Some(vec![
                (StreamKind::Stdout, js_trim_end(&stdout_raw).to_owned()),
                (StreamKind::Stderr, js_trim_end(&stderr_raw).to_owned()),
            ]);
        }
        return Some(vec![(StreamKind::Stdout, strip_terminal_controls(inner))]);
    }

    if let Some(inner) = envelope
        .strip_prefix("<bash-stdout>")
        .and_then(|s| s.strip_suffix("</bash-stdout>"))
    {
        let clean = strip_terminal_controls(inner);
        return Some(vec![(StreamKind::Stdout, js_trim_end(&clean).to_owned())]);
    }
    if let Some(inner) = envelope
        .strip_prefix("<bash-stderr>")
        .and_then(|s| s.strip_suffix("</bash-stderr>"))
    {
        let clean = strip_terminal_controls(inner);
        return Some(vec![(StreamKind::Stderr, js_trim_end(&clean).to_owned())]);
    }
    None
}

fn tagged_streams(content: &str, tag: &str) -> Option<Vec<(StreamKind, String)>> {
    if tag == "bash" {
        return bash_streams(content);
    }
    let open_stdout = format!("<{tag}-stdout>");
    let open_stderr = format!("<{tag}-stderr>");
    let close_stdout = format!("</{tag}-stdout>");
    let close_stderr = format!("</{tag}-stderr>");

    let mut streams = Vec::new();
    let mut at = 0usize;
    loop {
        while at < content.len() {
            let Some(ch) = content[at..].chars().next() else {
                break;
            };
            if !is_js_whitespace(ch) {
                break;
            }
            at += ch.len_utf8();
        }
        if at == content.len() {
            break;
        }
        let (stream, open_len, close_tag) = if content[at..].starts_with(&open_stdout) {
            (StreamKind::Stdout, open_stdout.len(), close_stdout.as_str())
        } else if content[at..].starts_with(&open_stderr) {
            (StreamKind::Stderr, open_stderr.len(), close_stderr.as_str())
        } else {
            return None;
        };
        let start = at + open_len;
        let mut search = start;
        let mut matched_end: Option<(usize, usize)> = None;
        while let Some(rel) = content[search..].find(close_tag) {
            let end = search + rel;
            let mut next = end + close_tag.len();
            while next < content.len() {
                let Some(ch) = content[next..].chars().next() else {
                    break;
                };
                if !is_js_whitespace(ch) {
                    break;
                }
                next += ch.len_utf8();
            }
            if next == content.len()
                || content[next..].starts_with(&open_stdout)
                || content[next..].starts_with(&open_stderr)
            {
                matched_end = Some((end, next));
                break;
            }
            search = end + close_tag.len();
        }
        let (end, next) = matched_end?;
        streams.push((stream, strip_terminal_controls(&content[start..end])));
        at = next;
    }
    Some(streams)
}

fn local_command_output(content: Option<&Value>) -> String {
    let Some(s) = content.and_then(Value::as_str) else {
        return String::new();
    };
    let Some(streams) = tagged_streams(s, "local-command") else {
        return String::new();
    };
    let joined = streams
        .iter()
        .map(|(_, text)| js_trim(text))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    cap_notice(&joined)
}

#[must_use]
pub fn local_command_stdout(content: Option<&Value>) -> Option<String> {
    let s = content?.as_str()?;
    let streams = tagged_streams(s, "local-command")?;
    Some(
        streams
            .iter()
            .filter(|(kind, _)| *kind == StreamKind::Stdout)
            .map(|(_, text)| js_trim(text))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn bash_input(content: &str) -> Option<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| {
            compile_re(&format!(
                r"(?s)^{JS_WS}*<bash-input>(.*)</bash-input>{JS_WS}*$"
            ))
        })
        .as_ref()?;
    let cap = re.captures(content)?;
    Some(cap.get(1)?.as_str().to_owned())
}

fn lone_notice(turn: Option<&ConversationTurn>) -> Option<(&str, Option<&str>)> {
    let turn = turn?;
    if turn.parts.len() != 1 {
        return None;
    }
    match &turn.parts[0] {
        ConversationPart::Notice { text, source } => Some((text.as_str(), source.as_deref())),
        _ => None,
    }
}

fn written_together(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    let (Some(ta), Some(tb)) = (parse_iso_timestamp_ms(a), parse_iso_timestamp_ms(b)) else {
        return false;
    };
    (ta - tb).abs() <= NOTICE_JOIN_MS
}

fn said_by_other_kind(
    turn: Option<&ConversationTurn>,
    text: &str,
    ts: Option<&str>,
    kind: &str,
) -> bool {
    let Some((said_text, said_source)) = lone_notice(turn) else {
        return false;
    };
    if said_source == Some(kind)
        || (said_source != Some("local-command") && said_source != Some("informational"))
    {
        return false;
    }
    let turn_ts = turn.and_then(|t| t.ts.as_deref());
    written_together(turn_ts, ts) && (said_text == text || said_text.split('\n').any(|l| l == text))
}

/// Unwrap Claude Code `<pasted_content id="...">...</pasted_content id="...">` wrappers.
#[must_use]
pub fn unwrap_pastes(text: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            compile_re(
                r#"(?s)<pasted_content id="([^"\r\n]+)">\r?\n(.*?)\r?\n</pasted_content id="([^"\r\n]+)">"#,
            )
        })
        .as_ref()
    else {
        return text.to_owned();
    };

    let mut changed = false;
    let visible = re.replace_all(text, |caps: &regex::Captures<'_>| {
        let whole = caps.get(0).map_or("", |m| m.as_str());
        let opening = caps.get(1).map_or("", |m| m.as_str());
        let body = caps.get(2).map_or("", |m| m.as_str());
        let closing = caps.get(3).map_or("", |m| m.as_str());
        if opening != closing
            || opening.len() > 64
            || !opening
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            whole.to_owned()
        } else {
            changed = true;
            body.to_owned()
        }
    });

    if changed {
        visible.trim_matches('\n').to_owned()
    } else {
        text.to_owned()
    }
}

// ============================================================================
// Claude SDK / Senpi prompt helpers
// ============================================================================

const HOST_MESSAGE_BREAK: &str = "\n\n";
const GOAL_CONTINUATION: &str = "Continue working toward the active thread goal.\n";
const HISTORY_OPENER: &str = "<conversation_history>\n";
const HISTORY_CLOSER: &str = "\n</conversation_history>";
const RECOVERED_OPENER: &str = "<recovered_tool_results>\n";
const RECOVERED_CLOSER: &str = "\n</recovered_tool_results>";

const HISTORY_INSTRUCTIONS: &[&str] = &[
    "The above is the conversation history so far, provided as context. Respond as the assistant to the user message below only. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript.",
    "The above is the conversation history so far, provided as context. There is no new user message: the last entries are results of tool calls you made in your current turn, not anything the user sent. Continue that turn as the assistant. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript.",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostToolResult {
    pub name: String,
    pub id: String,
    pub header: usize,
    pub end: usize,
}

fn as_text_block(block: Option<&Value>) -> Option<&str> {
    let obj = block?.as_object()?;
    if obj.get("type").and_then(Value::as_str) == Some("text") {
        obj.get("text").and_then(Value::as_str)
    } else {
        None
    }
}

fn is_text_block_eq(block: Option<&Value>, expected: &str) -> bool {
    as_text_block(block) == Some(expected)
}

#[must_use]
pub fn host_tool_results(content: &[Value]) -> Vec<HostToolResult> {
    static HEADER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = HEADER_RE
        .get_or_init(|| compile_re(r"^Tool result \((.+), id=([A-Za-z0-9_-]{1,128})\):\n$"))
        .as_ref()
    else {
        return Vec::new();
    };

    let mut results = Vec::new();
    let mut start = 0usize;
    while start < content.len() {
        let mut end = start;
        while end < content.len() && !is_text_block_eq(content.get(end), HOST_MESSAGE_BREAK) {
            end += 1;
        }
        if let Some(header_text) = as_text_block(content.get(start))
            && let Some(cap) = re.captures(header_text)
            && let (Some(name), Some(id)) = (cap.get(1), cap.get(2))
        {
            results.push(HostToolResult {
                name: name.as_str().to_owned(),
                id: id.as_str().to_owned(),
                header: start,
                end,
            });
        }
        start = end + 1;
    }
    results
}

fn is_sdk_entry(entry: &Map<String, Value>) -> bool {
    entry.get("promptSource").and_then(Value::as_str) == Some("sdk")
        || entry
            .get("entrypoint")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("sdk"))
}

#[must_use]
pub fn entry_host_tool_results(
    entry: &Map<String, Value>,
    content: Option<&Value>,
) -> Vec<HostToolResult> {
    if is_sdk_entry(entry)
        && entry.get("type").and_then(Value::as_str) == Some("user")
        && let Some(arr) = content.and_then(Value::as_array)
    {
        host_tool_results(arr)
    } else {
        Vec::new()
    }
}

fn hosted_blocks(results: &[HostToolResult]) -> HashSet<usize> {
    let mut hosted = HashSet::new();
    for host in results {
        let lo = host.header.saturating_sub(1);
        for at in lo..=host.end {
            hosted.insert(at);
        }
    }
    hosted
}

#[must_use]
pub fn is_host_handoff(result: &Map<String, Value>) -> bool {
    static HANDOFF_RE: OnceLock<Option<Regex>> = OnceLock::new();
    if result.get("is_error").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(re) = HANDOFF_RE
        .get_or_init(|| {
            compile_re(
                r"(?s)^PreToolUse:\S+ hook error: .*\bSenpi (?:executes|runs) this tool on the host and returns its result as the next user message\b",
            )
        })
        .as_ref()
    else {
        return false;
    };
    re.is_match(&claude_result_text(result.get("content")))
}

fn is_senpi_wrapper(tag: &str) -> bool {
    matches!(
        tag,
        "system-reminder"
            | "recalled-memory"
            | "memory_notice"
            | "goal_stall_check"
            | "system-interrupt"
            | "environment_context"
            | "ultrawork-mode"
            | "kibitzer-wake"
            | "kibitzer-seed"
            | "kibitzer-reseed"
            | "peer_message"
    )
}

fn is_goal_continuation(text: &str) -> bool {
    text.starts_with(GOAL_CONTINUATION)
        && text.contains("\n<untrusted_objective>\n")
        && text.contains("\n</untrusted_objective>\n")
}

fn senpi_task_report(text: &str) -> Option<(OmoTaskResult, usize)> {
    static HEAD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static RAN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FALLBACK_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static DUR_PART_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let head_re = HEAD_RE
        .get_or_init(|| {
            compile_re(
                r#"^task completion (?:\(resumed turn\) )?name:(\S+) id:(st_[A-Za-z0-9_-]+) ((?:[^\n]* )?status:\S+ duration:[^\n]*)\nresult:""#,
            )
        })
        .as_ref()?;
    let head = head_re.captures(text)?;
    let line_len = head.get(0)?.end();
    let name = head.get(1)?.as_str();
    let id = head.get(2)?.as_str();
    let fields = head.get(3)?.as_str();

    let trailer_pat = format!(
        r#""\n(?:result_file:\S+\n)?next:Use task_send\(\{{ to: "{id}", message: "\.\.\." \}}\) to continue\."#
    );
    let trailer_re = compile_re(&trailer_pat)?;
    let mut closing_match: Option<(usize, usize)> = None;
    for m in trailer_re.find_iter(&text[line_len..]) {
        let abs_start = line_len + m.start();
        let abs_end = line_len + m.end();
        let after = &text[abs_end..];
        if after.is_empty() || after.starts_with("\n\n") {
            closing_match = Some((abs_start, abs_end));
            break;
        }
    }

    let (end, consumed_len) = if let Some((s, e)) = closing_match {
        (s, e)
    } else if text.len() > line_len && text.ends_with('"') {
        (text.len() - 1, text.len())
    } else {
        return None;
    };

    let result = &text[line_len..end];
    let field = |key: &str| -> Option<&str> {
        let needle = format!("{key}:");
        let start = if fields.starts_with(&needle) {
            needle.len()
        } else {
            let spaced = format!(" {needle}");
            fields.find(&spaced)? + spaced.len()
        };
        let rest = &fields[start..];
        let val_end = rest
            .find(|c: char| is_js_whitespace(c))
            .unwrap_or(rest.len());
        let val = &rest[..val_end];
        (!val.is_empty()).then_some(val)
    };
    let count = |key: &str| -> Option<serde_json::Number> {
        let val = field(key)?;
        if val.bytes().all(|b| b.is_ascii_digit()) {
            val.parse::<u64>().ok().map(serde_json::Number::from)
        } else {
            None
        }
    };

    let ran_re = RAN_RE
        .get_or_init(|| compile_re(r"(?:^| )(?:agent|category):([^\s(]+)(?:\(([^)\s]*)\))?"))
        .as_ref()?;
    let fallback_re = FALLBACK_RE
        .get_or_init(|| compile_re(r" fallback:\S*->(.+?) status:"))
        .as_ref()?;

    let ran = ran_re.captures(fields);
    let agent = ran
        .as_ref()
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned());
    let model = fallback_re
        .captures(fields)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .or_else(|| {
            ran.as_ref()
                .and_then(|c| c.get(2))
                .map(|m| m.as_str().to_owned())
        });
    let raw = field("status");

    let spent = {
        let start = if fields.starts_with("duration:") {
            Some("duration:".len())
        } else {
            fields.find(" duration:").map(|i| i + " duration:".len())
        };
        start.map(|s| {
            let tail = &fields[s..];
            let mut end_idx = tail.len();
            for marker in [" tokens:", " tools:", " tps:"] {
                if let Some(pos) = tail.find(marker)
                    && pos < end_idx
                {
                    end_idx = pos;
                }
            }
            &tail[..end_idx]
        })
    };

    let dur_re = DUR_PART_RE
        .get_or_init(|| compile_re(r"(\d+(?:\.\d+)?)(ms|h|m|s)\b"))
        .as_ref()?;
    let duration = spent.and_then(|s| {
        let mut total = 0.0f64;
        let mut any = false;
        for cap in dur_re.captures_iter(s) {
            if let (Some(amt_m), Some(unit_m)) = (cap.get(1), cap.get(2))
                && let Ok(amt) = amt_m.as_str().parse::<f64>()
            {
                let mult = match unit_m.as_str() {
                    "h" => 3_600_000.0,
                    "m" => 60_000.0,
                    "s" => 1_000.0,
                    _ => 1.0,
                };
                total += amt * mult;
                any = true;
            }
        }
        if any {
            json_number_from_f64((total + 0.5).floor())
        } else {
            None
        }
    });

    let status = match raw {
        Some("completed") => TaskStatus::Completed,
        Some("cancelled" | "canceled" | "aborted") => TaskStatus::Cancelled,
        _ => TaskStatus::Failed,
    };
    let title = if name != id {
        name.to_owned()
    } else {
        agent.clone().unwrap_or_else(|| id.to_owned())
    };
    let cut = utf16_len(result) > OMO_TASK_RESULT_MAX;
    let clipped = utf16_slice_prefix(result, OMO_TASK_RESULT_MAX).to_owned();
    let task = OmoTaskResult {
        id: id.to_owned(),
        title,
        agent,
        model,
        status,
        duration_ms: duration,
        turns: None,
        tool_calls: count("tools"),
        tokens: count("tokens"),
        result: clipped,
        result_cut: cut.then_some(true),
    };
    Some((task, consumed_len))
}

enum SenpiItem {
    Task(OmoTaskResult),
    Notice(ConversationPart),
}

fn senpi_messages(text: &str) -> Option<Vec<SenpiItem>> {
    static TAIL_CAPPED_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static OPEN_WRAPPER_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FROM_ATTR_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let tail_re = TAIL_CAPPED_RE
        .get_or_init(|| {
            compile_re(&format!(
                r"^\[…notification tail capped…\]\nBuffered output overflowed; full output: \S+(?:{JS_WS}*$|\n\n)"
            ))
        })
        .as_ref()?;
    let open_re = OPEN_WRAPPER_RE
        .get_or_init(|| {
            compile_re(&format!(
                r"^{JS_WS}*<([A-Za-z_][A-Za-z0-9_-]*)({JS_WS}[^>]*)?>"
            ))
        })
        .as_ref()?;
    let from_re = FROM_ATTR_RE
        .get_or_init(|| compile_re(r#"\bfrom="([^"]*)""#))
        .as_ref()?;

    let mut found: Vec<SenpiItem> = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        if let Some((task, len)) = senpi_task_report(rest) {
            found.push(SenpiItem::Task(task));
            let after = &rest[len..];
            rest = after.strip_prefix("\n\n").unwrap_or(after);
            continue;
        }
        if rest.len() != text.len()
            && let Some(m) = tail_re.find(rest)
        {
            rest = &rest[m.end()..];
            continue;
        }
        let Some(cap) = open_re.captures(rest) else {
            break;
        };
        let Some(m0) = cap.get(0) else { break };
        let Some(tag_m) = cap.get(1) else { break };
        let tag = tag_m.as_str();
        if !is_senpi_wrapper(tag) {
            break;
        }
        let attrs = cap.get(2).map_or("", |m| m.as_str());
        let after_open = m0.end();
        let close_tag = format!("</{tag}>");
        let Some(rel_close) = rest[after_open..].find(&close_tag) else {
            break;
        };
        let inner = &rest[after_open..after_open + rel_close];
        if tag == "peer_message" {
            let body = js_trim(inner);
            let from = from_re
                .captures(attrs)
                .and_then(|c| c.get(1))
                .map_or("", |m| js_trim(m.as_str()));
            if !body.is_empty() {
                found.push(SenpiItem::Notice(ConversationPart::Notice {
                    text: body.to_owned(),
                    source: Some(format!("peer:{from}")),
                }));
            }
        }
        let mut next_pos = after_open + rel_close + close_tag.len();
        while next_pos < rest.len() {
            let Some(ch) = rest[next_pos..].chars().next() else {
                break;
            };
            if !is_js_whitespace(ch) {
                break;
            }
            next_pos += ch.len_utf8();
        }
        if next_pos == 0 {
            break;
        }
        rest = &rest[next_pos..];
    }

    if rest.len() == text.len() {
        return None;
    }
    if is_js_blank(rest) || is_goal_continuation(rest) {
        Some(found)
    } else {
        None
    }
}

fn replay_end(content: &[Value]) -> Option<usize> {
    let is_instruction = |at: usize| -> bool {
        as_text_block(content.get(at)).is_some_and(|t| HISTORY_INSTRUCTIONS.contains(&t))
    };
    if is_instruction(0) {
        return Some(0);
    }
    if !is_text_block_eq(content.first(), HISTORY_OPENER) {
        return None;
    }
    for at in 2..content.len() {
        if !is_instruction(at) {
            continue;
        }
        if is_text_block_eq(content.get(at - 1), HISTORY_CLOSER) {
            return Some(at);
        }
        if !is_text_block_eq(content.get(at - 1), RECOVERED_CLOSER) {
            continue;
        }
        let mut opener = at - 2;
        while opener > 0 && !is_text_block_eq(content.get(opener), RECOVERED_OPENER) {
            opener -= 1;
        }
        if opener > 0 && is_text_block_eq(content.get(opener - 1), HISTORY_CLOSER) {
            return Some(at);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct SenpiPrompt {
    pub sdk: bool,
    pub hosts: Vec<HostToolResult>,
    pub own: Vec<Value>,
    pub notices: Vec<ConversationPart>,
}

#[must_use]
pub fn senpi_prompt(entry: &Map<String, Value>, content: Option<&Value>) -> SenpiPrompt {
    let hosts = entry_host_tool_results(entry, content);
    let Some(arr) = content.and_then(Value::as_array) else {
        return SenpiPrompt {
            sdk: false,
            hosts,
            own: Vec::new(),
            notices: Vec::new(),
        };
    };
    if !is_sdk_entry(entry) {
        return SenpiPrompt {
            sdk: false,
            hosts,
            own: arr.clone(),
            notices: Vec::new(),
        };
    }

    let mut senpi = hosted_blocks(&hosts);
    if let Some(end_idx) = replay_end(arr) {
        for at in 0..=end_idx {
            senpi.insert(at);
        }
    }

    let mut notices: Vec<ConversationPart> = Vec::new();
    let mut own: Vec<Value> = Vec::with_capacity(arr.len());

    for (at, block) in arr.iter().enumerate() {
        if senpi.contains(&at) {
            own.push(Value::Null);
            continue;
        }
        let Some(block_text) = as_text_block(Some(block)) else {
            own.push(block.clone());
            continue;
        };
        if block_text == HOST_MESSAGE_BREAK {
            let mut empty_text = Map::new();
            empty_text.insert("type".to_owned(), Value::String("text".to_owned()));
            empty_text.insert("text".to_owned(), Value::String(String::new()));
            own.push(Value::Object(empty_text));
            continue;
        }
        if is_goal_continuation(block_text) {
            own.push(Value::Null);
            continue;
        }
        let Some(messages) = senpi_messages(block_text) else {
            own.push(block.clone());
            continue;
        };
        for msg in messages {
            match msg {
                SenpiItem::Notice(part) => notices.push(part),
                SenpiItem::Task(task) => {
                    if let Some(ConversationPart::TaskResult { tasks }) = notices.last_mut() {
                        tasks.push(task);
                    } else {
                        notices.push(ConversationPart::TaskResult { tasks: vec![task] });
                    }
                }
            }
        }
        own.push(Value::Null);
    }

    SenpiPrompt {
        sdk: true,
        hosts,
        own,
        notices,
    }
}

// ============================================================================
// Claude result text & image helpers
// ============================================================================

fn js_stringify_scalar(val: &Value) -> String {
    match val {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[must_use]
pub fn claude_result_text(output: Option<&Value>) -> String {
    match output {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for part in arr {
                if let Some(obj) = part.as_object()
                    && let Some(text_val) = obj.get("text")
                {
                    out.push_str(&js_stringify_scalar(text_val));
                }
            }
            out
        }
        _ => String::new(),
    }
}

#[must_use]
pub fn is_valid_claude_image_ref(s: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_re(r"(?i)^([0-9a-f-]{8,64}):(\d{1,3})(?::(\d{1,3}))?$"))
        .as_ref()
        .is_some_and(|r| r.is_match(s))
}

#[must_use]
pub fn claude_image_type(block: &Value) -> Option<&'static str> {
    let image = block.as_object()?;
    if image.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let source = image.get("source").and_then(Value::as_object)?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return None;
    }
    inline_image_type(
        source.get("media_type").and_then(Value::as_str),
        source.get("data").and_then(Value::as_str),
    )
}

#[must_use]
pub fn without_picture_bytes(text: &str) -> String {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(re) = RE
        .get_or_init(|| {
            compile_re(&format!(
                r#"("(?:data|base64)"{JS_WS}*:{JS_WS}*")([A-Za-z0-9+/]*={{0,2}})""#
            ))
        })
        .as_ref()
    else {
        return text.to_owned();
    };
    re.replace_all(text, |caps: &regex::Captures<'_>| {
        let key = caps.get(1).map_or("", |m| m.as_str());
        let data = caps.get(2).map_or("", |m| m.as_str());
        let kept = if base64_size(data) > MAX_IMAGE_BYTES {
            ""
        } else {
            utf16_slice_prefix(data, 16)
        };
        format!("{key}{kept}\"")
    })
    .into_owned()
}

fn claude_image_ref(uuid: Option<&str>, indices: &[usize]) -> Option<String> {
    let uuid = uuid?;
    let mut ref_str = uuid.to_owned();
    for idx in indices {
        ref_str.push(':');
        ref_str.push_str(&idx.to_string());
    }
    if is_valid_claude_image_ref(&ref_str) {
        Some(ref_str)
    } else {
        None
    }
}

#[must_use]
pub fn claude_images(uuid: Option<&str>, blocks: &[Value], prefix: &[usize]) -> Vec<ToolImage> {
    let mut out = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let Some(media_type) = claude_image_type(block) else {
            continue;
        };
        let mut indices = Vec::with_capacity(prefix.len() + 1);
        indices.extend_from_slice(prefix);
        indices.push(index);
        if let Some(ref_id) = claude_image_ref(uuid, &indices) {
            out.push(ToolImage {
                media_type: media_type.to_owned(),
                ref_id,
            });
        }
    }
    out
}

// ============================================================================
// ClaudeTranscriptParser
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct ClaudeTranscriptOptions {
    pub subagents: HashMap<String, SubagentDetail>,
    pub noticed: HashSet<String>,
}

#[derive(Debug, Clone)]
struct InternalTurn {
    id: u64,
    turn: ConversationTurn,
}

#[derive(Debug, Clone)]
enum ToolLoc {
    InTurn { turn_id: u64, part_idx: usize },
    Poll,
}

#[derive(Debug, Clone)]
struct LastPrompt {
    turn_id: u64,
    parent: Option<String>,
    answered: bool,
}

#[derive(Debug, Clone, Default)]
struct HandbackEntry {
    report: Option<String>,
    notice_turn_id: Option<u64>,
    card_turn_id: Option<u64>,
}

#[derive(Debug, Clone)]
struct ScriptState {
    turn_id: u64,
    part_idx: usize,
    text: String,
    delivered: HashSet<String>,
}

#[derive(Debug, Clone)]
struct PollState {
    part: ToolPart,
    turn_id: u64,
}

#[derive(Debug, Clone)]
struct ClaudeParseState {
    next_turn_id: u64,
    turns: Vec<InternalTurn>,
    pending: HashMap<String, ToolLoc>,
    calls: HashMap<String, ToolLoc>,
    at_work: bool,
    completed: bool,
    noticed: HashSet<String>,
    last_prompt: Option<LastPrompt>,
    peers_seen: HashSet<String>,
    handbacks: HashMap<String, HandbackEntry>,
    code_mode: bool,
    scripts: HashMap<u64, ScriptState>,
    polls: HashMap<String, PollState>,
}

impl ClaudeParseState {
    fn new(options: &ClaudeTranscriptOptions) -> Self {
        Self {
            next_turn_id: 1,
            turns: Vec::new(),
            pending: HashMap::new(),
            calls: HashMap::new(),
            at_work: false,
            completed: false,
            noticed: options.noticed.clone(),
            last_prompt: None,
            peers_seen: HashSet::new(),
            handbacks: HashMap::new(),
            code_mode: false,
            scripts: HashMap::new(),
            polls: HashMap::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_turn_id;
        self.next_turn_id += 1;
        id
    }

    fn push_turn(&mut self, turn: ConversationTurn) -> u64 {
        let id = self.alloc_id();
        self.turns.push(InternalTurn { id, turn });
        id
    }

    fn insert_turn(&mut self, at: usize, turn: ConversationTurn) -> u64 {
        let id = self.alloc_id();
        self.turns.insert(at, InternalTurn { id, turn });
        id
    }

    fn find_turn_pos(&self, turn_id: u64) -> Option<usize> {
        self.turns.iter().position(|t| t.id == turn_id)
    }

    fn tool_part_mut(&mut self, turn_id: u64, part_idx: usize) -> Option<&mut ToolPart> {
        let entry = self.turns.iter_mut().find(|t| t.id == turn_id)?;
        match entry.turn.parts.get_mut(part_idx)? {
            ConversationPart::Tool(tool) => Some(tool),
            _ => None,
        }
    }

    fn fill_card_in_turn(&mut self, turn_id: u64, report: &str) {
        if let Some(entry) = self.turns.iter_mut().find(|t| t.id == turn_id)
            && let Some(ConversationPart::TaskResult { tasks }) = entry.turn.parts.first_mut()
            && let Some(card) = tasks.first_mut()
        {
            card.result = report.to_owned();
            card.result_cut = None;
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeTranscriptParser {
    subagents: HashMap<String, SubagentDetail>,
    state: ClaudeParseState,
}

impl ClaudeTranscriptParser {
    #[must_use]
    pub fn new(options: ClaudeTranscriptOptions) -> Self {
        let state = ClaudeParseState::new(&options);
        Self {
            subagents: options.subagents,
            state,
        }
    }

    fn notice_at(&self) -> usize {
        if self.state.at_work
            && self
                .state
                .turns
                .last()
                .is_some_and(|t| t.turn.role == TurnRole::Assistant)
        {
            self.state.turns.len() - 1
        } else {
            self.state.turns.len()
        }
    }

    fn turn_ended(&mut self) {
        let script_entries: Vec<(u64, u64, usize)> = self
            .state
            .scripts
            .iter()
            .map(|(&n, s)| (n, s.turn_id, s.part_idx))
            .collect();
        for (n, turn_id, part_idx) in script_entries {
            if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx)
                && tool.state == Some(ToolState::Pending)
            {
                let ref_id = tool.call_id.clone().unwrap_or_default();
                trim_output(tool, &format!("(dispatched #{n})"), &ref_id, None);
                tool.state = Some(ToolState::Ok);
            }
        }
    }

    fn deliver(&mut self, output: &ReplOutput) {
        let Some((turn_id, part_idx, new_text)) = ({
            let Some(script) = self.state.scripts.get_mut(&output.eval) else {
                return;
            };
            let key = output
                .at
                .clone()
                .unwrap_or_else(|| script.delivered.len().to_string());
            if script.delivered.contains(&key) {
                return;
            }
            script.delivered.insert(key);
            if !script.text.is_empty() && !output.output.is_empty() {
                script.text.push('\n');
                script.text.push_str(&output.output);
            } else {
                script.text.push_str(&output.output);
            }
            Some((script.turn_id, script.part_idx, script.text.clone()))
        }) else {
            return;
        };

        if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx) {
            tool.output_ref = None;
            tool.output_size = None;
            let ref_id = tool.call_id.clone().unwrap_or_default();
            trim_output(tool, &new_text, &ref_id, None);
            if output.error {
                tool.error = Some(true);
            }
            tool.state = Some(if tool.error == Some(true) {
                ToolState::Error
            } else {
                ToolState::Ok
            });
        }
    }

    fn stopped(&mut self, ts: Option<String>) {
        self.state.at_work = false;
        self.turn_ended();
        self.state.push_turn(ConversationTurn {
            role: TurnRole::User,
            ts,
            end_ts: None,
            parts: vec![ConversationPart::Notice {
                text: "Stopped".to_owned(),
                source: Some("stopped".to_owned()),
            }],
        });
    }

    fn notified(&mut self, block: &str, ts: Option<String>) -> bool {
        let Some(notice) = task_notification(block) else {
            return false;
        };
        let key = format!(
            "{}\0{}",
            notice.task_id,
            notice.tool_use_id.as_deref().unwrap_or("")
        );
        if notice.agent && !self.state.noticed.contains(&key) {
            self.state.noticed.insert(key);
            let mut card = agent_task_result(&notice, self.subagents.get(&notice.task_id));
            let pointed = claude_handback_pointer(&card.result);
            let held_report = pointed.as_deref().and_then(|p| {
                let h = self.state.handbacks.get(p)?;
                if h.report.is_some() && h.card_turn_id.is_none() {
                    Some((h.report.clone()?, h.notice_turn_id))
                } else {
                    None
                }
            });

            if let (Some(pointed_id), Some((report, notice_turn_id))) =
                (pointed.as_deref(), held_report)
            {
                card.result = report;
                card.result_cut = None;
                let turn = ConversationTurn {
                    role: TurnRole::User,
                    ts,
                    end_ts: None,
                    parts: vec![ConversationPart::TaskResult { tasks: vec![card] }],
                };
                let card_turn_id = if let Some(ntid) = notice_turn_id
                    && let Some(pos) = self.state.find_turn_pos(ntid)
                {
                    let preserved_ts = self.state.turns[pos].turn.ts.clone();
                    self.state.turns[pos].turn = ConversationTurn {
                        ts: preserved_ts,
                        ..turn
                    };
                    ntid
                } else {
                    let at = self.notice_at();
                    self.state.insert_turn(at, turn)
                };
                if let Some(h) = self.state.handbacks.get_mut(pointed_id) {
                    h.card_turn_id = Some(card_turn_id);
                    h.notice_turn_id = None;
                }
            } else {
                let turn = ConversationTurn {
                    role: TurnRole::User,
                    ts,
                    end_ts: None,
                    parts: vec![ConversationPart::TaskResult { tasks: vec![card] }],
                };
                let at = self.notice_at();
                let card_turn_id = self.state.insert_turn(at, turn);
                if let Some(pointed_id) = pointed {
                    self.state.handbacks.insert(
                        pointed_id,
                        HandbackEntry {
                            report: None,
                            notice_turn_id: None,
                            card_turn_id: Some(card_turn_id),
                        },
                    );
                }
            }
        }
        true
    }

    fn assistant_turn_idx(&mut self, ts: Option<&str>) -> usize {
        if let Some(last) = self.state.turns.last()
            && last.turn.role == TurnRole::Assistant
            && !self.state.completed
        {
            return self.state.turns.len() - 1;
        }
        let id = self.state.alloc_id();
        self.state.turns.push(InternalTurn {
            id,
            turn: ConversationTurn {
                role: TurnRole::Assistant,
                ts: ts.map(str::to_owned),
                end_ts: None,
                parts: Vec::new(),
            },
        });
        self.state.turns.len() - 1
    }

    fn push_prompt(&mut self, turn: ConversationTurn, entry: &Map<String, Value>) {
        self.turn_ended();
        let parent_uuid = entry
            .get("parentUuid")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let replaced = if let Some(ref lp) = self.state.last_prompt
            && !lp.answered
            && let Some(ref p_new) = parent_uuid
            && lp.parent.as_deref() == Some(p_new.as_str())
        {
            if let Some(idx) = self.state.find_turn_pos(lp.turn_id) {
                self.state.turns.remove(idx);
            }
            true
        } else {
            false
        };
        if !replaced {
            self.state.handbacks.clear();
        }
        let turn_id = self.state.push_turn(turn);
        self.state.last_prompt = Some(LastPrompt {
            turn_id,
            parent: parent_uuid,
            answered: false,
        });
    }

    fn mark_prompt_answered(&mut self) {
        if let Some(ref mut lp) = self.state.last_prompt {
            lp.answered = true;
        }
    }

    fn fold(&mut self, entry_val: &Value) {
        let Some(entry) = entry_val.as_object() else {
            return;
        };
        let timestamp = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned);

        if let Some(peer) = claude_peer_notice(entry_val) {
            let handback = claude_handback(entry_val);
            if handback.is_none() {
                self.turn_ended();
                self.state.handbacks.clear();
            }
            if let Some(id) = claude_peer_id(entry_val) {
                if self.state.peers_seen.contains(&id) {
                    return;
                }
                self.state.peers_seen.insert(id);
            }
            if let Some(ref hb) = handback
                && let Some(held) = self.state.handbacks.get(&hb.task_id)
            {
                if held.report.as_deref() == Some(hb.report.as_str()) {
                    return;
                }
                if let Some(card_tid) = held.card_turn_id
                    && held.report.is_none()
                {
                    self.state.fill_card_in_turn(card_tid, &hb.report);
                    if let Some(h) = self.state.handbacks.get_mut(&hb.task_id) {
                        h.report = Some(hb.report.clone());
                    }
                    return;
                }
            }
            let turn_id = self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts: vec![peer.into_conversation_part()],
            });
            if let Some(hb) = handback {
                self.state.handbacks.insert(
                    hb.task_id,
                    HandbackEntry {
                        report: Some(hb.report),
                        notice_turn_id: Some(turn_id),
                        card_turn_id: None,
                    },
                );
            }
            return;
        }

        if is_js_truthy(entry.get("isMeta")) {
            return;
        }
        if is_context_clear(entry_val, "claude-transcript") {
            self.state.turns.clear();
            self.state.pending.clear();
            self.state.calls.clear();
            self.state.handbacks.clear();
            self.state.scripts.clear();
            self.state.polls.clear();
            self.state.last_prompt = None;
            return;
        }

        let content = entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"));

        if is_js_truthy(entry.get("isCompactSummary")) {
            let summary = match content {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|block| {
                        if let Some(obj) = block.as_object()
                            && obj.get("type").and_then(Value::as_str) == Some("text")
                        {
                            obj.get("text")
                                .filter(|v| !v.is_null())
                                .map(js_stringify_scalar)
                                .unwrap_or_default()
                        } else {
                            String::new()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts: vec![ConversationPart::Compact {
                    text: summary,
                    tokens_before: None,
                    tokens_after: None,
                    tokens_saved: None,
                }],
            });
            return;
        }

        let entry_type = entry.get("type").and_then(Value::as_str);

        if entry_type == Some("queue-operation")
            && entry.get("operation").and_then(Value::as_str) == Some("enqueue")
            && let Some(c) = entry.get("content").and_then(Value::as_str)
            && self.notified(c, timestamp.clone())
        {
            return;
        }

        let queued = if entry_type == Some("attachment") {
            entry.get("attachment").and_then(Value::as_object)
        } else {
            None
        };

        if let Some(q) = queued {
            if q.get("type").and_then(Value::as_str) == Some("poll_events") {
                if let Some(envelopes) = q.get("envelopes").and_then(Value::as_array) {
                    for env in envelopes {
                        if let Some(s) = env.as_str() {
                            let (outputs, _) = repl_deliveries(s, true);
                            for out in outputs {
                                self.deliver(&out);
                            }
                        }
                    }
                }
                return;
            }
            if q.get("commandMode").and_then(Value::as_str) == Some("task-notification")
                && let Some(prompt_s) = q.get("prompt").and_then(Value::as_str)
                && self.notified(prompt_s, timestamp.clone())
            {
                return;
            }
            if q.get("type").and_then(Value::as_str) == Some("queued_command")
                && q.get("commandMode").and_then(Value::as_str) == Some("prompt")
                && q.get("origin")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("kind"))
                    .and_then(Value::as_str)
                    == Some("human")
            {
                if let Some(prompt_s) = q.get("prompt").and_then(Value::as_str) {
                    let trimmed = js_trim(prompt_s);
                    if !trimmed.is_empty() && !is_command_entry(trimmed, q) {
                        self.state.push_turn(ConversationTurn {
                            role: TurnRole::User,
                            ts: timestamp,
                            end_ts: None,
                            parts: vec![ConversationPart::Text {
                                text: unwrap_pastes(prompt_s),
                                phase: None,
                                failed: None,
                            }],
                        });
                    }
                }
                return;
            }
        }

        if entry_type == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("local_command")
        {
            let output = local_command_output(entry.get("content"));
            let at = self.notice_at();
            let prev = at
                .checked_sub(1)
                .and_then(|i| self.state.turns.get(i))
                .map(|t| &t.turn);
            if !output.is_empty()
                && !said_by_other_kind(prev, &output, timestamp.as_deref(), "local-command")
            {
                self.state.insert_turn(
                    at,
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts: vec![ConversationPart::Notice {
                            text: output,
                            source: Some("local-command".to_owned()),
                        }],
                    },
                );
            }
            return;
        }

        if entry_type == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("informational")
        {
            let text = match entry.get("content").and_then(Value::as_str) {
                Some(s) => cap_notice(js_trim(&strip_terminal_controls(s))),
                None => String::new(),
            };
            if text.is_empty() {
                return;
            }
            let at = self.notice_at();
            let prev_idx = at.checked_sub(1);
            let prev_turn = prev_idx
                .and_then(|i| self.state.turns.get(i))
                .map(|t| &t.turn);
            if said_by_other_kind(prev_turn, &text, timestamp.as_deref(), "informational") {
                return;
            }
            let should_join = prev_turn.is_some_and(|before| {
                lone_notice(Some(before)).is_some_and(|(_, src)| src == Some("informational"))
                    && written_together(before.ts.as_deref(), timestamp.as_deref())
            });
            if should_join && let Some(idx) = prev_idx {
                if let Some(ConversationPart::Notice { text: existing, .. }) =
                    self.state.turns[idx].turn.parts.first_mut()
                {
                    *existing = cap_notice(&format!("{existing}\n{text}"));
                }
            } else {
                self.state.insert_turn(
                    at,
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts: vec![ConversationPart::Notice {
                            text,
                            source: Some("informational".to_owned()),
                        }],
                    },
                );
            }
            return;
        }

        if entry_type == Some("user")
            && let Some(content_str) = content.and_then(Value::as_str)
        {
            if self.notified(content_str, timestamp.clone()) {
                return;
            }
            if let Some((echo_text, skill)) = claude_command_echo(content_str) {
                self.push_prompt(
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts: vec![
                            ConversationPart::Text {
                                text: echo_text,
                                phase: None,
                                failed: None,
                            },
                            ConversationPart::Skill { skill },
                        ],
                    },
                    entry,
                );
                return;
            }
            let own = !entry.contains_key("origin") && !entry.contains_key("permissionMode");
            if own && let Some(command) = bash_input(content_str) {
                self.push_prompt(
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts: vec![ConversationPart::Shell {
                            command,
                            stdout: None,
                            stderr: None,
                        }],
                    },
                    entry,
                );
                return;
            }
            let printed = if own {
                tagged_streams(content_str, "bash")
            } else {
                None
            };
            if let Some(streams) = printed {
                if let Some(ref lp) = self.state.last_prompt
                    && let Some(pos) = self.state.find_turn_pos(lp.turn_id)
                    && let Some(ConversationPart::Shell { stdout, stderr, .. }) =
                        self.state.turns[pos].turn.parts.first_mut()
                    && stdout.is_none()
                {
                    let collect = |kind: StreamKind| -> String {
                        let joined = streams
                            .iter()
                            .filter(|(k, _)| *k == kind)
                            .map(|(_, t)| t.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        cap_notice(&joined)
                    };
                    *stdout = Some(collect(StreamKind::Stdout));
                    *stderr = Some(collect(StreamKind::Stderr));
                }
                return;
            }
            if is_command_entry(content_str, entry) {
                return;
            }
            self.push_prompt(
                ConversationTurn {
                    role: TurnRole::User,
                    ts: timestamp,
                    end_ts: None,
                    parts: vec![ConversationPart::Text {
                        text: unwrap_pastes(content_str),
                        phase: None,
                        failed: None,
                    }],
                },
                entry,
            );
            return;
        }

        if entry_type == Some("user")
            && let Some(content_arr) = content.and_then(Value::as_array)
        {
            let uuid = entry.get("uuid").and_then(Value::as_str);
            let sent = senpi_prompt(entry, content);

            for host in &sent.hosts {
                let (turn_id, part_idx) = match self.state.calls.get(&host.id).cloned() {
                    Some(ToolLoc::InTurn { turn_id, part_idx }) => (turn_id, part_idx),
                    _ => {
                        let turn_idx = self.assistant_turn_idx(timestamp.as_deref());
                        let tid = self.state.turns[turn_idx].id;
                        let pidx = self.state.turns[turn_idx].turn.parts.len();
                        self.state.turns[turn_idx]
                            .turn
                            .parts
                            .push(ConversationPart::Tool(ToolPart {
                                name: host.name.clone(),
                                summary: host.name.clone(),
                                input: String::new(),
                                output: String::new(),
                                error: None,
                                skill: None,
                                output_ref: None,
                                output_size: None,
                                images: None,
                                call_id: Some(host.id.clone()),
                                state: None,
                            }));
                        (tid, pidx)
                    }
                };
                let slice_start = (host.header + 1).min(content_arr.len());
                let slice_end = host.end.min(content_arr.len());
                let host_blocks = &content_arr[slice_start..slice_end];
                let host_text = claude_result_text(Some(&Value::Array(host_blocks.to_vec())));
                let pictures: Vec<ToolImage> = host_blocks
                    .iter()
                    .enumerate()
                    .filter_map(|(at, block)| {
                        let media_type = claude_image_type(block)?;
                        let ref_id = claude_image_ref(uuid, &[host.header + 1 + at])?;
                        Some(ToolImage {
                            media_type: media_type.to_owned(),
                            ref_id,
                        })
                    })
                    .collect();
                if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx) {
                    tool.output_ref = None;
                    tool.output_size = None;
                    tool.error = None;
                    trim_output(tool, &host_text, &host.id, None);
                    tool.state = Some(ToolState::Ok);
                    if let Some(ref mut skill) = tool.skill {
                        skill.status = SkillStatus::Loaded;
                    }
                    tool.images = if pictures.is_empty() {
                        None
                    } else {
                        Some(pictures)
                    };
                }
            }

            for notice in sent.notices {
                let at = self.notice_at();
                self.state.insert_turn(
                    at,
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp.clone(),
                        end_ts: None,
                        parts: vec![notice],
                    },
                );
            }

            let blocks = &sent.own;
            let mut invocations: Vec<ConversationPart> = Vec::new();
            let mut said_parts: Vec<String> = Vec::new();
            for block in blocks {
                let Some(part) = block.as_object() else {
                    continue;
                };
                if part.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = part.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if self.notified(text, timestamp.clone()) {
                    continue;
                }
                if let Some((echo_text, skill)) = claude_command_echo(text) {
                    invocations.push(ConversationPart::Skill { skill });
                    said_parts.push(echo_text);
                    continue;
                }
                if !is_command_entry(js_trim(text), entry) {
                    said_parts.push(text.to_owned());
                }
            }
            let said = said_parts.join("\n");
            let prompt = if sent.sdk {
                said.trim_matches('\n').to_owned()
            } else {
                said
            };

            let is_virtual = entry.get("isVirtual").and_then(Value::as_bool) == Some(true);
            let tool_use_result = entry.get("toolUseResult");

            for (index, block) in blocks.iter().enumerate() {
                let Some(result) = block.as_object() else {
                    continue;
                };
                if result.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let Some(tool_use_id) = result.get("tool_use_id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(loc) = self.state.pending.remove(tool_use_id) else {
                    continue;
                };
                if is_host_handoff(result) {
                    continue;
                }
                let text = claude_result_text(result.get("content"));
                let is_err = result.get("is_error").and_then(Value::as_bool) == Some(true);

                if let Some(mut poll) = self.state.polls.remove(tool_use_id) {
                    let (outputs, other) = repl_deliveries(&text, false);
                    for out in &outputs {
                        self.deliver(out);
                    }
                    if other.is_empty()
                        && (!outputs.is_empty() || text.contains("<system>authentic event nonces"))
                    {
                        continue;
                    }
                    let rendered = if other.is_empty() {
                        text
                    } else {
                        other.join("\n\n")
                    };
                    trim_output(&mut poll.part, &rendered, tool_use_id, None);
                    poll.part.state = Some(if is_err {
                        ToolState::Error
                    } else {
                        ToolState::Ok
                    });
                    if let Some(pos) = self.state.find_turn_pos(poll.turn_id) {
                        let pidx = self.state.turns[pos].turn.parts.len();
                        self.state.turns[pos]
                            .turn
                            .parts
                            .push(ConversationPart::Tool(poll.part));
                        self.state.calls.insert(
                            tool_use_id.to_owned(),
                            ToolLoc::InTurn {
                                turn_id: poll.turn_id,
                                part_idx: pidx,
                            },
                        );
                    }
                    continue;
                }

                let ToolLoc::InTurn { turn_id, part_idx } = loc else {
                    continue;
                };

                let is_repl = self
                    .state
                    .tool_part_mut(turn_id, part_idx)
                    .is_some_and(|t| t.name == REPL_TOOL);
                if is_repl && !is_err {
                    if let Some(dispatched) = repl_dispatched(&text) {
                        self.state.scripts.insert(
                            dispatched,
                            ScriptState {
                                turn_id,
                                part_idx,
                                text: String::new(),
                                delivered: HashSet::new(),
                            },
                        );
                        continue;
                    }
                    if let Some(own_repl) = repl_output(&text) {
                        if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx) {
                            trim_output(tool, &own_repl.output, tool_use_id, None);
                            if own_repl.error {
                                tool.error = Some(true);
                            }
                            tool.state = Some(if own_repl.error {
                                ToolState::Error
                            } else {
                                ToolState::Ok
                            });
                        }
                        if let Some(eval_n) = own_repl.eval {
                            self.state.scripts.insert(
                                eval_n,
                                ScriptState {
                                    turn_id,
                                    part_idx,
                                    text: own_repl.output,
                                    delivered: HashSet::new(),
                                },
                            );
                        }
                        continue;
                    }
                }

                let final_text = if text.is_empty() {
                    virtual_call_output(is_virtual, tool_use_result).unwrap_or_default()
                } else {
                    text
                };
                let pictures = match result.get("content").and_then(Value::as_array) {
                    Some(arr) => claude_images(uuid, arr, &[index]),
                    None => Vec::new(),
                };
                if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx) {
                    trim_output(tool, &final_text, tool_use_id, None);
                    if is_err {
                        tool.error = Some(true);
                    }
                    if tool.call_id.is_some() {
                        tool.state = Some(if is_err {
                            ToolState::Error
                        } else {
                            ToolState::Ok
                        });
                    }
                    if let Some(ref mut skill) = tool.skill {
                        skill.status = if is_err {
                            SkillStatus::Failed
                        } else {
                            SkillStatus::Loaded
                        };
                    }
                    if !pictures.is_empty() {
                        tool.images = Some(pictures);
                    }
                }
            }

            if is_claude_stop_entry(entry, content) {
                self.stopped(timestamp);
                return;
            }
            let images: Vec<ConversationPart> = claude_images(uuid, blocks, &[])
                .into_iter()
                .map(|img| ConversationPart::Image {
                    media_type: img.media_type,
                    ref_id: img.ref_id,
                })
                .collect();
            if !is_js_blank(&prompt) || !images.is_empty() {
                let mut parts = images;
                if !is_js_blank(&prompt) {
                    parts.push(ConversationPart::Text {
                        text: unwrap_pastes(&prompt),
                        phase: None,
                        failed: None,
                    });
                }
                parts.extend(invocations);
                self.push_prompt(
                    ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts,
                    },
                    entry,
                );
            }
            return;
        }

        if entry_type == Some("assistant")
            && let Some(content_arr) = content.and_then(Value::as_array)
        {
            self.mark_prompt_answered();
            let turn_idx = self.assistant_turn_idx(timestamp.as_deref());
            let turn_id = self.state.turns[turn_idx].id;

            let stop = entry
                .get("message")
                .and_then(Value::as_object)
                .and_then(|m| m.get("stop_reason"));
            let stop_str = stop.and_then(Value::as_str);
            let is_virtual = entry.get("isVirtual").and_then(Value::as_bool) == Some(true);

            if !is_virtual {
                self.state.completed = stop_str == Some("end_turn");
                let has_tool_use = content_arr.iter().any(|b| {
                    b.as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(Value::as_str)
                        == Some("tool_use")
                });
                self.state.at_work = stop_str == Some("tool_use")
                    || (stop.is_none_or(Value::is_null) && has_tool_use);
                if self.state.completed {
                    self.turn_ended();
                }
            } else {
                self.state.completed = false;
            }

            if let Some(ref ts) = timestamp
                && !ts.is_empty()
            {
                self.state.turns[turn_idx].turn.end_ts = Some(ts.clone());
            }

            let is_api_error =
                entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
            let thinking_display = entry.get("thinkingDisplay").and_then(Value::as_str);

            for block in content_arr {
                let Some(b) = block.as_object() else {
                    continue;
                };
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            let part = if is_api_error {
                                ConversationPart::Text {
                                    text: t.to_owned(),
                                    phase: None,
                                    failed: Some(true),
                                }
                            } else {
                                ConversationPart::Text {
                                    text: t.to_owned(),
                                    phase: self.state.completed.then_some(TextPhase::FinalAnswer),
                                    failed: None,
                                }
                            };
                            self.state.turns[turn_idx].turn.parts.push(part);
                        }
                    }
                    Some("thinking") => {
                        let thinking = b
                            .get("thinking")
                            .and_then(Value::as_str)
                            .or_else(|| b.get("text").and_then(Value::as_str))
                            .unwrap_or("");
                        if !is_js_blank(thinking) && thinking_display == Some("updates") {
                            self.state.turns[turn_idx]
                                .turn
                                .parts
                                .push(ConversationPart::Text {
                                    text: thinking.to_owned(),
                                    phase: Some(TextPhase::Commentary),
                                    failed: None,
                                });
                        } else if !thinking.is_empty() {
                            self.state.turns[turn_idx].turn.parts.push(
                                ConversationPart::Thinking {
                                    text: thinking.to_owned(),
                                },
                            );
                        }
                    }
                    Some("tool_use") => {
                        if let Some(name) = b.get("name").and_then(Value::as_str) {
                            let input_val = b
                                .get("input")
                                .filter(|v| v.is_object() || v.is_array())
                                .cloned()
                                .unwrap_or_else(|| Value::Object(Map::new()));
                            let input_map = record(&input_val);
                            let mut part = ToolPart {
                                name: name.to_owned(),
                                summary: tool_summary(name, &input_map),
                                input: serde_json::to_string_pretty(&input_val)
                                    .unwrap_or_else(|_| "{}".to_owned()),
                                output: String::new(),
                                error: None,
                                skill: None,
                                output_ref: None,
                                output_size: None,
                                images: None,
                                call_id: None,
                                state: None,
                            };
                            if let Some(skill) = invoked_skill(name, &input_map) {
                                part.summary = skill.name.clone();
                                part.skill = Some(skill);
                            }
                            let id_val = b.get("id");
                            let id_str = id_val.and_then(Value::as_str);
                            if let Some(id) = id_str
                                && !id.is_empty()
                            {
                                part.call_id = Some(id.to_owned());
                                part.state = Some(ToolState::Pending);
                            }
                            if name == REPL_TOOL && !is_virtual {
                                self.state.code_mode = true;
                            }
                            let pending_key = match id_val {
                                None | Some(Value::Null) => String::new(),
                                Some(v) => js_stringify_scalar(v),
                            };
                            if name == POLL_TOOL
                                && self.state.code_mode
                                && !is_virtual
                                && let Some(id) = id_str
                                && !id.is_empty()
                            {
                                self.state
                                    .polls
                                    .insert(id.to_owned(), PollState { part, turn_id });
                                self.state.pending.insert(pending_key, ToolLoc::Poll);
                                self.state.calls.insert(id.to_owned(), ToolLoc::Poll);
                            } else {
                                let part_idx = self.state.turns[turn_idx].turn.parts.len();
                                self.state.turns[turn_idx]
                                    .turn
                                    .parts
                                    .push(ConversationPart::Tool(part));
                                let loc = ToolLoc::InTurn { turn_id, part_idx };
                                self.state.pending.insert(pending_key, loc.clone());
                                if let Some(id) = id_str
                                    && !id.is_empty()
                                {
                                    self.state.calls.insert(id.to_owned(), loc);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

impl TranscriptParser for ClaudeTranscriptParser {
    fn write(&mut self, text: &str) {
        for line in text.split('\n') {
            if is_js_blank(line) {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if entry.is_object() {
                self.fold(&entry);
            }
        }
    }

    fn snapshot(&self, tail: &str) -> Vec<ConversationTurn> {
        if !is_js_blank(tail) {
            let mut preview = self.clone();
            preview.write(tail);
            return preview
                .state
                .turns
                .into_iter()
                .map(|t| t.turn)
                .filter(|t| !t.parts.is_empty())
                .collect();
        }
        self.state
            .turns
            .iter()
            .map(|t| t.turn.clone())
            .filter(|t| !t.parts.is_empty())
            .collect()
    }
}

#[must_use]
pub fn create_claude_transcript_parser(options: ClaudeTranscriptOptions) -> ClaudeTranscriptParser {
    ClaudeTranscriptParser::new(options)
}

#[must_use]
pub fn parse_claude_transcript(
    text: &str,
    max_turns: usize,
    options: ClaudeTranscriptOptions,
) -> Vec<ConversationTurn> {
    let mut parser = ClaudeTranscriptParser::new(options);
    parser.write(text);
    let mut turns: Vec<ConversationTurn> = parser
        .state
        .turns
        .into_iter()
        .map(|t| t.turn)
        .filter(|t| !t.parts.is_empty())
        .collect();
    if max_turns > 0 && turns.len() > max_turns {
        turns.drain(0..turns.len() - max_turns);
    }
    turns
}

#[must_use]
pub fn parse_claude_transcript_default(text: &str) -> Vec<ConversationTurn> {
    parse_claude_transcript(text, MAX_TURNS, ClaudeTranscriptOptions::default())
}

// ============================================================================
// Turn end & transcript start inspection
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeTurnEnd {
    Failed,
    Answered,
    Running,
}

fn local_line(entry: &Map<String, Value>, content: Option<&Value>) -> bool {
    static LOCAL_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(s) = content.and_then(Value::as_str) else {
        return false;
    };
    let Some(re) = LOCAL_LINE_RE
        .get_or_init(|| {
            compile_re(
                r"^<(?:local-command-(?:stdout|stderr|caveat)|bash-(?:input|stdout|stderr))>",
            )
        })
        .as_ref()
    else {
        return false;
    };
    re.is_match(s)
        && (s.starts_with("<local-command-")
            || (!entry.contains_key("origin") && !entry.contains_key("permissionMode")))
}

/// Determine how a Claude transcript's last turn stands from its JSONL text.
#[must_use]
pub fn claude_turn_end(text: &str) -> Option<ClaudeTurnEnd> {
    let mut end: Option<ClaudeTurnEnd> = None;
    for line in text.split('\n') {
        if !line.contains("\"assistant\"")
            && !line.contains("\"user\"")
            && !line.contains("\"queued_command\"")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(entry) = val.as_object() else {
            continue;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
            || entry.get("isVirtual").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let message = entry.get("message").and_then(Value::as_object);
        let content = message.and_then(|m| m.get("content"));
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true) {
                    end = Some(ClaudeTurnEnd::Failed);
                    continue;
                }
                let calling = message
                    .and_then(|m| m.get("stop_reason"))
                    .and_then(Value::as_str)
                    == Some("tool_use")
                    || content.and_then(Value::as_array).is_some_and(|arr| {
                        arr.iter().any(|b| {
                            b.as_object()
                                .and_then(|o| o.get("type"))
                                .and_then(Value::as_str)
                                == Some("tool_use")
                        })
                    });
                end = Some(if calling {
                    ClaudeTurnEnd::Running
                } else {
                    ClaudeTurnEnd::Answered
                });
            }
            Some("user") if !local_line(entry, content) => {
                end = Some(ClaudeTurnEnd::Running);
            }
            Some("attachment") => {
                if let Some(att) = entry.get("attachment").and_then(Value::as_object)
                    && att.get("type").and_then(Value::as_str) == Some("queued_command")
                    && att.get("commandMode").and_then(Value::as_str) == Some("prompt")
                {
                    end = Some(ClaudeTurnEnd::Running);
                }
            }
            _ => {}
        }
    }
    end
}

/// Read the tail of a plain transcript file and compute `claude_turn_end`.
#[must_use]
pub fn claude_last_turn_end(
    path: &Path,
    file: &PlainFile,
    from: u64,
    tail_bytes: u64,
) -> Option<ClaudeTurnEnd> {
    let start = from.max(file.size.saturating_sub(tail_bytes));
    let len = usize::try_from(file.size.saturating_sub(start)).ok()?;
    let bytes = read_bytes(path, &file.exact, start, len)?;
    let text = String::from_utf8_lossy(&bytes);
    if text.ends_with('\n') {
        claude_turn_end(&text)
    } else {
        None
    }
}

/// Read the head of a plain transcript file and return the session start timestamp (UTC epoch ms).
#[must_use]
pub fn claude_transcript_start(path: &Path, file: &PlainFile, head_bytes: u64) -> Option<i64> {
    let len = usize::try_from(file.size.min(head_bytes)).ok()?;
    let bytes = read_bytes(path, &file.exact, 0, len)?;
    let head = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = head.split('\n').collect();
    if lines.len() <= 1 {
        return None;
    }
    let mut first: Option<i64> = None;
    for line in &lines[..lines.len() - 1] {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        let Some(entry) = val.as_object() else {
            continue;
        };
        if first.is_none() {
            first = entry
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_iso_timestamp_ms);
        }
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let content = entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"));
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") => return None,
            Some("user") if !local_line(entry, content) => {
                let is_result = content.and_then(Value::as_array).is_some_and(|arr| {
                    arr.iter().any(|b| {
                        b.as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str)
                            == Some("tool_result")
                    })
                });
                let at = entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(parse_iso_timestamp_ms)?;
                if is_result {
                    return None;
                }
                return Some(first.unwrap_or(at).min(at));
            }
            _ => {}
        }
    }
    None
}
