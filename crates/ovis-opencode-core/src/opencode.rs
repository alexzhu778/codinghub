//! 1:1 Rust port of `ovis/server/opencode.ts`.
//!
//! Reads OpenCode v2 (`session_v2` / `session_message` / `session_part` / `blob`) and v1
//! (`session` / `message` / `part`) sessions through an injectable [`OpenCodeStoreProvider`],
//! with zero C dependencies, zero external processes, and deterministic caching.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use indexmap::IndexMap;
use js_blank::{is_js_blank, js_trim};
use ovis_claude_transcript::stubs::{
    ConversationPart, ConversationTurn, OmoTaskResult, SkillActivity, SkillEvidence, SkillStatus,
    TaskStatus, TextPhase, ToolImage, ToolPart, ToolState, TurnRole, trim_output,
};
use ovis_claude_transcript::transcript_records::{MAX_TURNS, OMO_TASK_RESULT_MAX, tool_summary};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_herdr_client::PaneProcessInfo;
use ovis_outcome::format_iso_date;
use ovis_pane_state::HerdrPane;
use ovis_pane_state::start_screen::opencode_start_screen_unused;
use ovis_skills_scanner::walk::{parse_jsonc, read_config_text};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::OpenCodeError;
use crate::store::{
    OpenCodeStore, OpenCodeStoreProvider, OpencodeRowSize, RowMeta, StoreError, StoreFlavor,
};

/// `agent_session.source` when the session is only the one last seen on the pane's screen (`#5423`).
pub const OPENCODE_LAST_SEEN_SOURCE: &str = "ovis:opencode-last-seen";

/// Maximum prompts per page (`MAX_TURNS / 2 = 50`).
pub const MAX_PAGE_PROMPTS: usize = MAX_TURNS / 2;

/// Default byte window for paging (`16 MiB`).
pub const OPENCODE_WINDOW_BYTES: usize = 16 * 1024 * 1024;

/// Maximum UTF-16 length for shell/synthetic notice text before trimming.
pub const NOTICE_CHARS: usize = 16_000;

/// Default busy timeout (ms) when opening a store.
pub const BUSY_TIMEOUT_MS: u64 = 250;

/// Maximum rows allowed when loading an OpenCode 1.x session.
pub const MAX_V1_ROWS: i64 = 10_000;

/// Maximum bytes allowed when loading an OpenCode 1.x session (`4 * OPENCODE_WINDOW_BYTES`).
pub const MAX_V1_BYTES: usize = 4 * OPENCODE_WINDOW_BYTES;

/// Threshold for re-parsing small split assistant rows on `event_sequence` bump (`256 KiB`).
const SMALL_SPLIT_REPARSE_BYTES: usize = 256 * 1024;

// ---------------------------------------------------------------------------
// Cached regexes
// ---------------------------------------------------------------------------

fn cached_regex<'a>(cell: &'a OnceLock<Option<Regex>>, pattern: &str) -> Option<&'a Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

pub fn session_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^ses_[A-Za-z0-9]{1,64}$")
}

pub fn message_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^msg_[A-Za-z0-9]{1,64}(?:_\d{1,12}){0,8}$")
}

pub fn opencode_tool_ref_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(msg_[A-Za-z0-9]{1,64}(?:_\d{1,12}){0,8}):(\d{1,4})$",
    )
}

pub fn opencode_image_ref_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^opencode:(msg_[A-Za-z0-9]{1,64}(?:_\d{1,12}){0,8}):(\d{1,3})$",
    )
}

fn media_ref_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?i)^media:([0-9a-f]{64})$")
}

fn data_uri_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?s)^data:([\w.+/-]+);base64,(.*)$")
}

fn default_title_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"^(?:New session|Child session) - \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$",
    )
}

fn skill_invocation_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?s)^.*\n\nBase directory for this skill: ([^\r\n]+)\r?\nRelative paths in this skill \(e\.g\., scripts/, references/\) are relative to this base directory\.\r?\n\r?\n(.*)$",
    )
}

fn skill_dir_name_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^[a-z0-9]+(-[a-z0-9]+)*$")
}

fn unwrap_shell_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?s)^<shell\b[^>]*>\n?(.*?)\n*</shell>\s*$")
}

fn unwrap_subagent_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?s)^<subagent\b[^>]*>\n?(.*?)\n*</subagent>\s*$")
}

fn is_image_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// Validates whether `id` matches OpenCode's session ID pattern.
#[must_use]
pub fn is_valid_session_id(id: &str) -> bool {
    session_id_re().is_some_and(|re| re.is_match(id))
}

/// Validates whether `id` matches OpenCode's message ID pattern.
#[must_use]
pub fn is_valid_message_id(id: &str) -> bool {
    message_id_re().is_some_and(|re| re.is_match(id))
}

// ---------------------------------------------------------------------------
// JS-faithful string / value helpers
// ---------------------------------------------------------------------------

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn utf16_slice_prefix(s: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        units += len;
        end = idx + ch.len_utf8();
    }
    s[..end].to_owned()
}

fn record_map(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn text_val(value: Option<&Value>) -> Option<String> {
    let s = value.and_then(Value::as_str)?;
    if is_js_blank(s) {
        None
    } else {
        Some(s.to_owned())
    }
}

fn count_val(value: Option<&Value>) -> u64 {
    let Some(v) = value else {
        return 0;
    };
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(n) = v.as_i64() {
        return if n > 0 { n as u64 } else { 0 };
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return f as u64;
    }
    0
}

fn iso_val(value: Option<&Value>) -> Option<String> {
    let v = value?;
    let ms = if let Some(n) = v.as_i64() {
        if n > 0 { Some(n) } else { None }
    } else if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            Some(f.trunc() as i64)
        } else {
            None
        }
    } else {
        None
    }?;
    Some(format_iso_date(ms))
}

fn skill_name_val(value: Option<&Value>) -> Option<String> {
    let s = value.and_then(Value::as_str)?;
    let len = utf16_len(s);
    if len == 0 || len > 200 || s.contains(['\r', '\n', '<', '>']) {
        None
    } else {
        Some(s.to_owned())
    }
}

fn cut_notice(value: &str) -> String {
    if utf16_len(value) > NOTICE_CHARS {
        format!(
            "{}\n\u{2026} trimmed",
            utf16_slice_prefix(value, NOTICE_CHARS)
        )
    } else {
        value.to_owned()
    }
}

