//! Self-contained, 1:1 aligned type stubs and helpers from upstream Ovis modules
//! (`protocol`, `askQuestions`, `tool-output`, `codex-images`, `skill-activity`,
//! `skill-invocations/claude`, `claude-subagents`, `claude-code-mode`).

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use crate::js_blank::{is_js_blank, js_trim};

/// ECMAScript 25-code-point whitespace character class (excludes U+0085 NEL).
pub const JS_WS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

pub(crate) fn compile_re(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

/// UTF-16 code unit count, matching JavaScript `string.length`.
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Prefix of `s` of at most `max_units` UTF-16 code units, never splitting a UTF-8 char.
#[must_use]
pub fn utf16_slice_prefix(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (idx, ch) in s.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            return &s[..idx];
        }
        units += len;
    }
    s
}

/// Convert a finite non-negative `f64` into a `serde_json::Number`, preserving integer formatting
/// (e.g. `10` instead of `10.0`) to match JavaScript `JSON.stringify`.
#[must_use]
pub fn json_number_from_f64(value: f64) -> Option<Number> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    if value.fract() == 0.0 && value <= (u64::MAX as f64) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let int_val = value as u64;
        if (int_val as f64) == value {
            return Some(Number::from(int_val));
        }
    }
    Number::from_f64(value)
}

/// Parse an ISO 8601 / RFC 3339 timestamp string into UTC epoch milliseconds,
/// matching JavaScript `Date.parse` for standard ISO timestamps.
#[must_use]
pub fn parse_iso_timestamp_ms(raw: &str) -> Option<i64> {
    let s = js_trim(raw);
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if bytes.get(4).copied()? != b'-' {
        return None;
    }
    let month: i64 = s.get(5..7)?.parse().ok()?;
    if bytes.get(7).copied()? != b'-' {
        return None;
    }
    let day: i64 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day) {
        return None;
    }

    let days = days_from_civil(year, month, day);
    if bytes.len() == 10 {
        return days.checked_mul(86_400_000);
    }

    let sep = bytes.get(10).copied()?;
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = s.get(11..)?;
    if rest.len() < 5 {
        return None;
    }
    let hour: i64 = rest.get(0..2)?.parse().ok()?;
    if rest.as_bytes().get(2).copied()? != b':' {
        return None;
    }
    let minute: i64 = rest.get(3..5)?.parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }

    let mut pos = 5usize;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;

    if rest.as_bytes().get(pos).copied() == Some(b':') {
        pos += 1;
        second = rest.get(pos..pos + 2)?.parse().ok()?;
        if !(0..=59).contains(&second) {
            return None;
        }
        pos += 2;

        if rest.as_bytes().get(pos).copied() == Some(b'.') {
            pos += 1;
            let frac_start = pos;
            while pos < rest.len() && rest.as_bytes()[pos].is_ascii_digit() {
                pos += 1;
            }
            let frac = rest.get(frac_start..pos)?;
            if frac.is_empty() {
                return None;
            }
            let mut m: i64 = 0;
            for i in 0..3 {
                let d = frac.as_bytes().get(i).map_or(0, |b| i64::from(b - b'0'));
                m = m * 10 + d;
            }
            millis = m;
        }
    }

    let tz = rest.get(pos..)?;
    let offset_ms: i64 = if tz.is_empty() || tz == "Z" || tz == "z" {
        0
    } else {
        let sign: i64 = match tz.as_bytes().first().copied()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz_body = tz.get(1..)?;
        let (tz_h, tz_m) = if tz_body.len() == 5 && tz_body.as_bytes().get(2) == Some(&b':') {
            (
                tz_body.get(0..2)?.parse::<i64>().ok()?,
                tz_body.get(3..5)?.parse::<i64>().ok()?,
            )
        } else if tz_body.len() == 4 {
            (
                tz_body.get(0..2)?.parse::<i64>().ok()?,
                tz_body.get(2..4)?.parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        if !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return None;
        }
        sign * (tz_h * 3_600_000 + tz_m * 60_000)
    };

    let utc_ms = days
        .checked_mul(86_400_000)?
        .checked_add(hour * 3_600_000)?
        .checked_add(minute * 60_000)?
        .checked_add(second * 1_000)?
        .checked_add(millis)?
        .checked_sub(offset_ms)?;
    Some(utc_ms)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ============================================================================
// Protocol Types (aligned 1:1 with shared/protocol.ts)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRole {
    User,
    Assistant,
}

