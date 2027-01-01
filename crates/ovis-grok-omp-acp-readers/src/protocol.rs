//! Shared Ovis protocol types, 9-engine registry enum, and common reader helpers.

use crate::error::ReaderError;
use crate::js_blank::{is_js_blank, js_trim};
use crate::json_order::{JsonObject, JsonValue, as_record};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

/// Maximum inline image byte size (8 MiB), matching `server/codex-images.ts`.
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Default tool output truncation threshold in characters (matching `server/tool-output.ts`).
pub const TOOL_OUTPUT_CHARS: usize = 4_000;

/// Extended tool output truncation threshold for goal tools (matching `server/tool-output.ts`).
pub const WHOLE_OUTPUT_CHARS: usize = 16_000;

/// The 9 supported engines after pruning unsupported engines (`hermes`, `dsh`, `kiro`, `letta`,
/// `cmd`, `devin`, `omo*`, `muse`, `copilot`, `gjc`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupportedEngine {
    Agy,
    Claude,
    Codex,
    Grok,
    Kimi,
    Omp,
    #[serde(rename = "opencode")]
    OpenCode,
    Pi,
    Zcode,
}

impl SupportedEngine {
    /// All 9 supported engines in canonical alphabetical order.
    pub const ALL: [Self; 9] = [
        Self::Agy,
        Self::Claude,
        Self::Codex,
        Self::Grok,
        Self::Kimi,
        Self::Omp,
        Self::OpenCode,
        Self::Pi,
        Self::Zcode,
    ];

    /// Parses an engine name strictly against the 9 supported engines.
    ///
    /// # Errors
    /// Returns [`ReaderError::UnsupportedEngine`] if `name` is not one of the 9 supported engines.
    pub fn from_name(name: &str) -> Result<Self, ReaderError> {
        match name {
            "agy" => Ok(Self::Agy),
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "grok" => Ok(Self::Grok),
            "kimi" => Ok(Self::Kimi),
            "omp" => Ok(Self::Omp),
            "opencode" => Ok(Self::OpenCode),
            "pi" => Ok(Self::Pi),
            "zcode" => Ok(Self::Zcode),
            other => Err(ReaderError::UnsupportedEngine(other.to_string())),
        }
    }

    /// Returns the canonical lowercase engine identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
            Self::Omp => "omp",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
            Self::Zcode => "zcode",
        }
    }
}

/// Activity state of a Grok / conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Thinking,
    Working,
    Idle,
}

/// Evidence of skill activity on a turn or tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivity {
    pub name: String,
    pub evidence: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// A structured file edit reported by ACP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolEdit {
    pub path: String,
    pub before: String,
    pub after: String,
}

/// An image reference attached to a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    pub media_type: String,
    pub r#ref: String,
}

/// One part inside a [`ConversationTurn`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ConversationPart {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        failed: Option<bool>,
    },
    Thinking {
        text: String,
    },
    Skill {
        skill: SkillActivity,
    },
    Tool {
        name: String,
        summary: String,
        input: String,
        output: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        edits: Option<Vec<ToolEdit>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        skill: Option<SkillActivity>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_ref: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_size: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        images: Option<Vec<ToolImage>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        state: Option<String>,
    },
    Image {
        media_type: String,
        r#ref: String,
    },
}

/// One turn of a structured agent conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub role: String,
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_ts: Option<String>,
    pub parts: Vec<ConversationPart>,
}

/// One step of an ACP plan (`shared/plans.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub label: String,
    pub active: Option<String>,
    pub status: String,
    pub blocked_by: Vec<String>,
    pub owner: Option<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

/// Conversation metadata returned by paged readers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConversationMetadata {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Pagination parameters for conversation history reads.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConversationPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<usize>,
}

/// A recognized conversation page returned by `AcpHistory::page`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognizedConversation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    pub source: String,
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    pub cursor: Option<String>,
    pub history_id: String,
    pub version: String,
}

/// How a slash command matches arguments (`shared/protocol.ts` `CommandForm["match"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandMatch {
    Kind(String),
    Sub { sub: String },
}

impl CommandMatch {
    /// Bare command match (`"bare"`).
    #[must_use]
    pub fn bare() -> Self {
        Self::Kind("bare".to_string())
    }

    /// Non-bare command match (`"other"`).
    #[must_use]
    pub fn other() -> Self {
        Self::Kind("other".to_string())
    }

    /// Subcommand match (`{ sub }`).
    #[must_use]
    pub fn sub(name: impl Into<String>) -> Self {
        Self::Sub { sub: name.into() }
    }
}