fn unwrap_tag(body: &str) -> String {
    let trimmed = js_trim(body);
    if let Some(caps) = unwrap_shell_re().and_then(|re| re.captures(trimmed))
        && let Some(m) = caps.get(1)
    {
        return js_trim(m.as_str()).to_owned();
    }
    if let Some(caps) = unwrap_subagent_re().and_then(|re| re.captures(trimmed))
        && let Some(m) = caps.get(1)
    {
        return js_trim(m.as_str()).to_owned();
    }
    js_trim(body).to_owned()
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn format_radix_36(mut n: i64) -> String {
    if n == 0 {
        return "0".to_owned();
    }
    let negative = n < 0;
    let mut v = n.unsigned_abs();
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    while v > 0 {
        let idx = (v % 36) as usize;
        buf.push(DIGITS[idx] as char);
        v /= 36;
    }
    if negative {
        buf.push('-');
    }
    n = 0;
    let _ = n;
    buf.into_iter().rev().collect()
}

fn format_opt_i64(v: Option<i64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

fn parse_data(raw: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let cleaned: String = input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&cleaned) {
        return bytes;
    }
    let no_pad = cleaned.trim_end_matches('=');
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(no_pad)
        .unwrap_or_default()
}

fn normalize_path(base: &Path, target: &str) -> String {
    let joined = if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        base.join(target)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Public pure helpers (paths, sessions, tabs, skill invocation, title)
// ---------------------------------------------------------------------------

/// Resolves OpenCode's SQLite database path from `env` and `home` (`opencodeDatabasePath`).
///
/// Returns `None` when `OPENCODE_DB == ":memory:"`.
#[must_use]
pub fn opencode_database_path(env: &HashMap<String, String>, home: &str) -> Option<String> {
    let named = env.get("OPENCODE_DB").map(String::as_str);
    if named == Some(":memory:") {
        return None;
    }
    let data_root = env
        .get("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".local").join("share"));
    let data = data_root.join("opencode");
    match named.filter(|s| !s.is_empty()) {
        Some(n) => Some(normalize_path(&data, n)),
        None => Some(data.join("opencode.db").to_string_lossy().into_owned()),
    }
}

/// The session a pane's OpenCode shows, or last showed (`OPENCODE_LAST_SEEN_SOURCE`): what Chat reads.
#[must_use]
pub fn opencode_session_id(pane: &HerdrPane) -> Option<String> {
    let session = pane.agent_session.as_ref()?;
    if session.agent != "opencode"
        || (session.source != "herdr:opencode" && session.source != OPENCODE_LAST_SEEN_SOURCE)
        || session.kind != "id"
        || !is_valid_session_id(&session.value)
    {
        return None;
    }
    Some(session.value.clone())
}

/// The session a pane's OpenCode shows now, never only the one last seen there.
#[must_use]
pub fn opencode_session_on_screen(pane: &HerdrPane) -> Option<String> {
    if pane.agent_session.as_ref().map(|s| s.source.as_str()) == Some("herdr:opencode") {
        opencode_session_id(pane)
    } else {
        None
    }
}

/// Whether OpenCode 2's TUI keeps its session tabs on (`opencodeTabsOn`).
///
/// Reads `OPENCODE_CLI_CONFIG_CONTENT` overlaid on `<XDG_CONFIG_HOME|home/.config>/opencode/cli.json`.
#[must_use]
pub fn opencode_tabs_on(env: &HashMap<String, String>, home: &str) -> bool {
    opencode_tabs_on_with_reader(env, home, |path| {
        read_config_text(Path::new(path), 65_536).ok()
    })
}

/// Injectable variant of [`opencode_tabs_on`] allowing custom file reading in tests.
pub fn opencode_tabs_on_with_reader<F>(
    env: &HashMap<String, String>,
    home: &str,
    read_file: F,
) -> bool
where
    F: FnOnce(&str) -> Option<String>,
{
    let mode_of = |raw: &str| -> Option<String> {
        let parsed = parse_jsonc(raw).ok()?;
        let tabs = record_map(parsed.get("tabs"));
        if let Some(m) = tabs.get("mode")
            && !m.is_null()
        {
            return m.as_str().map(str::to_owned);
        }
        tabs.get("enabled")
            .map(|e| if js_truthy(e) { "on" } else { "off" }.to_owned())
    };

    let overlay_mode = env
        .get("OPENCODE_CLI_CONFIG_CONTENT")
        .and_then(|s| mode_of(s));

    let mode = overlay_mode
        .or_else(|| {
            let cfg_home = env
                .get("XDG_CONFIG_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    let h = env
                        .get("HOME")
                        .filter(|s| !s.is_empty())
                        .map(String::as_str)
                        .unwrap_or(home);
                    PathBuf::from(h).join(".config")
                });
            let path = cfg_home.join("opencode").join("cli.json");
            let text = read_file(&path.to_string_lossy())?;
            mode_of(&text)
        })
        .unwrap_or_else(|| "auto".to_owned());

    let in_herdr = env.get("HERDR_ENV").map(String::as_str) == Some("1");
    let in_hc = env.get("HC_TERMINAL_ID").is_some_and(|s| !s.is_empty());
    mode == "on" || (mode == "auto" && !in_herdr && !in_hc)
}

/// Collapses OpenCode 1.17.15's recorded skill command expansion back to `/<name> [args]`.
#[must_use]
pub fn opencode_skill_invocation(prompt: &str) -> String {
    let Some(caps) = skill_invocation_re().and_then(|re| re.captures(prompt)) else {
        return prompt.to_owned();
    };
    let Some(base_dir) = caps.get(1).map(|m| m.as_str()) else {
        return prompt.to_owned();
    };
    let normalized = base_dir.replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or("");
    if name.is_empty()
        || name.len() > 64
        || !skill_dir_name_re().is_some_and(|re| re.is_match(name))
    {
        return prompt.to_owned();
    }
    let args = caps.get(2).map_or("", |m| m.as_str());
    if args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    }
}

/// Terminal title OpenCode's TUI sets for a session (`opencodeTerminalTitle`).
#[must_use]
pub fn opencode_terminal_title(title: &str) -> String {
    if utf16_len(title) > 40 {
        format!("OC | {}\u{2026}", utf16_slice_prefix(title, 37))
    } else {
        format!("OC | {title}")
    }
}

/// Stable cache key combining store path and session ID (`opencodeReadKey`).
#[must_use]
pub fn opencode_read_key(path: &str, session_id: &str) -> String {
    format!("{path}\0{session_id}")
}

// ---------------------------------------------------------------------------
// Fresh session detection (#3600)
// ---------------------------------------------------------------------------

/// Injectable host boundary for [`opencode_fresh_session`].
pub trait FreshSessionHost {
    /// Returns foreground processes for `pane_id`.
    fn pane_process_info(&mut self, pane_id: &str) -> Option<PaneProcessInfo>;
    /// Returns an immutable start identity token for `pid` (e.g., process start ticks).
    fn process_start_identity(&self, pid: i64) -> Option<i64>;
    /// Returns a conservative lower bound (epoch ms) for when `pid` started.
    fn process_start_lower_bound(&self, pid: i64) -> Option<i64>;
    /// Checks whether `path` is an existing directory.
    fn is_directory(&self, path: &str) -> bool;
    /// Resolves symlinks for `path` (best-effort).
    fn realpath(&self, path: &str) -> Option<String>;
}

fn is_no_session_flag(word: &str) -> bool {
    matches!(word, "--standalone" | "--auto" | "--print-logs")
}

/// Extracts the working directory of an OpenCode TUI started without session-opening flags.
pub fn no_session_folder<F>(argv: Option<&[String]>, cwd: Option<&str>, is_dir: F) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    let argv = argv?;
    let cwd = cwd.filter(|s| !s.is_empty())?;
    let program = argv
        .iter()
        .position(|w| Path::new(w).file_name().and_then(|n| n.to_str()) == Some("opencode"))?;
    let mut folder: Option<String> = None;
    let mut index = program + 1;
    while index < argv.len() {
        let word = argv[index].as_str();
        if is_no_session_flag(word) || word.starts_with("--log-level=") {
            index += 1;
            continue;
        }
        if word == "--log-level" && index + 1 < argv.len() {
            index += 2;
            continue;
        }
        if word.starts_with('-') || folder.is_some() {
            return None;
        }
        let resolved = normalize_path(Path::new(cwd), word);
        if !is_dir(&resolved) {
            return None;
        }
        folder = Some(resolved);
        index += 1;
    }
    Some(folder.unwrap_or_else(|| cwd.to_owned()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NoSessionProc {
    pid: i64,
    identity: i64,
    folder: String,
}

fn no_session_processes(
    pane_id: &str,
    host: &mut dyn FreshSessionHost,
) -> Option<Vec<NoSessionProc>> {
    let info = host.pane_process_info(pane_id)?;
    let mut found = Vec::new();
    for entry in info
        .foreground_processes
        .iter()
        .filter(|c| c.name == "opencode")
    {
        let folder = no_session_folder(entry.argv.as_deref(), entry.cwd.as_deref(), |p| {
            host.is_directory(p)
        })?;
        let pid = i64::try_from(entry.pid).ok()?;
        let identity = if pid > 1 {
            host.process_start_identity(pid)?
        } else {
            return None;
        };
        found.push(NoSessionProc {
            pid,
            identity,
            folder,
        });
    }
    if found.is_empty() {
        return None;
    }
    found.sort_by_key(|p| p.pid);
    Some(found)
}

/// Identifies an OpenCode pane sitting unused at its home screen before its first prompt (`#3600`).
pub fn opencode_fresh_session(
    pane_id: &str,
    pane_cwd: Option<&str>,
    screen: &str,
    store_path: Option<&str>,
    provider: &dyn OpenCodeStoreProvider,
    host: &mut dyn FreshSessionHost,
) -> Option<String> {
    let store_path = store_path?;
    if !opencode_start_screen_unused(screen) {
        return None;
    }
    let processes = no_session_processes(pane_id, host)?;
    let mut min_start: Option<i64> = None;
    for p in &processes {
        let started = host.process_start_lower_bound(p.pid)?;
        min_start = Some(min_start.map_or(started, |cur| cur.min(started)));
    }
    let min_start = min_start?;

    let mut folder_set = HashSet::new();
    let mut folders = Vec::new();
    for candidate in pane_cwd
        .into_iter()
        .chain(processes.iter().map(|p| p.folder.as_str()))
    {
        if candidate.is_empty() {
            continue;
        }
        if folder_set.insert(candidate.to_owned()) {
            folders.push(candidate.to_owned());
        }
        if let Some(real) = host.realpath(candidate)
            && folder_set.insert(real.clone())
        {
            folders.push(real);
        }
    }

    if provider.exists(store_path) {
        let store = provider.open(store_path, BUSY_TIMEOUT_MS).ok()?;
        let begun = store.v2_has_session_since(&folders, min_start).ok()?;
        if begun {
            return None;
        }
    }

    let key_of = |list: &[NoSessionProc]| -> String {
        list.iter()
            .map(|e| format!("{}:{}", e.pid, e.identity))
            .collect::<Vec<_>>()
            .join(",")
    };
    let first_key = key_of(&processes);
    let again = no_session_processes(pane_id, host)?;
    if key_of(&again) == first_key {
        Some(format!("unwritten:opencode:{pane_id}:{first_key}"))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Record & Turn conversion
// ---------------------------------------------------------------------------

/// Intermediate parsed record from an OpenCode `session_message` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum OpencodeRecord {
    User {
        ts: Option<String>,
        parts: Vec<ConversationPart>,
    },
    Assistant {
        ts: Option<String>,
        end: Option<String>,
        parts: Vec<ConversationPart>,
        stop: bool,
    },
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowImage {
    Inline {
        media_type: String,
        data: String,
    },
    Blob {
        media_type: String,
        blob_hash: String,
    },
}

impl RowImage {
    fn media_type(&self) -> &str {
        match self {
            Self::Inline { media_type, .. } | Self::Blob { media_type, .. } => media_type,
        }
    }
}

fn row_images<F>(
    row_type: &str,
    data: &Map<String, Value>,
    has_blob_ref: Option<&F>,
) -> Vec<RowImage>
where
    F: Fn(&str) -> bool,
{
    let mut images = Vec::new();
    let mut add = |value: &Value| {
        let file = record_map(Some(value));
        let uri_caps = file
            .get("uri")
            .and_then(Value::as_str)
            .and_then(|u| data_uri_re().and_then(|re| re.captures(u)));
        let media_type = uri_caps
            .as_ref()
            .and_then(|c| c.get(1).map(|m| m.as_str()))
            .or_else(|| file.get("mime").and_then(Value::as_str));
        let base64 = uri_caps
            .as_ref()
            .and_then(|c| c.get(2).map(|m| m.as_str()))
            .or_else(|| {
                let source = record_map(file.get("source"));
                if source.get("type").and_then(Value::as_str) == Some("inline") {
                    file.get("data").and_then(Value::as_str)
                } else {
                    None
                }
            });
        if let (Some(mt), Some(b64)) = (media_type, base64)
            && is_image_type(mt)
            && !b64.is_empty()
        {
            images.push(RowImage::Inline {
                media_type: mt.to_owned(),
                data: b64.to_owned(),
            });
            return;
        }
        if let Some(check_blob) = has_blob_ref
            && let Some(uri) = file.get("uri").and_then(Value::as_str)
            && let Some(caps) = media_ref_re().and_then(|re| re.captures(uri))
            && let Some(raw_hash) = caps.get(1).map(|m| m.as_str())
        {
            let hash = raw_hash.to_ascii_lowercase();
            if let Some(mime) = file.get("mime").and_then(Value::as_str)
                && is_image_type(mime)
                && check_blob(&hash)
            {
                images.push(RowImage::Blob {
                    media_type: mime.to_owned(),
                    blob_hash: hash,
                });
            }
        }
    };

    if row_type == "user"
        && let Some(files) = data.get("files").and_then(Value::as_array)
    {
        for f in files {
            add(f);
        }
    }
    if row_type == "assistant"
        && let Some(content) = data.get("content").and_then(Value::as_array)
    {
        for val in content {
            let block = record_map(Some(val));
            if block.get("type").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            let state = record_map(block.get("state"));
            if let Some(items) = state.get("content").and_then(Value::as_array) {
                for item in items {
                    if item.get("type").and_then(Value::as_str) == Some("file") {
                        add(item);
                    }
                }
            }
        }
    }
    images
}

fn tool_text(state: &Map<String, Value>, name: &str) -> String {
    if state.get("status").and_then(Value::as_str) == Some("error") {
        let err = record_map(state.get("error"));
        return text_val(err.get("message")).unwrap_or_default();
    }
    let output = state
        .get("content")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let item = v.as_object()?;
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        item.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if name == "subagent" {
        unwrap_tag(&output)
    } else {
        output
    }
}

fn tool_state(status: Option<&Value>) -> Option<ToolState> {
    match status.and_then(Value::as_str) {
        Some("pending" | "streaming" | "running") => Some(ToolState::Pending),
        Some("completed") => Some(ToolState::Ok),
        Some("error") => Some(ToolState::Error),
        _ => None,
    }
}

fn tool_skill(
    name: &str,
    input: &Map<String, Value>,
    status: Option<&Value>,
) -> Option<SkillActivity> {
    if name != "skill" {
        return None;
    }
    let skill = skill_name_val(input.get("id")).or_else(|| skill_name_val(input.get("name")))?;
    let st = match status.and_then(Value::as_str) {
        Some("completed") => SkillStatus::Loaded,
        Some("error") => SkillStatus::Failed,
        _ => SkillStatus::Requested,
    };
    Some(SkillActivity {
        name: skill,
        evidence: SkillEvidence::Invocation,
        status: st,
        path: None,
    })
}

/// Converts one OpenCode `session_message` row into an [`OpencodeRecord`] (`opencodeRecord`).
pub fn opencode_record<F>(
    id: &str,
    row_type: &str,
    data: &Map<String, Value>,
    has_blob_ref: Option<&F>,
) -> Option<OpencodeRecord>
where
    F: Fn(&str) -> bool,
{
    let time = record_map(data.get("time"));
    if row_type == "user" {
        let mut parts: Vec<ConversationPart> = row_images(row_type, data, has_blob_ref)
            .into_iter()
            .enumerate()
            .map(|(index, img)| ConversationPart::Image {
                media_type: img.media_type().to_owned(),
                ref_id: format!("opencode:{id}:{index}"),
            })
            .collect();
        let metadata = record_map(data.get("metadata"));
        let display = text_val(metadata.get("displayText"));
        let raw = text_val(data.get("text"));
        let prompt = display.or_else(|| raw.map(|r| opencode_skill_invocation(&r)));
        if let Some(p) = prompt {
            parts.push(ConversationPart::Text {
                text: p,
                phase: None,
                failed: None,
            });
        }
        if let Some(skills) = data.get("skills").and_then(Value::as_array) {
            for s in skills {
                let s_obj = record_map(Some(s));
                if let Some(name) =
                    skill_name_val(s_obj.get("name")).or_else(|| skill_name_val(s_obj.get("id")))
                {
                    parts.push(ConversationPart::Skill {
                        skill: SkillActivity {
                            name,
                            evidence: SkillEvidence::Instructions,
                            status: SkillStatus::Loaded,
                            path: None,
                        },
                    });
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        return Some(OpencodeRecord::User {
            ts: iso_val(time.get("created")),
            parts,
        });
    }

    if row_type == "assistant" {
        let mut parts = Vec::new();
        let mut image_idx = 0usize;
        if let Some(content) = data.get("content").and_then(Value::as_array) {
            for (index, val) in content.iter().enumerate() {
                let block = record_map(Some(val));
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = text_val(block.get("text")) {
                            parts.push(ConversationPart::Text {
                                text: t,
                                phase: None,
                                failed: None,
                            });
                        }
                    }
                    Some("reasoning") => {
                        if let Some(t) = text_val(block.get("text")) {
                            parts.push(ConversationPart::Thinking { text: t });
                        }
                    }
                    Some("tool") => {
                        let Some(name) = block.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let state = record_map(block.get("state"));
                        let input = record_map(state.get("input"));
                        let skill = tool_skill(name, &input, state.get("status"));
                        let raw_summary = tool_summary(name, &input);
                        let summary = if let Some(ref sk) = skill {
                            sk.name.clone()
                        } else if raw_summary == name
                            && let Some(q) = input.get("query").and_then(Value::as_str)
                        {
                            utf16_slice_prefix(q, 120)
                        } else {
                            raw_summary
                        };
                        let input_str = serde_json::to_string_pretty(&Value::Object(input))
                            .unwrap_or_else(|_| "{}".to_owned());
                        let mut part = ToolPart {
                            name: name.to_owned(),
                            summary,
                            input: input_str,
                            output: String::new(),
                            error: None,
                            skill,
                            output_ref: None,
                            output_size: None,
                            images: None,
                            call_id: text_val(block.get("id")),
                            state: tool_state(state.get("status")),
                        };
                        let out_text = tool_text(&state, name);
                        trim_output(&mut part, &out_text, &format!("{id}:{index}"), None);
                        let exit_nonzero = record_map(state.get("metadata"))
                            .get("exit")
                            .and_then(Value::as_f64)
                            .is_some_and(|e| e != 0.0);
                        if state.get("status").and_then(Value::as_str) == Some("error")
                            || exit_nonzero
                        {
                            part.error = Some(true);
                        }
                        let has_files =
                            state
                                .get("content")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| {
                                    arr.iter().any(|item| {
                                        item.get("type").and_then(Value::as_str) == Some("file")
                                    })
                                });
                        if has_files {
                            let mut synthetic = Map::new();
                            synthetic.insert("content".to_owned(), Value::Array(vec![val.clone()]));
                            let shown = row_images("assistant", &synthetic, has_blob_ref);
                            if !shown.is_empty() {
                                let imgs = shown
                                    .into_iter()
                                    .map(|found| {
                                        let cur = image_idx;
                                        image_idx += 1;
                                        ToolImage {
                                            media_type: found.media_type().to_owned(),
                                            ref_id: format!("opencode:{id}:{cur}"),
                                        }
                                    })
                                    .collect();
                                part.images = Some(imgs);
                            }
                        }
                        parts.push(ConversationPart::Tool(part));
                    }
                    _ => {}
                }
            }
        }
        let error = record_map(data.get("error"));
        if error.get("type").and_then(Value::as_str) != Some("aborted")
            && let Some(msg) = text_val(error.get("message"))
        {
            parts.push(ConversationPart::Text {
                text: format!("Error: {msg}"),
                phase: None,
                failed: None,
            });
        }
        let end = iso_val(time.get("completed"))
            .or_else(|| iso_val(time.get("streamed")))
            .or_else(|| iso_val(time.get("created")));
        return Some(OpencodeRecord::Assistant {
            ts: iso_val(time.get("created")),
            end,
            parts,
            stop: data.get("finish").and_then(Value::as_str) == Some("stop"),
        });
    }

    if row_type == "idle" {
        return Some(OpencodeRecord::Idle);
    }

    if row_type == "shell"
        && let Some(command) = data.get("command").and_then(Value::as_str)
    {
        let output_obj = record_map(data.get("output"));
        let printed = match output_obj.get("output").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => {
                let stripped = s.trim_end_matches(['\r', '\n']);
                format!("\n{stripped}")
            }
            _ => String::new(),
        };
        return Some(OpencodeRecord::User {
            ts: iso_val(time.get("created")),
            parts: vec![ConversationPart::Notice {
                text: cut_notice(&format!("$ {command}{printed}")),
                source: Some("shell".to_owned()),
            }],
        });
    }

    if row_type == "synthetic" {
        let metadata = record_map(data.get("metadata"));
        if metadata.get("source").and_then(Value::as_str) == Some("shell")
            && !metadata.contains_key("jobID")
        {
            return None;
        }
        let body = data
            .get("text")
            .and_then(Value::as_str)
            .map(unwrap_tag)
            .unwrap_or_default();
        let label = text_val(data.get("description")).map(|s| js_trim(&s).to_owned());
        if metadata.get("source").and_then(Value::as_str) == Some("subagent") {
            let agent = text_val(metadata.get("agent")).map(|s| js_trim(&s).to_owned());
            let status = match metadata.get("state").and_then(Value::as_str) {
                Some("error") => TaskStatus::Failed,
                Some("cancelled") => TaskStatus::Cancelled,
                _ => TaskStatus::Completed,
            };
            let title = label
                .or_else(|| agent.clone())
                .unwrap_or_else(|| "subagent".to_owned());
            let body_len = utf16_len(&body);
            let result = utf16_slice_prefix(&body, OMO_TASK_RESULT_MAX);
            let result_cut = (body_len > OMO_TASK_RESULT_MAX).then_some(true);
            return Some(OpencodeRecord::User {
                ts: iso_val(time.get("created")),
                parts: vec![ConversationPart::TaskResult {
                    tasks: vec![OmoTaskResult {
                        id: text_val(metadata.get("childID")).unwrap_or_else(|| id.to_owned()),
                        title,
                        agent,
                        model: None,
                        status,
                        duration_ms: None,
                        turns: None,
                        tool_calls: None,
                        tokens: None,
                        result,
                        result_cut,
                    }],
                }],
            });
        }
        let shown = match (label, body.is_empty()) {
            (Some(lbl), false) if body != lbl => format!("{lbl}\n{body}"),
            (Some(lbl), _) => lbl,
            (None, _) => body,
        };
        if shown.is_empty() {
            return None;
        }
        let source = text_val(metadata.get("source"))
            .or_else(|| text_val(metadata.get("notice")))
            .unwrap_or_else(|| "synthetic".to_owned());
        return Some(OpencodeRecord::User {
            ts: iso_val(time.get("created")),
            parts: vec![ConversationPart::Notice {
                text: cut_notice(&shown),
                source: Some(source),
            }],
        });
    }

    if row_type == "compaction"
        && data.get("status").and_then(Value::as_str) == Some("completed")
        && let Some(summary) = text_val(data.get("summary"))
    {
        return Some(OpencodeRecord::User {
            ts: iso_val(time.get("created")),
            parts: vec![ConversationPart::Compact {
                text: summary,
                tokens_before: None,
                tokens_after: None,
                tokens_saved: None,
            }],
        });
    }

    None
}

/// Convenience wrapper for [`opencode_record`] without a blob_ref checker.
#[must_use]
pub fn opencode_record_inline(
    id: &str,
    row_type: &str,
    data: &Map<String, Value>,
) -> Option<OpencodeRecord> {
    let none: Option<&fn(&str) -> bool> = None;
    opencode_record(id, row_type, data, none)
}

/// Folds consecutive assistant model steps into single turns until `idle` or `stop` (`opencodeTurns`).
#[must_use]
pub fn opencode_turns(records: &[Option<OpencodeRecord>]) -> Vec<ConversationTurn> {
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut settled = false;
    for entry in records {
        let Some(rec) = entry else {
            continue;
        };
        match rec {
            OpencodeRecord::Idle => {
                settled = true;
            }
            OpencodeRecord::User { ts, parts } => {
                turns.push(ConversationTurn {
                    role: TurnRole::User,
                    ts: ts.clone(),
                    end_ts: None,
                    parts: parts.clone(),
                });
                settled = false;
            }
            OpencodeRecord::Assistant {
                ts,
                end,
                parts,
                stop,
            } => {
                let need_new = match turns.last() {
                    Some(last) => last.role != TurnRole::Assistant || settled,
                    None => true,
                };
                if need_new {
                    turns.push(ConversationTurn {
                        role: TurnRole::Assistant,
                        ts: ts.clone(),
                        end_ts: None,
                        parts: Vec::new(),
                    });
                }
                if let Some(turn) = turns.last_mut() {
                    let last_idx = parts.len().saturating_sub(1);
                    for (idx, part) in parts.iter().enumerate() {
                        if *stop
                            && idx == last_idx
                            && let ConversationPart::Text { text, failed, .. } = part
                        {
                            turn.parts.push(ConversationPart::Text {
                                text: text.clone(),
                                phase: Some(TextPhase::FinalAnswer),
                                failed: *failed,
                            });
                        } else {
                            turn.parts.push(part.clone());
                        }
                    }
                    if let Some(end_ts) = end {
                        turn.end_ts = Some(end_ts.clone());
                    }
                }
                settled = *stop;
            }
        }
    }
    turns.into_iter().filter(|t| !t.parts.is_empty()).collect()
}

/// Computes the starting sequence number for a page by walking rows in descending order (`pageStart`).
#[must_use]
pub fn page_start<'a, I>(rows: I, floor: i64, widen: bool, window: usize, max_prompts: usize) -> i64
where
    I: IntoIterator<Item = &'a RowMeta>,
{
    let mut bytes = 0usize;
    let mut prompts = 0usize;
    let mut earliest: Option<i64> = None;
    let mut newer: Option<i64> = None;
    for row in rows {
        bytes = bytes.saturating_add(row.size);
        let limit = if widen && earliest.is_none() {
            window.saturating_mul(4)
        } else {
            window
        };
        if bytes > limit {
            return earliest.or(newer).unwrap_or(row.seq);
        }
        if row.row_type == "user" {
            earliest = Some(row.seq);
            prompts += 1;
            if prompts == max_prompts {
                return row.seq;
            }
        }
        newer = Some(row.seq);
    }
    floor
}

// ---------------------------------------------------------------------------
// Pagination, caching, conversation reading, tool output & image lookup
// ---------------------------------------------------------------------------

/// Pagination parameters for [`OpenCodeConversationReader::conversation`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodePage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<i64>,
}

fn page_prompts(page: &OpencodePage) -> usize {
    match page.prompts {
        Some(n) if n > 0 => (n as usize).clamp(1, MAX_PAGE_PROMPTS),
        Some(_) => 1,
        None => MAX_PAGE_PROMPTS,
    }
}

/// Successful page response from [`OpenCodeConversationReader::conversation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodePageData {
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    pub cursor: Option<String>,
    pub history_id: String,
    pub signature: String,
}

/// Answer union matching `OpencodeAnswer` in `opencode.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpencodeAnswer {
    Unavailable {
        reason: String,
    },
    HistoryChanged,
    Page {
        turns: Vec<ConversationTurn>,
        metadata: ConversationMetadata,
        cursor: Option<String>,
        history_id: String,
        signature: String,
    },
}

impl OpencodeAnswer {
    /// Converts a page variant into `Ok(OpencodePageData)` or an explicit [`OpenCodeError`].
    pub fn into_page_result(self) -> Result<OpencodePageData, OpenCodeError> {
        match self {
            Self::Page {
                turns,
                metadata,
                cursor,
                history_id,
                signature,
            } => Ok(OpencodePageData {
                turns,
                metadata,
                cursor,
                history_id,
                signature,
            }),
            Self::HistoryChanged => Err(OpenCodeError::HistoryChanged),
            Self::Unavailable { reason } => match reason.as_str() {
                "no_session_id" => Err(OpenCodeError::InvalidSessionId(reason)),
                "session_not_found" => Err(OpenCodeError::SessionNotFound(reason)),
                "store_busy" => Err(OpenCodeError::StoreBusy(reason)),
                _ => Err(OpenCodeError::StoreUnavailable(reason)),
            },
        }
    }
}

/// Decoded image returned by [`OpenCodeConversationReader::image`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// Root session info returned by [`OpenCodeConversationReader::root_sessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootSessionInfo {
    pub id: String,
    pub untitled: bool,
}