pub use ovis_agent_rules::skill_activity::{SkillActivity, SkillEvidence, SkillStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextPhase {
    Commentary,
    FinalAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolState {
    Pending,
    Ok,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    pub media_type: String,
    #[serde(rename = "ref")]
    pub ref_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPart {
    pub name: String,
    pub summary: String,
    pub input: String,
    pub output: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ToolImage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ToolState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmoTaskResult {
    pub id: String,
    pub title: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub status: TaskStatus,
    pub duration_ms: Option<Number>,
    pub turns: Option<Number>,
    pub tool_calls: Option<Number>,
    pub tokens: Option<Number>,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_cut: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConversationPart {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<TextPhase>,
        #[serde(skip_serializing_if = "Option::is_none")]
        failed: Option<bool>,
    },
    Thinking {
        text: String,
    },
    Skill {
        skill: SkillActivity,
    },
    Tool(ToolPart),
    Image {
        media_type: String,
        #[serde(rename = "ref")]
        ref_id: String,
    },
    Compact {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens_saved: Option<u64>,
    },
    Notice {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Shell {
        command: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
    },
    TaskResult {
        tasks: Vec<OmoTaskResult>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub role: TurnRole,
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ts: Option<String>,
    pub parts: Vec<ConversationPart>,
}

// ============================================================================
// shared/askQuestions.ts
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedOption {
    pub label: String,
    pub description: Option<String>,
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedQuestion {
    pub header: Option<String>,
    pub question: String,
    pub multi: bool,
    pub recommended: Option<usize>,
    pub options: Vec<AskedOption>,
}

fn is_ask_tool(tool: &str) -> bool {
    matches!(
        tool,
        "ask"
            | "ask_user"
            | "ask_user_question"
            | "request_user_input"
            | "AskUserQuestion"
            | "ask_question"
    )
}

fn optional_text_field(val: Option<&Value>) -> Option<Option<&str>> {
    match val {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.as_str())),
        _ => None,
    }
}

fn strip_recommended_prefix(s: &str) -> (&str, bool) {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| compile_re(&format!(r"(?i)^\(recommended\){JS_WS}+")));
    if let Some(re) = re.as_ref()
        && let Some(m) = re.find(s)
    {
        return (&s[m.end()..], true);
    }
    (s, false)
}

#[must_use]
pub fn asked_questions(tool: &str, args: &Map<String, Value>) -> Option<Vec<AskedQuestion>> {
    if !is_ask_tool(tool) {
        return None;
    }
    if tool == "ask_user" {
        let q = args.get("question").and_then(Value::as_str)?;
        if is_js_blank(q) {
            return None;
        }
        let mut options = Vec::new();
        if let Some(choices_val) = args.get("choices") {
            let choices = choices_val.as_array()?;
            for choice in choices {
                let s = choice.as_str()?;
                if is_js_blank(s) {
                    return None;
                }
                options.push(AskedOption {
                    label: s.to_owned(),
                    description: None,
                    preview: None,
                });
            }
        }
        return Some(vec![AskedQuestion {
            header: None,
            question: q.to_owned(),
            multi: false,
            recommended: None,
            options,
        }]);
    }

    let questions = args.get("questions").and_then(Value::as_array)?;
    if questions.is_empty() {
        return None;
    }
    let mut asked = Vec::with_capacity(questions.len());
    for value in questions {
        let question_obj = value.as_object()?;
        let q = question_obj.get("question").and_then(Value::as_str)?;
        if is_js_blank(q) {
            return None;
        }
        let header_opt = optional_text_field(question_obj.get("header"))?;
        let raw_options = match question_obj.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            _ => return None,
        };
        let mut options = Vec::with_capacity(raw_options.len());
        let mut recommended_index: Option<usize> = None;
        for item in &raw_options {
            if tool == "ask_question"
                && let Some(s) = item.as_str()
            {
                let (lbl, had_prefix) = strip_recommended_prefix(s);
                if is_js_blank(lbl) {
                    return None;
                }
                if had_prefix && recommended_index.is_none() {
                    recommended_index = Some(options.len());
                }
                options.push(AskedOption {
                    label: lbl.to_owned(),
                    description: None,
                    preview: None,
                });
                continue;
            }
            let opt_obj = item.as_object()?;
            let lbl = opt_obj.get("label").and_then(Value::as_str)?;
            if is_js_blank(lbl) {
                return None;
            }
            let desc = optional_text_field(opt_obj.get("description"))?;
            let prev = optional_text_field(opt_obj.get("preview"))?;
            options.push(AskedOption {
                label: lbl.to_owned(),
                description: desc.filter(|s| !s.is_empty()).map(str::to_owned),
                preview: prev.filter(|s| !s.is_empty()).map(str::to_owned),
            });
        }
        let multi = question_obj.get("multi").and_then(Value::as_bool) == Some(true)
            || question_obj.get("multiSelect").and_then(Value::as_bool) == Some(true)
            || question_obj.get("is_multi_select").and_then(Value::as_bool) == Some(true);
        let explicit_rec = question_obj
            .get("recommended")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&idx| idx < options.len());
        asked.push(AskedQuestion {
            header: header_opt.filter(|s| !s.is_empty()).map(str::to_owned),
            question: q.to_owned(),
            multi,
            recommended: explicit_rec.or(recommended_index),
            options,
        });
    }
    Some(asked)
}

// ============================================================================
// server/tool-output.ts
// ============================================================================

pub const TOOL_OUTPUT_CHARS: usize = 4000;
const WHOLE_OUTPUT_CHARS: usize = 16_000;

fn is_whole_output_tool(name: &str) -> bool {
    matches!(name, "create_goal" | "update_goal" | "get_goal")
}

pub fn trim_output(tool: &mut ToolPart, output: &str, ref_id: &str, full_size: Option<usize>) {
    let limit = if is_whole_output_tool(&tool.name) {
        WHOLE_OUTPUT_CHARS
    } else {
        TOOL_OUTPUT_CHARS
    };
    let size = full_size.unwrap_or_else(|| utf16_len(output));
    if size <= limit {
        tool.output = output.to_owned();
        return;
    }
    let prefix = utf16_slice_prefix(output, limit);
    tool.output = format!("{prefix}\n\u{2026} trimmed");
    tool.output_ref = Some(ref_id.to_owned());
    tool.output_size = Some(size);
}

// ============================================================================
// server/codex-images.ts
// ============================================================================

pub use ovis_conversation_and_ledgers::codex_images::{
    MAX_IMAGE_BYTES, image_type, inline_image_type, omp_blob_digest, omp_blob_image_type,
};

#[must_use]
pub fn base64_size(data: &str) -> usize {
    let n = ovis_conversation_and_ledgers::codex_images::base64_size(data);
    if n < 0 { 0 } else { n as usize }
}

// ============================================================================
// server/skill-activity.ts & server/skill-invocations/claude.ts
// ============================================================================

pub use ovis_agent_rules::skill_activity::{
    SkillPromptResult as SkillInvocationResult, invoked_skill, skill_invocation_prompt,
    skill_prompt_message,
};

const CLAUDE_COMMAND_NAMES: &[&str] = &[
    "add-dir",
    "advisor",
    "agents",
    "artifacts",
    "auto-mode-setup",
    "autocompact",
    "autofix-pr",
    "background",
    "branch",
    "btw",
    "bug",
    "cd",
    "chrome",
    "clear",
    "color",
    "compact",
    "config",
    "context",
    "copy",
    "cost",
    "design-login",
    "desktop",
    "diff",
    "effort",
    "exit",
    "export",
    "fast",
    "feedback",
    "focus",
    "fork",
    "goal",
    "heapdump",
    "help",
    "hooks",
    "ide",
    "import",
    "init",
    "insights",
    "install-github-app",
    "install-slack-app",
    "keybindings",
    "list-agents",
    "login",
    "logout",
    "mcp",
    "memory",
    "mobile",
    "model",
    "output-style",
    "passes",
    "permissions",
    "plan",
    "plugin",
    "plugin-authoring",
    "powerup",
    "privacy-settings",
    "radio",
    "rate-limit-options",
    "recap",
    "release-notes",
    "reload-plugins",
    "reload-skills",
    "remote-control",
    "remote-env",
    "rename",
    "resume",
    "review",
    "rewind",
    "sandbox",
    "scroll-speed",
    "security-review",
    "setup-bedrock",
    "setup-vertex",
    "skill-doctor",
    "skills",
    "stats",
    "status",
    "statusline",
    "stickers",
    "stop",
    "subtask",
    "tasks",
    "team-onboarding",
    "teleport",
    "terminal-setup",
    "theme",
    "tui",
    "ultrareview",
    "upgrade",
    "usage",
    "usage-credits",
    "voice",
    "web-setup",
    "workflows",
];

#[must_use]
pub fn claude_command_echo(text: &str) -> Option<(String, SkillActivity)> {
    static ECHO_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = ECHO_RE.get_or_init(|| {
        compile_re(&format!(
            r"(?s)^<command-message>([\p{{L}}\p{{N}}_:-]+)</command-message>{JS_WS}*<command-name>/([\p{{L}}\p{{N}}_:-]+)</command-name>{JS_WS}*<command-args>(.*)</command-args>$"
        ))
    });
    let trimmed = js_trim(text);
    let cap = re.as_ref().and_then(|r| r.captures(trimmed))?;
    let name1 = cap.get(1)?.as_str();
    let name2 = cap.get(2)?.as_str();
    if name1 != name2 || name1.is_empty() || CLAUDE_COMMAND_NAMES.contains(&name1) {
        return None;
    }
    let args = cap.get(3).map_or("", |m| js_trim(m.as_str()));
    let rendered = if args.is_empty() {
        format!("/{name1}")
    } else {
        format!("/{name1} {args}")
    };
    Some((
        rendered,
        SkillActivity {
            name: name1.to_owned(),
            evidence: SkillEvidence::Invocation,
            status: SkillStatus::Requested,
            path: None,
        },
    ))
}

// ============================================================================
// server/claude-subagents.ts (SubagentDetail, TaskNotification, plain, readBytes)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentDetail {
    pub title: Option<String>,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotification {
    pub task_id: String,
    pub tool_use_id: Option<String>,
    pub status: TaskStatus,
    pub summary: String,
    pub result: String,
    pub agent: bool,
}

#[must_use]
pub fn task_notification(content: &str) -> Option<TaskNotification> {
    let n = ovis_claude_subagents::task_notification(content)?;
    let status = match n.status {
        ovis_claude_subagents::TerminalStatus::Completed => TaskStatus::Completed,
        ovis_claude_subagents::TerminalStatus::Failed => TaskStatus::Failed,
        ovis_claude_subagents::TerminalStatus::Cancelled => TaskStatus::Cancelled,
    };
    Some(TaskNotification {
        task_id: n.task_id,
        tool_use_id: n.tool_use_id,
        status,
        summary: n.summary,
        result: n.result,
        agent: n.agent,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainFile {
    pub size: u64,
    pub exact: String,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}:{}", meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> String {
    format!("0:{}", meta.len())
}

#[must_use]
pub fn plain_file(path: &Path) -> Option<PlainFile> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(PlainFile {
        size: meta.len(),
        exact: file_identity(&meta),
    })
}

fn open_nofollow_readonly(path: &Path) -> Option<fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    opts.open(path).ok()
}

#[must_use]
pub fn read_bytes(path: &Path, exact: &str, from: u64, length: usize) -> Option<Vec<u8>> {
    let mut file = open_nofollow_readonly(path)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || file_identity(&meta) != exact {
        return None;
    }
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        let n = file.read(&mut buf[got..]).ok()?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    Some(buf)
}

// ============================================================================
// server/claude-code-mode.ts
// ============================================================================

pub use ovis_agent_rules::claude_code_mode::{
    POLL_TOOL, REPL_TOOL, ReplOutput, repl_dispatched,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplImmediateOutput {
    pub eval: Option<u64>,
    pub output: String,
    pub error: bool,
}

#[must_use]
pub fn repl_deliveries(text: &str, envelope: bool) -> (Vec<ReplOutput>, Vec<String>) {
    let d = ovis_agent_rules::claude_code_mode::repl_deliveries(text, envelope);
    (d.outputs, d.other)
}

#[must_use]
pub fn repl_output(text: &str) -> Option<ReplImmediateOutput> {
    let r = ovis_agent_rules::claude_code_mode::repl_output(text)?;
    Some(ReplImmediateOutput {
        eval: r.eval,
        output: r.output,
        error: r.error,
    })
}

#[must_use]
pub fn virtual_call_output(is_virtual: bool, tool_use_result: Option<&Value>) -> Option<String> {
    if !is_virtual {
        return None;
    }
    let mut obj = Map::new();
    obj.insert("isVirtual".to_string(), Value::Bool(true));
    if let Some(res) = tool_use_result {
        obj.insert("toolUseResult".to_string(), res.clone());
    }
    ovis_agent_rules::claude_code_mode::virtual_call_output(&Value::Object(obj))
}