/// One way a slash command can be typed and what interaction it requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandForm {
    pub r#match: CommandMatch,
    pub interaction: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
}

impl CommandForm {
    /// Creates a `CommandForm` without a dialog name.
    #[must_use]
    pub fn new(r#match: CommandMatch, interaction: impl Into<String>) -> Self {
        Self {
            r#match,
            interaction: interaction.into(),
            dialog: None,
        }
    }

    /// Creates a `CommandForm` with a dialog name.
    #[must_use]
    pub fn dialog(r#match: CommandMatch, dialog: impl Into<String>) -> Self {
        Self {
            r#match,
            interaction: "dialog".to_string(),
            dialog: Some(dialog.into()),
        }
    }
}

/// Provenance metadata on a [`SlashCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandProvenance {
    pub transport: String,
    pub verified: bool,
}

/// One slash command (or `$`/`@` skill) understood by an agent (`shared/protocol.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forms: Option<Vec<CommandForm>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(rename = "chatPaletteHidden", skip_serializing_if = "Option::is_none")]
    pub chat_palette_hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CommandProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shadows: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Minimal pane identity used by `remember_pane_commands` / `cached_pane_commands`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PaneIdentity {
    pub pane_id: String,
    pub terminal_id: String,
    #[serde(default)]
    pub agent_session: Option<serde_json::Value>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub foreground_cwd: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Computes SHA-256 base64url (unpadded, 43 chars) matching Node's `digest("base64url")`.
#[must_use]
pub fn sha256_base64url(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    URL_SAFE_NO_PAD.encode(digest)
}

/// Computes SHA-256 lowercase hex (64 chars) matching Node's `digest("hex")`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Decodes base64 tolerantly like Node's `Buffer.from(s, "base64")`:
/// strips non-base64 bytes, handles unpadded tails, and returns decoded bytes.
#[must_use]
pub fn decode_base64_lenient(input: &str) -> Vec<u8> {
    // Fast path: standard base64
    if let Ok(bytes) = STANDARD.decode(input.as_bytes()) {
        return bytes;
    }
    // Node's Buffer.from(s, "base64") ignores invalid chars and stops at '=' padding.
    let mut cleaned = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' {
            cleaned.push(b);
        } else if b == b'-' {
            cleaned.push(b'+');
        } else if b == b'_' {
            cleaned.push(b'/');
        }
    }
    let rem = cleaned.len() % 4;
    if rem == 1 {
        cleaned.pop();
    } else if rem == 2 {
        cleaned.push(b'=');
        cleaned.push(b'=');
    } else if rem == 3 {
        cleaned.push(b'=');
    }
    STANDARD.decode(&cleaned).unwrap_or_default()
}

/// Detects raster image MIME type from leading magic bytes (`server/codex-images.ts` `imageType`).
#[must_use]
pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Validates an inline base64 raster image (`server/codex-images.ts` `inlineImageType`).
#[must_use]
pub fn inline_image_type(declared: Option<&str>, data: &str) -> Option<&'static str> {
    let declared = declared?;
    if !matches!(
        declared,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return None;
    }
    let pad = if data.ends_with("==") {
        2
    } else if data.ends_with('=') {
        1
    } else {
        0
    };
    let approx = (data.len() * 3) / 4;
    let size = approx.saturating_sub(pad);
    if size > MAX_IMAGE_BYTES {
        return None;
    }
    // Take up to 16 chars from the head (like JS `data.slice(0, 16)`).
    let head: String = data.chars().take(16).collect();
    let decoded = decode_base64_lenient(&head);
    image_type(&decoded)
}