#[derive(Debug, Clone)]
struct CachedRecord {
    updated: i64,
    size: usize,
    parts_updated: Option<String>,
    revision: Option<i64>,
    record: Option<OpencodeRecord>,
}

#[derive(Debug, Clone)]
struct CachedAnswer {
    signature: String,
    answer: OpencodeAnswer,
}

#[derive(Debug, Clone)]
struct CachedSetting {
    updated: i64,
    size: usize,
    model: Option<String>,
    variant: Option<String>,
    tokens: Option<Map<String, Value>>,
    completed: bool,
}

#[derive(Debug, Clone)]
struct SessionView {
    end: i64,
    history_id: String,
    signature: String,
}

fn lru_remember<V>(map: &mut IndexMap<String, V>, key: String, value: V, limit: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > limit {
        map.shift_remove_index(0);
    }
}

fn with_usage_context(
    mut metadata: ConversationMetadata,
    usage: Option<&Map<String, Value>>,
) -> ConversationMetadata {
    if let Some(u) = usage {
        let cache = record_map(u.get("cache"));
        let used = count_val(u.get("input"))
            .saturating_add(count_val(u.get("output")))
            .saturating_add(count_val(u.get("reasoning")))
            .saturating_add(count_val(cache.get("read")))
            .saturating_add(count_val(cache.get("write")));
        if used > 0 {
            metadata.context = Some(PaneContext { used, window: None });
        }
    }
    metadata
}

