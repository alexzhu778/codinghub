//! Self-contained 1:1 aligned type stubs and helpers from earlier Ovis batches
//! (`claude-subagents`, `claude-transcript`, `dialogs/shared`, `dialogs/claude`, `shared/protocol`).

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::js_blank::js_trim;

pub const READ_BUDGET: usize = 8 * 1024 * 1024;

/// ECMAScript 25-code-point whitespace character class for `regex::Regex`.
pub const JS_WS_CLASS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

/// Deterministic 64-bit digest over a byte slice using SHA-256 (truncated to 64 bits).
#[must_use]
pub fn digest64(bytes: &[u8]) -> u64 {
    let hash = Sha256::digest(bytes);
    u64::from_le_bytes([
        hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7],
    ])
}

/// File metadata snapshot matching `claude-subagents.ts:plain`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlainFile {
    pub size: u64,
    pub mtime_ms: f64,
    pub id: String,
    pub exact: String,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (String, String, f64) {
    use std::os::unix::fs::MetadataExt;
    let id = format!("{}:{}", meta.dev(), meta.ino());
    let mtime_ms = (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0;
    (id.clone(), id, mtime_ms)
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> (String, String, f64) {
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    let id = format!("0:{}", meta.len());
    (id.clone(), id, mtime_ms)
}

/// Inspect a regular file at `path` via `lstat` (never follows symlinks).
#[must_use]
pub fn plain(path: &Path, max: Option<u64>) -> Option<PlainFile> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let size = meta.len();
    if let Some(limit) = max
        && size > limit
    {
        return None;
    }
    let (id, exact, mtime_ms) = file_identity(&meta);
    Some(PlainFile {
        size,
        mtime_ms,
        id,
        exact,
    })
}

/// Open `path` only if it is still the exact regular file observed by `plain`.
pub fn open_plain(path: &Path, exact: &str, max: Option<u64>) -> Option<(File, u64)> {
    let link_meta = fs::symlink_metadata(path).ok()?;
    if !link_meta.file_type().is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.file_type().is_file() {
        return None;
    }
    let size = opened.len();
    if let Some(limit) = max
        && size > limit
    {
        return None;
    }
    let (_, opened_exact, _) = file_identity(&opened);
    if opened_exact == exact {
        Some((file, size))
    } else {
        None
    }
}

/// Read up to `length` bytes starting at `from` from the verified plain file.
#[must_use]
pub fn read_bytes(path: &Path, exact: &str, from: u64, length: usize) -> Option<Vec<u8>> {
    let (mut file, _size) = open_plain(path, exact, None)?;
    if file.seek(SeekFrom::Start(from)).is_err() {
        return None;
    }
    let mut buf = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    buf.truncate(got);
    Some(buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadLinesResult {
    pub offset: u64,
    pub skipping: bool,
    pub more: bool,
    pub failed: bool,
}

/// Port of `claude-subagents.ts:readLines`.
pub fn read_lines(
    path: &Path,
    from: u64,
    file_size: u64,
    exact: &str,
    limit: usize,
    mut each: impl FnMut(&str, u64),
    skipping: bool,
) -> ReadLinesResult {
    let Some((mut file, _)) = open_plain(path, exact, None) else {
        return ReadLinesResult {
            offset: from,
            skipping,
            more: true,
            failed: true,
        };
    };
    let length = usize::try_from(file_size.saturating_sub(from))
        .unwrap_or(usize::MAX)
        .min(limit);
    if file.seek(SeekFrom::Start(from)).is_err() {
        return ReadLinesResult {
            offset: from,
            skipping,
            more: true,
            failed: true,
        };
    }
    let mut buf = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => {
                return ReadLinesResult {
                    offset: from,
                    skipping,
                    more: true,
                    failed: true,
                };
            }
        }
    }
    let slice = &buf[..got];
    let more = from.saturating_add(got as u64) < file_size;
    let mut start = 0usize;
    if skipping {
        let Some(nl) = slice.iter().position(|&b| b == b'\n') else {
            return ReadLinesResult {
                offset: from.saturating_add(got as u64),
                skipping: true,
                more,
                failed: false,
            };
        };
        start = nl + 1;
    }
    let end = slice
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |idx| idx + 1);
    if end <= start {
        if skipping {
            return ReadLinesResult {
                offset: from.saturating_add(start as u64),
                skipping: false,
                more,
                failed: false,
            };
        }
        return if more && limit >= READ_BUDGET {
            ReadLinesResult {
                offset: from.saturating_add(got as u64),
                skipping: true,
                more,
                failed: false,
            }
        } else {
            ReadLinesResult {
                offset: from.saturating_add(start as u64),
                skipping: false,
                more,
                failed: false,
            }
        };
    }
    let decoded = String::from_utf8_lossy(&slice[start..end]);
    let mut offset = from.saturating_add(start as u64);
    for line in decoded.split('\n') {
        offset = offset.saturating_add(line.len() as u64 + 1);
        if !line.is_empty() {
            each(line, offset);
        }
    }
    ReadLinesResult {
        offset: from.saturating_add(end as u64),
        skipping: false,
        more,
        failed: false,
    }
}