/// Legacy text representation of structured edits (`shared/edit-output.ts` `legacyEditText`).
#[must_use]
pub fn legacy_edit_text(edits: Option<&[ToolEdit]>) -> String {
    let Some(edits) = edits else {
        return String::new();
    };
    edits
        .iter()
        .map(|edit| {
            format!(
                "--- {}\n{}\n+++ {}\n{}",
                edit.path, edit.before, edit.path, edit.after
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Trims tool output exceeding the per-tool char limit (`server/tool-output.ts` `trimOutput`).
/// Counts UTF-16 code units like JavaScript's `String.prototype.length` and `.slice(0, limit)`.
pub fn trim_output(
    name: &str,
    output: &str,
    r#ref: String,
    full_size: Option<usize>,
) -> (String, Option<String>, Option<usize>) {
    let limit = if matches!(name, "create_goal" | "update_goal" | "get_goal") {
        WHOLE_OUTPUT_CHARS
    } else {
        TOOL_OUTPUT_CHARS
    };
    let utf16_len: usize = output.chars().map(char::len_utf16).sum();
    let size = full_size.unwrap_or(utf16_len);
    if size <= limit {
        return (output.to_string(), None, None);
    }
    let prefix = slice_utf16_prefix(output, limit);
    (format!("{prefix}\n… trimmed"), Some(r#ref), Some(size))
}

/// Slices the first `max_units` UTF-16 code units from `s` (matching JS `s.slice(0, max_units)`).
#[must_use]
pub fn slice_utf16_prefix(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in s.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        units += len;
        end_byte = idx + ch.len_utf8();
    }
    &s[..end_byte]
}

fn non_empty_label(value: Option<&JsonValue>) -> Option<&str> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn asked_question_summaries(tool: &str, input: &JsonObject) -> Option<Vec<String>> {
    if !matches!(
        tool,
        "ask"
            | "ask_user"
            | "ask_user_question"
            | "request_user_input"
            | "AskUserQuestion"
            | "ask_question"
    ) {
        return None;
    }
    if tool == "ask_user" {
        let q = input.get("question")?.as_str()?;
        if is_js_blank(q) {
            return None;
        }
        if let Some(choices) = input.get("choices") {
            let arr = choices.as_array()?;
            if arr.iter().any(|c| c.as_str().is_none_or(is_js_blank)) {
                return None;
            }
        }
        return Some(vec![q.to_string()]);
    }
    let questions = input.get("questions")?.as_array()?;
    if questions.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(questions.len());
    for item in questions {
        let obj = item.as_object()?;
        let q = obj.get("question")?.as_str()?;
        if is_js_blank(q) {
            return None;
        }
        if let Some(h) = obj.get("header")
            && !h.is_null()
            && h.as_str().is_none()
        {
            return None;
        }
        if let Some(raw_opts) = obj.get("options") {
            let opts = raw_opts.as_array()?;
            for opt in opts {
                if tool == "ask_question"
                    && let Some(s) = opt.as_str()
                {
                    let stripped = strip_recommended_prefix(s);
                    if is_js_blank(stripped) {
                        return None;
                    }
                    continue;
                }
                let opt_obj = opt.as_object()?;
                let lbl = opt_obj.get("label")?.as_str()?;
                if is_js_blank(lbl) {
                    return None;
                }
                if let Some(d) = opt_obj.get("description")
                    && !d.is_null()
                    && d.as_str().is_none()
                {
                    return None;
                }
                if let Some(p) = opt_obj.get("preview")
                    && !p.is_null()
                    && p.as_str().is_none()
                {
                    return None;
                }
            }
        }
        out.push(q.to_string());
    }
    Some(out)
}

fn strip_recommended_prefix(s: &str) -> &str {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"(?i)^\(recommended\)\s+").ok())
        .as_ref();
    if let Some(m) = re.and_then(|r| r.find(s)) {
        &s[m.end()..]
    } else {
        s
    }
}

/// Computes the 120-char summary for a tool call (`server/transcript-records.ts` `toolSummary`).
#[must_use]
pub fn tool_summary(name: &str, input: &JsonObject) -> String {
    if name == "task" {
        let items: Vec<JsonObject> = match input.get("tasks").and_then(JsonValue::as_array) {
            Some(arr) => arr.iter().map(|v| as_record(Some(v))).collect(),
            None => vec![input.clone()],
        };
        let titles: Vec<&str> = items
            .iter()
            .filter_map(|item| {
                non_empty_label(item.get("task_summary"))
                    .or_else(|| non_empty_label(item.get("description")))
            })
            .collect();
        if !titles.is_empty() {
            let joined = titles.join(" · ");
            return slice_utf16_prefix(&joined, 120).to_string();
        }
    }
    if name == "subagent"
        && let Some(said) =
            non_empty_label(input.get("label")).or_else(|| non_empty_label(input.get("task")))
    {
        return slice_utf16_prefix(said, 120).to_string();
    }
    if let Some(asked) = asked_question_summaries(name, input) {
        let joined = asked.join(" · ");
        return slice_utf16_prefix(&joined, 120).to_string();
    }
    let said = if input.get("code").and_then(JsonValue::as_str).is_some() {
        non_empty_label(input.get("summary"))
    } else if input.get("command").and_then(JsonValue::as_str).is_some()
        || input.get("prompt").and_then(JsonValue::as_str).is_some()
    {
        non_empty_label(input.get("description"))
    } else {
        None
    };
    if let Some(s) = said {
        return slice_utf16_prefix(s, 120).to_string();
    }
    for key in [
        "command",
        "file_path",
        "notebook_path",
        "path",
        "pattern",
        "description",
        "url",
    ] {
        if let Some(val) = input.get(key)
            && !val.is_null()
        {
            if let Some(s) = val.as_str() {
                return slice_utf16_prefix(s, 120).to_string();
            }
            return name.to_string();
        }
    }
    name.to_string()
}

fn skill_label(value: &str) -> Option<String> {
    let utf16_len: usize = value.chars().map(char::len_utf16).sum();
    if utf16_len == 0
        || utf16_len > 200
        || value.chars().any(|c| matches!(c, '\r' | '\n' | '<' | '>'))
    {
        None
    } else {
        Some(value.to_string())
    }
}

/// Recognizes a `.../SKILL.md` read target (`server/skill-activity.ts` `skillDocument`).
#[must_use]
pub fn skill_document(path: Option<&JsonValue>) -> Option<SkillActivity> {
    let raw = path?.as_str()?;
    let utf16_len: usize = raw.chars().map(char::len_utf16).sum();
    if utf16_len > 4096 || raw.contains('\r') || raw.contains('\n') {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    if !normalized.ends_with("/SKILL.md") {
        return None;
    }
    let parent = posix_dirname(&normalized);
    let base = posix_basename(parent);
    let name = skill_label(base)?;
    if name == "." {
        return None;
    }
    Some(SkillActivity {
        name,
        path: Some(raw.to_string()),
        evidence: "instructions".to_string(),
        status: "loaded".to_string(),
    })
}

fn posix_dirname(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.starts_with('/') { "/" } else { "." };
    }
    match trimmed.rfind('/') {
        Some(0) => "/",
        Some(idx) => {
            let prefix = trimmed[..idx].trim_end_matches('/');
            if prefix.is_empty() { "/" } else { prefix }
        }
        None => ".",
    }
}

fn posix_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

/// Detects Grok 1.0.67's `displayAsSkill` prompt chunk (`server/skill-invocations/grok.ts`).
#[must_use]
pub fn grok_prompt_skill(content: Option<&JsonValue>) -> Option<SkillActivity> {
    let meta = as_record(content.and_then(|c| c.get("_meta")));
    if meta.get("displayAsSkill").and_then(JsonValue::as_bool) != Some(true) {
        return None;
    }
    let display_text = meta.get("displayText")?.as_str()?;
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"^/([\p{L}\p{N}_.:-]{1,200})(?:\s|$)").ok())
        .as_ref();
    let caps = re?.captures(display_text)?;
    let name = caps.get(1)?.as_str().to_string();
    Some(SkillActivity {
        name,
        evidence: "invocation".to_string(),
        status: "requested".to_string(),
        path: None,
    })
}

/// Computes `answerVersion` matching `server/conversation-shared.ts`.
#[must_use]
pub fn answer_version_with_salt(salt: &str, key: &str, signature: &str) -> String {
    let payload = format!("{salt}\0{key}\0{signature}");
    let encoded = sha256_base64url(payload.as_bytes());
    encoded.chars().take(22).collect()
}

/// Default process-scoped salt for [`answer_version`].
#[must_use]
pub fn default_process_version() -> &'static str {
    static SALT: OnceLock<String> = OnceLock::new();
    SALT.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        sha256_hex(format!("ovis-rust-{pid}-{now}").as_bytes())
    })
}

/// Computes `answerVersion` using the process-scoped salt.
#[must_use]
pub fn answer_version(key: &str, signature: &str) -> String {
    answer_version_with_salt(default_process_version(), key, signature)
}

/// Formats a millisecond Unix timestamp identically to JS `new Date(ms).toISOString()`.
/// Returns `None` if `!ms.is_finite()` or `ms.abs() > 8.64e15`.
#[must_use]
pub fn format_iso_ms(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > 8.64e15 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    let total_ms = ms.trunc() as i64;
    let secs = total_ms.div_euclid(1_000);
    let millis = total_ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (exact Gregorian calendar, works for negative years too).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };

    if (0..=9999).contains(&year) {
        Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else if year < 0 {
        let abs_y = year.unsigned_abs();
        Some(format!(
            "-{abs_y:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    } else {
        Some(format!(
            "+{year:06}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
        ))
    }
}