fn parse_cursor_offset(cursor: &str, history_id: &str, end: i64) -> Option<i64> {
    let sep = cursor.rfind(':')?;
    if sep == 0 || &cursor[..sep] != history_id {
        return None;
    }
    let suffix = &cursor[sep + 1..];
    if suffix.is_empty() {
        return None;
    }
    let offset = suffix.parse::<i64>().ok()?;
    if offset < 0 || offset > end {
        return None;
    }
    Some(offset)
}

fn cursor_of_v2(
    store: &dyn OpenCodeStore,
    session_id: &str,
    history_id: &str,
    cursor: &str,
    end: i64,
) -> Result<Option<i64>, StoreError> {
    let Some(offset) = parse_cursor_offset(cursor, history_id, end) else {
        return Ok(None);
    };
    if offset == 0 {
        return Ok(Some(0));
    }
    if store.v2_has_seq(session_id, offset)? {
        Ok(Some(offset))
    } else {
        Ok(None)
    }
}

fn session_view_v2(
    store: &dyn OpenCodeStore,
    session_id: &str,
) -> Result<Option<SessionView>, StoreError> {
    let Some(revert_opt) = store.v2_session_revert(session_id)? else {
        return Ok(None);
    };
    let stats = store.v2_message_stats(session_id)?;
    let last_or_neg = stats.last.unwrap_or(-1);
    let mut end = last_or_neg + 1;
    if let Some(raw_revert) = revert_opt {
        let parsed = parse_data(&raw_revert);
        if let Some(boundary) = parsed.get("messageID").and_then(Value::as_str)
            && let Some(seq) = store.v2_message_seq(session_id, boundary)?
        {
            end = seq;
        }
    }
    let history_id = if end > last_or_neg {
        format!("opencode-{session_id}")
    } else {
        format!("opencode-{session_id}-r{}", format_radix_36(end))
    };
    let signature = format!(
        "{history_id}:{}:{}:{}",
        stats.count,
        format_opt_i64(stats.last),
        format_opt_i64(stats.updated)
    );
    Ok(Some(SessionView {
        end,
        history_id,
        signature,
    }))
}