/// LRU-ordered insertion into an `IndexMap` capped at `cap` entries (matches `claude-subagents.ts:remember`).
pub fn remember<V>(map: &mut IndexMap<String, V>, key: String, value: V, cap: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > cap {
        map.shift_remove_index(0);
    }
}

/// POSIX `path.basename(p)` semantics (strips trailing `/`).
#[must_use]
pub fn posix_basename(p: &str) -> &str {
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

/// POSIX `path.basename(p, ext)` semantics.
#[must_use]
pub fn posix_basename_strip_ext<'a>(p: &'a str, ext: &str) -> &'a str {
    let base = posix_basename(p);
    if !ext.is_empty() && base.ends_with(ext) && base.len() > ext.len() {
        &base[..base.len() - ext.len()]
    } else if !ext.is_empty() && base == ext {
        ""
    } else {
        base
    }
}

/// Node `path.dirname(p)` semantics for POSIX paths.
#[must_use]
pub fn node_dirname(p: &Path) -> PathBuf {
    match p.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Truncate a string to at most `max_units` UTF-16 code units (matching JS `.slice(0, max_units)`).
#[must_use]
pub fn slice_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            return &s[..byte_idx];
        }
        units += ch_units;
    }
    s
}

/// Count UTF-16 code units (matching JS `string.length`).
#[must_use]
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Parse an ISO-8601 timestamp string into epoch milliseconds (matching JS `Date.parse`).
#[must_use]
pub fn parse_iso_timestamp_ms(input: &str) -> Option<i64> {
    let s = js_trim(input);
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if bytes.len() == 10 {
        return Some(days * 86_400_000);
    }
    let sep = *bytes.get(10)?;
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = s.get(11..)?;
    let rbytes = rest.as_bytes();
    if rbytes.len() < 5 {
        return None;
    }
    let hour: i64 = rest.get(0..2)?.parse().ok()?;
    if rbytes.get(2) != Some(&b':') {
        return None;
    }
    let minute: i64 = rest.get(3..5)?.parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let mut pos = 5usize;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;
    if rbytes.get(pos) == Some(&b':') {
        pos += 1;
        second = rest.get(pos..pos + 2)?.parse().ok()?;
        if !(0..=59).contains(&second) {
            return None;
        }
        pos += 2;
        if rbytes.get(pos) == Some(&b'.') {
            pos += 1;
            let frac_start = pos;
            while pos < rbytes.len() && rbytes[pos].is_ascii_digit() {
                pos += 1;
            }
            if pos == frac_start {
                return None;
            }
            let frac = &rest[frac_start..pos];
            let mut val: i64 = 0;
            let mut mult: i64 = 100;
            for b in frac.bytes().take(3) {
                val += i64::from(b - b'0') * mult;
                mult /= 10;
            }
            millis = val;
        }
    }
    let tz_offset_ms: i64 = if pos == rbytes.len() {
        0
    } else if rbytes[pos] == b'Z' || rbytes[pos] == b'z' {
        if pos + 1 != rbytes.len() {
            return None;
        }
        0
    } else if rbytes[pos] == b'+' || rbytes[pos] == b'-' {
        let sign: i64 = if rbytes[pos] == b'+' { 1 } else { -1 };
        pos += 1;
        let tz_h: i64 = rest.get(pos..pos + 2)?.parse().ok()?;
        pos += 2;
        if rbytes.get(pos) == Some(&b':') {
            pos += 1;
        }
        let tz_m: i64 = if pos < rbytes.len() {
            let m = rest.get(pos..pos + 2)?.parse().ok()?;
            pos += 2;
            m
        } else {
            0
        };
        if pos != rbytes.len() || !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return None;
        }
        sign * (tz_h * 3_600_000 + tz_m * 60_000)
    } else {
        return None;
    };
    Some(
        days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - tz_offset_ms,
    )
}