fn enrich_part_stats(
    store: &dyn OpenCodeStore,
    session_id: &str,
    measure: OpencodeRowSize,
    rows: Vec<RowMeta>,
) -> Result<Vec<RowMeta>, StoreError> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        if row.row_type == "assistant" {
            let part = store.v2_message_part_stats(session_id, &row.id, measure)?;
            row.size = row.size.saturating_add(part.size);
            row.parts_updated = if part.count == 0 {
                None
            } else {
                Some(format!(
                    "{}:{}:{}",
                    part.count,
                    format_opt_i64(part.max_updated),
                    format_opt_i64(part.mod_updated)
                ))
            };
            row.parts_max_updated = part.max_updated;
        }
        out.push(row);
    }
    Ok(out)
}

fn read_v2_message_data(
    store: &dyn OpenCodeStore,
    session_id: &str,
    id: &str,
    row_type: &str,
    raw: &str,
    split: bool,
) -> Result<Map<String, Value>, StoreError> {
    let mut data = parse_data(raw);
    if row_type != "assistant" || !split {
        return Ok(data);
    }
    let blocks = store.v2_message_parts(session_id, id)?;
    if blocks.is_empty() {
        return Ok(data);
    }
    let inline = data
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut merged: Vec<Value> = blocks
        .into_iter()
        .map(|b| Value::Object(parse_data(&b)))
        .collect();
    merged.extend(inline);
    data.insert("content".to_owned(), Value::Array(merged));
    Ok(data)
}

// ---------------------------------------------------------------------------
// OpenCode 1.x adapter
// ---------------------------------------------------------------------------

struct Message1 {
    id: String,
    data: Map<String, Value>,
    parts: Vec<Map<String, Value>>,
    updated: i64,
    size: usize,
}

fn adapt_message_error_1(value: Option<&Value>) -> Option<Value> {
    let err = record_map(value);
    if err.is_empty() {
        return None;
    }
    let name = err.get("name").and_then(Value::as_str).unwrap_or("");
    let message = text_val(record_map(err.get("data")).get("message"))
        .or_else(|| text_val(err.get("message")))
        .unwrap_or_default();
    let err_type = if name.to_ascii_lowercase().contains("abort") {
        "aborted"
    } else if name.is_empty() {
        "error"
    } else {
        name
    };
    let mut out = Map::new();
    out.insert("type".to_owned(), Value::String(err_type.to_owned()));
    out.insert("message".to_owned(), Value::String(message));
    Some(Value::Object(out))
}

fn adapt_tool_error_1(value: Option<&Value>) -> Option<Value> {
    let v = value?;
    if let Some(s) = v.as_str()
        && !s.is_empty()
    {
        let mut out = Map::new();
        out.insert("message".to_owned(), Value::String(s.to_owned()));
        return Some(Value::Object(out));
    }
    Some(v.clone())
}

fn adapt_message_1(msg: &Message1) -> Option<(String, Map<String, Value>)> {
    let role = msg.data.get("role").and_then(Value::as_str)?;
    if role == "user" {
        let prompt = msg
            .parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(Value::as_str) == Some("text") {
                    p.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let files: Vec<Value> = msg
            .parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(Value::as_str) == Some("file")
                    && let Some(url) = p.get("url").and_then(Value::as_str)
                {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("file".to_owned()));
                    obj.insert("uri".to_owned(), Value::String(url.to_owned()));
                    if let Some(m) = p.get("mime") {
                        obj.insert("mime".to_owned(), m.clone());
                    }
                    Some(Value::Object(obj))
                } else {
                    None
                }
            })
            .collect();
        let mut data = Map::new();
        if let Some(t) = msg.data.get("time") {
            data.insert("time".to_owned(), t.clone());
        }
        data.insert("text".to_owned(), Value::String(prompt));
        data.insert("files".to_owned(), Value::Array(files));
        data.insert("skills".to_owned(), Value::Array(Vec::new()));
        return Some(("user".to_owned(), data));
    }
    if role != "assistant" {
        return None;
    }
    let mut content = Vec::new();
    for part in &msg.parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("text".to_owned()));
                    obj.insert("text".to_owned(), Value::String(t.to_owned()));
                    content.push(Value::Object(obj));
                }
            }
            Some("reasoning") => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("reasoning".to_owned()));
                    obj.insert("text".to_owned(), Value::String(t.to_owned()));
                    content.push(Value::Object(obj));
                }
            }
            Some("tool") => {
                if let Some(tool_name) = part.get("tool").and_then(Value::as_str) {
                    let state = record_map(part.get("state"));
                    let metadata = record_map(state.get("metadata"));
                    let printed = state
                        .get("output")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| metadata.get("output").and_then(Value::as_str))
                        .unwrap_or("");
                    let mut result = Vec::new();
                    if !printed.is_empty() {
                        let mut txt = Map::new();
                        txt.insert("type".to_owned(), Value::String("text".to_owned()));
                        txt.insert("text".to_owned(), Value::String(printed.to_owned()));
                        result.push(Value::Object(txt));
                    }
                    if let Some(atts) = state.get("attachments").and_then(Value::as_array) {
                        for val in atts {
                            let att = record_map(Some(val));
                            if att.get("type").and_then(Value::as_str) == Some("file") {
                                let mut f = Map::new();
                                f.insert("type".to_owned(), Value::String("file".to_owned()));
                                if let Some(u) = att.get("url") {
                                    f.insert("uri".to_owned(), u.clone());
                                }
                                if let Some(m) = att.get("mime") {
                                    f.insert("mime".to_owned(), m.clone());
                                }
                                result.push(Value::Object(f));
                            }
                        }
                    }
                    let mut st = Map::new();
                    if let Some(s) = state.get("status") {
                        st.insert("status".to_owned(), s.clone());
                    }
                    if let Some(i) = state.get("input") {
                        st.insert("input".to_owned(), i.clone());
                    }
                    st.insert("content".to_owned(), Value::Array(result));
                    if let Some(e) = adapt_tool_error_1(state.get("error")) {
                        st.insert("error".to_owned(), e);
                    }
                    if let Some(m) = state.get("metadata") {
                        st.insert("metadata".to_owned(), m.clone());
                    }
                    let mut block = Map::new();
                    block.insert("type".to_owned(), Value::String("tool".to_owned()));
                    block.insert("name".to_owned(), Value::String(tool_name.to_owned()));
                    block.insert("state".to_owned(), Value::Object(st));
                    content.push(Value::Object(block));
                }
            }
            _ => {}
        }
    }
    let mut data = Map::new();
    if let Some(t) = msg.data.get("time") {
        data.insert("time".to_owned(), t.clone());
    }
    data.insert("content".to_owned(), Value::Array(content));
    if let Some(f) = msg.data.get("finish") {
        data.insert("finish".to_owned(), f.clone());
    }
    if let Some(e) = adapt_message_error_1(msg.data.get("error")) {
        data.insert("error".to_owned(), e);
    }
    if let Some(tok) = msg.data.get("tokens") {
        data.insert("tokens".to_owned(), tok.clone());
    }
    Some(("assistant".to_owned(), data))
}

fn load_session_1(
    store: &dyn OpenCodeStore,
    session_id: &str,
) -> Result<Vec<Message1>, StoreError> {
    let mut parts_by_msg: HashMap<String, Vec<Map<String, Value>>> = HashMap::new();
    let mut part_bytes: HashMap<String, usize> = HashMap::new();
    for row in store.v1_parts(session_id)? {
        let len = row.data.len();
        parts_by_msg
            .entry(row.message_id.clone())
            .or_default()
            .push(parse_data(&row.data));
        *part_bytes.entry(row.message_id).or_insert(0) += len;
    }
    let mut messages = Vec::new();
    for row in store.v1_messages(session_id)? {
        let own = parts_by_msg.remove(&row.id).unwrap_or_default();
        let size = row.data.len() + part_bytes.get(&row.id).copied().unwrap_or(0);
        messages.push(Message1 {
            id: row.id,
            data: parse_data(&row.data),
            parts: own,
            updated: row.time_updated,
            size,
        });
    }
    Ok(messages)
}

fn session_view_1(
    store: &dyn OpenCodeStore,
    session_id: &str,
) -> Result<Option<(SessionView, i64)>, StoreError> {
    let Some(revert_opt) = store.v1_session_revert(session_id)? else {
        return Ok(None);
    };
    let stats = store.v1_session_stats(session_id)?;
    let mut end = stats.count;
    if let Some(raw_revert) = revert_opt {
        let parsed = parse_data(&raw_revert);
        if let Some(boundary) = parsed.get("messageID").and_then(Value::as_str)
            && let Some(tc) = store.v1_message_time_created(session_id, boundary)?
        {
            end = store.v1_count_messages_before(session_id, tc, boundary)?;
        }
    }
    let history_id = if end == stats.count {
        format!("opencode-{session_id}")
    } else {
        format!("opencode-{session_id}-r{}", format_radix_36(end))
    };
    let signature = format!(
        "{history_id}:{}:{}:{}:{}",
        stats.count,
        format_opt_i64(stats.updated),
        stats.parts,
        format_opt_i64(stats.part_updated)
    );
    Ok(Some((
        SessionView {
            end,
            history_id,
            signature,
        },
        stats.count + stats.parts,
    )))
}