/// Format epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ` (matching JS `Date.prototype.toISOString`).
#[must_use]
pub fn format_iso_timestamp(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let hour = rem / 3_600_000;
    let rem = rem % 3_600_000;
    let minute = rem / 60_000;
    let rem = rem % 60_000;
    let second = rem / 1000;
    let millis = rem % 1000;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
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

/// Howard Hinnant's civil-to-days algorithm (epoch 1970-01-01 = 0).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// Command terminal extraction (from claude-subagents.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEnd {
    pub id: String,
    pub at: i64,
    pub status: CommandStatus,
    pub call: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotification {
    pub task_id: String,
    pub tool_use_id: Option<String>,
    pub status: CommandStatus,
    pub summary: String,
    pub result: String,
    pub agent: bool,
}

/// Port of `claude-subagents.ts:taskNotification` (delegated to `ovis-claude-subagents`).
#[must_use]
pub fn task_notification(content: &str) -> Option<TaskNotification> {
    let n = ovis_claude_subagents::task_notification(content)?;
    let status = match n.status {
        ovis_claude_subagents::TerminalStatus::Completed => CommandStatus::Completed,
        ovis_claude_subagents::TerminalStatus::Failed => CommandStatus::Failed,
        ovis_claude_subagents::TerminalStatus::Cancelled => CommandStatus::Cancelled,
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

/// Port of `claude-subagents.ts:commandTerminals` (delegated to `ovis-claude-subagents`).
#[must_use]
pub fn command_terminals(line: &str, session: &str) -> Vec<CommandEnd> {
    ovis_claude_subagents::command_terminals(line, session)
        .into_iter()
        .map(|c| CommandEnd {
            id: c.id,
            at: c.at,
            status: match c.status {
                ovis_claude_subagents::TerminalStatus::Completed => CommandStatus::Completed,
                ovis_claude_subagents::TerminalStatus::Failed => CommandStatus::Failed,
                ovis_claude_subagents::TerminalStatus::Cancelled => CommandStatus::Cancelled,
            },
            call: c.call,
        })
        .collect()
}

// Claude transcript turn-end helpers (from claude-transcript.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeTurnEnd {
    Failed,
    Answered,
    Running,
}

fn local_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^<(?:local-command-(?:stdout|stderr|caveat)|bash-(?:input|stdout|stderr))>")
            .expect("valid regex")
    })
}

fn is_local_line(entry: &Map<String, Value>, content: Option<&Value>) -> bool {
    let Some(text) = content.and_then(Value::as_str) else {
        return false;
    };
    local_line_re().is_match(text)
        && (text.starts_with("<local-command-")
            || (!entry.contains_key("origin") && !entry.contains_key("permissionMode")))
}

/// Port of `claude-transcript.ts:claudeTurnEnd`.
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
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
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
                let stop_tool = message
                    .and_then(|m| m.get("stop_reason"))
                    .and_then(Value::as_str)
                    == Some("tool_use");
                let has_tool_use = content.and_then(Value::as_array).is_some_and(|arr| {
                    arr.iter().any(|b| {
                        b.as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str)
                            == Some("tool_use")
                    })
                });
                end = Some(if stop_tool || has_tool_use {
                    ClaudeTurnEnd::Running
                } else {
                    ClaudeTurnEnd::Answered
                });
            }
            Some("user") if !is_local_line(&entry, content) => {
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

/// Port of `claude-transcript.ts:claudeLastTurnEnd`.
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

/// Port of `claude-transcript.ts:claudeTranscriptStart`.
#[must_use]
pub fn claude_transcript_start(path: &Path, file: &PlainFile, head_bytes: u64) -> Option<i64> {
    let len = usize::try_from(file.size.min(head_bytes)).ok()?;
    let head = read_bytes(path, &file.exact, 0, len)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = head.split('\n').collect();
    if lines.len() <= 1 {
        return None;
    }
    let mut first: Option<i64> = None;
    for line in &lines[..lines.len() - 1] {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        let Value::Object(entry) = val else {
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
            Some("user") if !is_local_line(&entry, content) => {
                let is_tool_result = content.and_then(Value::as_array).is_some_and(|arr| {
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
                    .and_then(parse_iso_timestamp_ms);
                return match (is_tool_result, at) {
                    (false, Some(at_ms)) => Some(first.unwrap_or(at_ms).min(at_ms)),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Dialog helpers (from dialogs/shared.ts & dialogs/claude.ts)
// ---------------------------------------------------------------------------

fn osc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("valid regex")
    })
}

fn solid_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[─━]{8,}$").expect("valid regex")
    })
}

pub use ovis_dialogs_core::claude::claude_rewind_panel_below;
pub use ovis_dialogs_core::shared::{clean_line, normalize_text, strip_ansi};

#[must_use]
pub fn strip_ansi_and_osc(s: &str) -> String {
    let no_csi = strip_ansi(s);
    osc_re().replace_all(&no_csi, "").into_owned()
}

#[must_use]
pub fn is_solid_rule(s: &str) -> bool {
    solid_rule_re().is_match(s)
}

/// Minimal 1:1 stub of `shared/protocol.ts:ClaudeInputPromptStub` for `claude_input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeInputPromptStub {
    pub body: Option<String>,
    pub responder: Option<String>,
}