fn session_metadata_1(messages: &[Message1], end: usize) -> ConversationMetadata {
    let mut model: Option<String> = None;
    let mut usage: Option<Map<String, Value>> = None;
    for msg in messages[..end].iter().rev() {
        if msg.data.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if model.is_none() {
            model = text_val(msg.data.get("modelID"));
        }
        if usage.is_none() && msg.data.contains_key("tokens") {
            usage = Some(record_map(msg.data.get("tokens")));
        }
        if model.is_some() && usage.is_some() {
            break;
        }
    }
    with_usage_context(
        ConversationMetadata {
            model,
            reasoning_effort: None,
            context: None,
            provider: None,
            permission_mode: None,
        },
        usage.as_ref(),
    )
}

type SessionRowTuple = (String, Map<String, Value>);

fn session_row_v2(
    store: &dyn OpenCodeStore,
    session_id: &str,
    id: &str,
) -> Result<Option<SessionRowTuple>, StoreError> {
    let Some(revert_opt) = store.v2_session_revert(session_id)? else {
        return Ok(None);
    };
    let Some(row) = store.v2_message_row(session_id, id)? else {
        return Ok(None);
    };
    if let Some(raw_revert) = revert_opt {
        let parsed = parse_data(&raw_revert);
        if let Some(boundary) = parsed.get("messageID").and_then(Value::as_str)
            && let Some(hidden_seq) = store.v2_message_seq(session_id, boundary)?
            && row.seq >= hidden_seq
        {
            return Ok(None);
        }
    }
    let split = store.has_table("session_part")?;
    let data = read_v2_message_data(store, session_id, id, &row.row_type, &row.data, split)?;
    Ok(Some((row.row_type, data)))
}

fn session_row_v1(
    store: &dyn OpenCodeStore,
    session_id: &str,
    id: &str,
) -> Result<Option<SessionRowTuple>, StoreError> {
    let Some(revert_opt) = store.v1_session_revert(session_id)? else {
        return Ok(None);
    };
    let Some(row) = store.v1_message_row(session_id, id)? else {
        return Ok(None);
    };
    if let Some(raw_revert) = revert_opt {
        let parsed = parse_data(&raw_revert);
        if let Some(boundary) = parsed.get("messageID").and_then(Value::as_str)
            && let Some(hidden_tc) = store.v1_message_time_created(session_id, boundary)?
            && (row.time_created > hidden_tc || (row.time_created == hidden_tc && id >= boundary))
        {
            return Ok(None);
        }
    }
    let parts = store
        .v1_message_parts(id)?
        .into_iter()
        .map(|raw| parse_data(&raw))
        .collect();
    Ok(adapt_message_1(&Message1 {
        id: id.to_owned(),
        data: parse_data(&row.data),
        parts,
        updated: 0,
        size: 0,
    }))
}

// ---------------------------------------------------------------------------
// Stateful reader with LRU caches matching opencode.ts
// ---------------------------------------------------------------------------

/// Stateful OpenCode conversation reader holding the per-session LRU caches
/// (`newestRecords`, `answers`, `settings`).
#[derive(Debug, Default)]
pub struct OpenCodeConversationReader {
    newest_records: IndexMap<String, HashMap<String, CachedRecord>>,
    answers: IndexMap<String, CachedAnswer>,
    settings: IndexMap<String, CachedSetting>,
}

impl OpenCodeConversationReader {
    /// Creates a new reader with empty caches.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all in-memory caches (`forgetOpencodeState`).
    pub fn forget_state(&mut self) {
        self.newest_records.clear();
        self.answers.clear();
        self.settings.clear();
    }

    /// Clears cached pages and settings for a single `(path, session_id)` key (`forgetOpencodeRead`).
    pub fn forget_read(&mut self, key: &str) {
        self.newest_records.shift_remove(key);
        let prefix = format!("{key}\0");
        let answer_keys: Vec<String> = self
            .answers
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in answer_keys {
            self.answers.shift_remove(&k);
        }
        let setting_keys: Vec<String> = self
            .settings
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in setting_keys {
            self.settings.shift_remove(&k);
        }
    }

    fn session_metadata_v2(
        &mut self,
        store: &dyn OpenCodeStore,
        key: &str,
        session_id: &str,
        end: i64,
        measure: OpencodeRowSize,
    ) -> Result<ConversationMetadata, StoreError> {
        let mut setting: Option<(Option<String>, Option<String>)> = None;
        let mut usage: Option<Map<String, Value>> = None;
        let mut compacted = false;

        for row in store.v2_metadata_rows(session_id, end)? {
            let skey = format!("{key}\0{}", row.id);
            let size = store
                .v2_message_size(session_id, &row.id, measure)?
                .unwrap_or(0);
            let cached = match self.settings.get(&skey) {
                Some(k) if k.updated == row.updated && k.size == size => k.clone(),
                _ => {
                    let parsed = store
                        .v2_message_data(session_id, &row.id)?
                        .map(|d| parse_data(&d))
                        .unwrap_or_default();
                    let model_obj = record_map(parsed.get("model"));
                    let fresh = CachedSetting {
                        updated: row.updated,
                        size,
                        model: text_val(model_obj.get("id")),
                        variant: text_val(model_obj.get("variant")),
                        tokens: parsed.get("tokens").map(|t| record_map(Some(t))),
                        completed: parsed.get("status").and_then(Value::as_str)
                            == Some("completed"),
                    };
                    lru_remember(&mut self.settings, skey, fresh.clone(), 256);
                    fresh
                }
            };
            if row.row_type == "compaction" {
                if cached.completed && usage.is_none() {
                    compacted = true;
                }
            } else {
                if setting.is_none() {
                    setting = Some((cached.model.clone(), cached.variant.clone()));
                }
                if row.row_type == "assistant"
                    && cached.tokens.is_some()
                    && !compacted
                    && usage.is_none()
                {
                    usage = cached.tokens;
                }
            }
            if setting.is_some() && (usage.is_some() || compacted) {
                break;
            }
        }

        let (model, variant) = setting.unwrap_or((None, None));
        let reasoning_effort = variant.filter(|v| v != "default");
        Ok(with_usage_context(
            ConversationMetadata {
                model,
                reasoning_effort,
                context: None,
                provider: None,
                permission_mode: None,
            },
            usage.as_ref(),
        ))
    }

    fn conversation_v1(
        &mut self,
        store: &dyn OpenCodeStore,
        cache_key: &str,
        session_id: &str,
        page: &OpencodePage,
    ) -> Result<OpencodeAnswer, StoreError> {
        let Some((view, total_rows)) = session_view_1(store, session_id)? else {
            return Ok(OpencodeAnswer::Unavailable {
                reason: "session_not_found".to_owned(),
            });
        };
        if total_rows > MAX_V1_ROWS {
            return Ok(OpencodeAnswer::Unavailable {
                reason: "transcript_missing".to_owned(),
            });
        }
        let v1_key = format!("{cache_key}\0v1");
        if let Some(cached) = self.answers.get(&v1_key)
            && cached.signature == view.signature
        {
            return Ok(cached.answer.clone());
        }
        if store.v1_session_bytes(session_id)? > MAX_V1_BYTES {
            return Ok(OpencodeAnswer::Unavailable {
                reason: "transcript_missing".to_owned(),
            });
        }

        let messages = load_session_1(store, session_id)?;
        let end = (view.end.max(0) as usize).min(messages.len());
        let cursor_of = |cursor: &str| -> Option<usize> {
            let offset = parse_cursor_offset(cursor, &view.history_id, end as i64)? as usize;
            if offset == 0 {
                Some(0)
            } else if offset < end {
                Some(offset)
            } else {
                None
            }
        };
        let descending = |from: usize, to: usize| -> Vec<RowMeta> {
            let mut rows = Vec::with_capacity(to.saturating_sub(from));
            for index in (from..to).rev() {
                let msg = &messages[index];
                rows.push(RowMeta {
                    id: msg.id.clone(),
                    seq: index as i64,
                    row_type: msg
                        .data
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    updated: msg.updated,
                    size: msg.size,
                    parts_updated: None,
                    parts_max_updated: None,
                });
            }
            rows
        };

        let prompts_limit = page_prompts(page);
        let (start, to): (usize, usize) = if let Some(ref before_cur) = page.before {
            let Some(before) = cursor_of(before_cur) else {
                return Ok(OpencodeAnswer::HistoryChanged);
            };
            let floor = match page.since.as_deref() {
                None => 0,
                Some(s) => match cursor_of(s) {
                    Some(v) => v,
                    None => return Ok(OpencodeAnswer::HistoryChanged),
                },
            };
            if floor > before {
                return Ok(OpencodeAnswer::HistoryChanged);
            }
            let st = if before == floor {
                floor
            } else {
                let desc = descending(floor, before);
                page_start(
                    &desc,
                    floor as i64,
                    true,
                    OPENCODE_WINDOW_BYTES,
                    prompts_limit,
                )
                .max(0) as usize
            };
            (st, before)
        } else {
            let held = match page.from.as_deref() {
                None => None,
                Some(f) => match cursor_of(f) {
                    Some(v) => Some(v),
                    None => return Ok(OpencodeAnswer::HistoryChanged),
                },
            };
            let desc = descending(0, end);
            let newest =
                page_start(&desc, 0, false, OPENCODE_WINDOW_BYTES, prompts_limit).max(0) as usize;
            let st = held.filter(|&h| h >= newest).unwrap_or(newest);
            (st, end)
        };

        let mut records = Vec::with_capacity(to.saturating_sub(start));
        for msg in &messages[start..to] {
            let rec = adapt_message_1(msg)
                .and_then(|(ty, data)| opencode_record_inline(&msg.id, &ty, &data));
            records.push(rec);
        }
        let result = OpencodeAnswer::Page {
            turns: opencode_turns(&records),
            metadata: session_metadata_1(&messages, to),
            cursor: (start > 0).then(|| format!("{}:{start}", view.history_id)),
            history_id: view.history_id,
            signature: view.signature.clone(),
        };
        lru_remember(
            &mut self.answers,
            v1_key,
            CachedAnswer {
                signature: view.signature,
                answer: result.clone(),
            },
            32,
        );
        Ok(result)
    }

    /// Reads one page of an OpenCode v2 or v1 session (`opencodeConversation`).
    pub fn conversation(
        &mut self,
        provider: &dyn OpenCodeStoreProvider,
        path: &str,
        session_id: &str,
        page: &OpencodePage,
        row_size: Option<OpencodeRowSize>,
    ) -> Result<OpencodeAnswer, OpenCodeError> {
        if !is_valid_session_id(session_id) {
            return Ok(OpencodeAnswer::Unavailable {
                reason: "no_session_id".to_owned(),
            });
        }
        let key = opencode_read_key(path, session_id);
        let cache_key = format!(
            "{key}\0{}\0{}\0{}\0{}",
            page.before.as_deref().unwrap_or(""),
            page.since.as_deref().unwrap_or(""),
            page.from.as_deref().unwrap_or(""),
            page_prompts(page)
        );
        let store = match provider.open(path, BUSY_TIMEOUT_MS) {
            Ok(s) => s,
            Err(StoreError::Missing(_) | StoreError::Unusable(_)) => {
                return Ok(OpencodeAnswer::Unavailable {
                    reason: "transcript_missing".to_owned(),
                });
            }
            Err(StoreError::Busy(_)) => {
                if let Some(c) = self.answers.get(&cache_key) {
                    return Ok(c.answer.clone());
                }
                return Ok(OpencodeAnswer::Unavailable {
                    reason: "store_busy".to_owned(),
                });
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };

        let run_result: Result<OpencodeAnswer, StoreError> = (|| {
            if store.flavor()? == StoreFlavor::V1 {
                return match self.conversation_v1(store.as_ref(), &cache_key, session_id, page) {
                    Ok(ans) => Ok(ans),
                    Err(StoreError::Busy(_)) => Ok(self
                        .answers
                        .get(&format!("{cache_key}\0v1"))
                        .map(|c| c.answer.clone())
                        .unwrap_or_else(|| OpencodeAnswer::Unavailable {
                            reason: "store_busy".to_owned(),
                        })),
                    Err(_) => Ok(OpencodeAnswer::Unavailable {
                        reason: "transcript_missing".to_owned(),
                    }),
                };
            }

            let Some(view) = session_view_v2(store.as_ref(), session_id)? else {
                return Ok(OpencodeAnswer::Unavailable {
                    reason: "session_not_found".to_owned(),
                });
            };
            let split = store.has_table("session_part")?;
            let has_blobs = store.has_table("blob")? && store.has_table("blob_ref")?;
            let measure = row_size.unwrap_or_else(|| store.supported_row_size());
            let revision = if store.has_table("event_sequence")? {
                store.v2_event_sequence(session_id)?
            } else {
                None
            };
            let part_stats = if split && revision.is_none() {
                Some(store.v2_session_part_stats(session_id, measure)?)
            } else {
                None
            };
            let rev_suffix = match revision {
                Some(r) => format!(":r{r}"),
                None => String::new(),
            };
            let part_suffix = match &part_stats {
                Some(ps) => format!(
                    ":{}:{}:{}:{}",
                    ps.count,
                    format_opt_i64(ps.max_updated),
                    format_opt_i64(ps.mod_updated),
                    ps.size
                ),
                None => String::new(),
            };
            let signature = format!("{}{}{}", view.signature, rev_suffix, part_suffix);
            if let Some(cached) = self.answers.get(&cache_key)
                && cached.signature == signature
            {
                return Ok(cached.answer.clone());
            }

            let end = view.end;
            let mut descended_meta: Option<HashMap<String, RowMeta>> =
                page.before.is_none().then(HashMap::new);
            let prompts_limit = page_prompts(page);

            let (start, to) = if let Some(ref before_cur) = page.before {
                let Some(before) = cursor_of_v2(
                    store.as_ref(),
                    session_id,
                    &view.history_id,
                    before_cur,
                    end,
                )?
                else {
                    return Ok(OpencodeAnswer::HistoryChanged);
                };
                let floor = match page.since.as_deref() {
                    None => 0,
                    Some(s) => {
                        match cursor_of_v2(store.as_ref(), session_id, &view.history_id, s, end)? {
                            Some(v) => v,
                            None => return Ok(OpencodeAnswer::HistoryChanged),
                        }
                    }
                };
                if floor > before {
                    return Ok(OpencodeAnswer::HistoryChanged);
                }
                let st = if before == floor {
                    floor
                } else {
                    let raw = store.v2_page_meta(session_id, floor, before, true, measure)?;
                    let rows = if split {
                        enrich_part_stats(store.as_ref(), session_id, measure, raw)?
                    } else {
                        raw
                    };
                    page_start(&rows, floor, true, OPENCODE_WINDOW_BYTES, prompts_limit)
                };
                (st, before)
            } else {
                let held = match page.from.as_deref() {
                    None => None,
                    Some(f) => {
                        match cursor_of_v2(store.as_ref(), session_id, &view.history_id, f, end)? {
                            Some(v) => Some(v),
                            None => return Ok(OpencodeAnswer::HistoryChanged),
                        }
                    }
                };
                let raw = store.v2_page_meta(session_id, 0, end, true, measure)?;
                let rows = if split {
                    enrich_part_stats(store.as_ref(), session_id, measure, raw)?
                } else {
                    raw
                };
                if let Some(ref mut map) = descended_meta {
                    for r in &rows {
                        map.insert(r.id.clone(), r.clone());
                    }
                }
                let newest = page_start(&rows, 0, false, OPENCODE_WINDOW_BYTES, prompts_limit);
                let st = held.filter(|&h| h >= newest).unwrap_or(newest);
                (st, end)
            };

            let mut records: Vec<Option<OpencodeRecord>> = Vec::new();
            if page.before.is_none() {
                let known = self.newest_records.get(&key).cloned().unwrap_or_default();
                let mut kept = HashMap::new();
                let raw_rows = store.v2_page_meta(session_id, start, to, false, measure)?;
                let mut meta_map = descended_meta.unwrap_or_default();
                if split {
                    let missing: Vec<RowMeta> = raw_rows
                        .iter()
                        .filter(|r| r.row_type == "assistant" && !meta_map.contains_key(&r.id))
                        .cloned()
                        .collect();
                    if !missing.is_empty() {
                        for enriched in
                            enrich_part_stats(store.as_ref(), session_id, measure, missing)?
                        {
                            meta_map.insert(enriched.id.clone(), enriched);
                        }
                    }
                }
                let page_rows: Vec<RowMeta> = if split {
                    raw_rows
                        .into_iter()
                        .map(|r| meta_map.get(&r.id).cloned().unwrap_or(r))
                        .collect()
                } else {
                    raw_rows
                };
                let page_max_part_updated: Option<i64> = if split {
                    page_rows.iter().filter_map(|r| r.parts_max_updated).max()
                } else {
                    None
                };

                for row in page_rows {
                    let existing = known.get(&row.id);
                    let at_latest_part_tick = row.row_type == "assistant"
                        && split
                        && page_max_part_updated.is_some()
                        && row.parts_max_updated == page_max_part_updated;
                    let small_revision_bump = row.row_type == "assistant"
                        && split
                        && revision.is_some()
                        && existing.map(|e| e.revision) != Some(revision)
                        && row.size <= SMALL_SPLIT_REPARSE_BYTES;
                    let needs_reparse = match existing {
                        None => true,
                        Some(e) => {
                            e.updated != row.updated
                                || e.size != row.size
                                || e.parts_updated != row.parts_updated
                                || at_latest_part_tick
                                || small_revision_bump
                        }
                    };
                    let entry = if needs_reparse {
                        let rec = match store.v2_message_data(session_id, &row.id)? {
                            None => None,
                            Some(raw_data) => {
                                let data = read_v2_message_data(
                                    store.as_ref(),
                                    session_id,
                                    &row.id,
                                    &row.row_type,
                                    &raw_data,
                                    split,
                                )?;
                                if has_blobs {
                                    let check = |hash: &str| {
                                        store
                                            .v2_has_blob_ref(session_id, &row.id, hash)
                                            .unwrap_or(false)
                                    };
                                    opencode_record(&row.id, &row.row_type, &data, Some(&check))
                                } else {
                                    opencode_record_inline(&row.id, &row.row_type, &data)
                                }
                            }
                        };
                        CachedRecord {
                            updated: row.updated,
                            size: row.size,
                            parts_updated: row.parts_updated,
                            revision,
                            record: rec,
                        }
                    } else if let Some(e) = existing {
                        e.clone()
                    } else {
                        CachedRecord {
                            updated: row.updated,
                            size: row.size,
                            parts_updated: row.parts_updated,
                            revision,
                            record: None,
                        }
                    };
                    records.push(entry.record.clone());
                    kept.insert(row.id, entry);
                }
                lru_remember(&mut self.newest_records, key.clone(), kept, 8);
            } else {
                for row in store.v2_page_rows(session_id, start, to)? {
                    let data = read_v2_message_data(
                        store.as_ref(),
                        session_id,
                        &row.id,
                        &row.row_type,
                        &row.data,
                        split,
                    )?;
                    let rec = if has_blobs {
                        let check = |hash: &str| {
                            store
                                .v2_has_blob_ref(session_id, &row.id, hash)
                                .unwrap_or(false)
                        };
                        opencode_record(&row.id, &row.row_type, &data, Some(&check))
                    } else {
                        opencode_record_inline(&row.id, &row.row_type, &data)
                    };
                    records.push(rec);
                }
            }

            let metadata =
                self.session_metadata_v2(store.as_ref(), &key, session_id, to, measure)?;
            let result = OpencodeAnswer::Page {
                turns: opencode_turns(&records),
                metadata,
                cursor: (start > 0).then(|| format!("{}:{start}", view.history_id)),
                history_id: view.history_id,
                signature: signature.clone(),
            };
            lru_remember(
                &mut self.answers,
                cache_key.clone(),
                CachedAnswer {
                    signature,
                    answer: result.clone(),
                },
                32,
            );
            Ok(result)
        })();

        match run_result {
            Ok(ans) => Ok(ans),
            Err(StoreError::Missing(_) | StoreError::Unusable(_)) => {
                Ok(OpencodeAnswer::Unavailable {
                    reason: "transcript_missing".to_owned(),
                })
            }
            Err(StoreError::Busy(_)) => {
                if let Some(c) = self.answers.get(&cache_key) {
                    return Ok(c.answer.clone());
                }
                Ok(OpencodeAnswer::Unavailable {
                    reason: "store_busy".to_owned(),
                })
            }
            Err(StoreError::Other(msg)) => Err(OpenCodeError::StoreQuery(msg)),
        }
    }

    /// Reads the full tool output referenced by `<msg_id>:<block_index>` (`opencodeToolOutput`).
    pub fn tool_output(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: &str,
        session_id: &str,
        ref_str: &str,
    ) -> Result<Option<String>, OpenCodeError> {
        let Some(caps) = opencode_tool_ref_re().and_then(|re| re.captures(ref_str)) else {
            return Ok(None);
        };
        let Some(message_id) = caps.get(1).map(|m| m.as_str()) else {
            return Ok(None);
        };
        let Some(index) = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok()) else {
            return Ok(None);
        };
        self.read_row(
            provider,
            path,
            session_id,
            message_id,
            |row_type, data, _db| {
                if row_type != "assistant" {
                    return Ok(None);
                }
                let Some(block_val) = data
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(index))
                else {
                    return Ok(None);
                };
                let block = record_map(Some(block_val));
                if block.get("type").and_then(Value::as_str) == Some("tool")
                    && let Some(name) = block.get("name").and_then(Value::as_str)
                {
                    return Ok(Some(tool_text(&record_map(block.get("state")), name)));
                }
                Ok(None)
            },
        )
    }

    /// Reads an inline or blob-backed image referenced by `opencode:<msg_id>:<index>` (`opencodeImage`).
    pub fn image(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: &str,
        session_id: &str,
        ref_str: &str,
    ) -> Result<Option<DecodedImage>, OpenCodeError> {
        let Some(caps) = opencode_image_ref_re().and_then(|re| re.captures(ref_str)) else {
            return Ok(None);
        };
        let Some(message_id) = caps.get(1).map(|m| m.as_str()) else {
            return Ok(None);
        };
        let Some(index) = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok()) else {
            return Ok(None);
        };
        self.read_row(
            provider,
            path,
            session_id,
            message_id,
            |row_type, data, store| {
                let has_blobs = store.has_table("blob")? && store.has_table("blob_ref")?;
                let images = if has_blobs {
                    let check = |hash: &str| {
                        store
                            .v2_has_blob_ref(session_id, message_id, hash)
                            .unwrap_or(false)
                    };
                    row_images(row_type, data, Some(&check))
                } else {
                    let none: Option<&fn(&str) -> bool> = None;
                    row_images(row_type, data, none)
                };
                let Some(img) = images.get(index) else {
                    return Ok(None);
                };
                match img {
                    RowImage::Inline { media_type, data } => Ok(Some(DecodedImage {
                        media_type: media_type.clone(),
                        bytes: decode_base64_lenient(data),
                    })),
                    RowImage::Blob {
                        media_type,
                        blob_hash,
                    } => {
                        let Some(stored) = store.v2_get_blob(session_id, message_id, blob_hash)?
                        else {
                            return Ok(None);
                        };
                        if stored.data.is_empty() {
                            return Ok(None);
                        }
                        let resolved_mime = stored
                            .mime
                            .filter(|m| is_image_type(m))
                            .unwrap_or_else(|| media_type.clone());
                        Ok(Some(DecodedImage {
                            media_type: resolved_mime,
                            bytes: stored.data,
                        }))
                    }
                }
            },
        )
    }

    fn read_row<T, F>(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: &str,
        session_id: &str,
        message_id: &str,
        read: F,
    ) -> Result<Option<T>, OpenCodeError>
    where
        F: FnOnce(&str, &Map<String, Value>, &dyn OpenCodeStore) -> Result<Option<T>, StoreError>,
    {
        if !is_valid_session_id(session_id) || !is_valid_message_id(message_id) {
            return Ok(None);
        }
        let store = match provider.open(path, BUSY_TIMEOUT_MS) {
            Ok(s) => s,
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                return Ok(None);
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };
        let res: Result<Option<T>, StoreError> = (|| {
            let row = if store.flavor()? == StoreFlavor::V1 {
                session_row_v1(store.as_ref(), session_id, message_id)?
            } else {
                session_row_v2(store.as_ref(), session_id, message_id)?
            };
            match row {
                None => Ok(None),
                Some((rt, data)) => read(&rt, &data, store.as_ref()),
            }
        })();
        match res {
            Ok(val) => Ok(val),
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => Ok(None),
            Err(StoreError::Other(msg)) => Err(OpenCodeError::StoreQuery(msg)),
        }
    }

    /// Reads a session's stored OpenCode version (`opencodeSessionVersion`).
    pub fn session_version(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: &str,
        session_id: &str,
    ) -> Result<Option<String>, OpenCodeError> {
        if !is_valid_session_id(session_id) {
            return Ok(None);
        }
        let store = match provider.open(path, BUSY_TIMEOUT_MS) {
            Ok(s) => s,
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                return Ok(None);
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };
        let res = (|| {
            let flavor = store.flavor()?;
            if flavor == StoreFlavor::Unknown {
                return Ok(None);
            }
            store.session_version(flavor, session_id)
        })();
        match res {
            Ok(v) => Ok(v),
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => Ok(None),
            Err(StoreError::Other(msg)) => Err(OpenCodeError::StoreQuery(msg)),
        }
    }

    /// Finds every session whose terminal title matches `terminal_title` (`opencodeSessionsTitled`).
    pub fn sessions_titled(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: Option<&str>,
        terminal_title: &str,
    ) -> Result<Vec<String>, OpenCodeError> {
        let Some(path) = path else {
            return Ok(Vec::new());
        };
        let Some(rest) = terminal_title.strip_prefix("OC | ") else {
            return Ok(Vec::new());
        };
        let start = rest.strip_suffix('\u{2026}').unwrap_or(rest);
        if start.is_empty() {
            return Ok(Vec::new());
        }
        let store = match provider.open(path, 0) {
            Ok(s) => s,
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                return Ok(Vec::new());
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };
        let res = (|| {
            let flavor = store.flavor()?;
            if flavor == StoreFlavor::Unknown {
                return Ok(Vec::new());
            }
            let rows = store.sessions_with_title_prefix(flavor, start)?;
            Ok(rows
                .into_iter()
                .filter_map(|(id, title)| {
                    let t = title?;
                    (opencode_terminal_title(&t) == terminal_title).then_some(id)
                })
                .collect())
        })();
        match res {
            Ok(v) => Ok(v),
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                Ok(Vec::new())
            }
            Err(StoreError::Other(msg)) => Err(OpenCodeError::StoreQuery(msg)),
        }
    }

    /// Filters `ids` to top-level sessions (`parent_id IS NULL`), preserving order and flagging untitled ones (`opencodeRootSessions`).
    pub fn root_sessions(
        &self,
        provider: &dyn OpenCodeStoreProvider,
        path: Option<&str>,
        ids: &[String],
    ) -> Result<Vec<RootSessionInfo>, OpenCodeError> {
        let wanted: Vec<String> = ids
            .iter()
            .filter(|id| is_valid_session_id(id))
            .cloned()
            .collect();
        let Some(path) = path else {
            return Ok(Vec::new());
        };
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let store = match provider.open(path, 0) {
            Ok(s) => s,
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                return Ok(Vec::new());
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };
        let res = (|| {
            let flavor = store.flavor()?;
            if flavor == StoreFlavor::Unknown {
                return Ok(Vec::new());
            }
            store.root_sessions_by_ids(flavor, &wanted)
        })();
        let rows = match res {
            Ok(r) => r,
            Err(StoreError::Missing(_) | StoreError::Unusable(_) | StoreError::Busy(_)) => {
                return Ok(Vec::new());
            }
            Err(StoreError::Other(msg)) => return Err(OpenCodeError::StoreQuery(msg)),
        };
        let untitled_map: HashMap<String, bool> = rows
            .into_iter()
            .map(|(id, title)| {
                let is_untitled = match title {
                    None => true,
                    Some(ref t) if t.is_empty() => true,
                    Some(ref t) => default_title_re().is_some_and(|re| re.is_match(t)),
                };
                (id, is_untitled)
            })
            .collect();
        Ok(wanted
            .into_iter()
            .filter_map(|id| {
                let untitled = *untitled_map.get(&id)?;
                Some(RootSessionInfo { id, untitled })
            })
            .collect())
    }
}
