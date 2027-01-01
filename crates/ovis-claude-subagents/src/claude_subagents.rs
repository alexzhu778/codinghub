//! Port of `work/ovis/server/claude-subagents.ts` with decoupled command-history provider,
//! self-contained protocol type stubs, 9-engine pruning, and ECMAScript whitespace semantics.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::js_blank::{is_js_whitespace, js_trim, js_trim_start};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const READ_BUDGET: usize = 8 * 1024 * 1024;
pub const PARENT_WINDOW: usize = 16 * 1024 * 1024;
pub const MAX_META_BYTES: u64 = 64 * 1024;
pub const MAX_AGENTS: usize = 200;
pub const MAX_NAMES: usize = 5000;
pub const RECENT_MS: i64 = 24 * 60 * 60 * 1000;
pub const RECENT_LIMIT: usize = 10;
pub const STALE_RECHECK_MS: i64 = 60_000;
pub const TAIL_BYTES: usize = 64 * 1024;
pub const START_SLACK_MS: i64 = 60_000;
pub const ENDS_PER_ID: usize = 4;
pub const TITLE_LENGTH: usize = 120;
pub const DETAIL_HEAD_BYTES: usize = 64 * 1024;
pub const DETAIL_TAIL_BYTES: usize = DETAIL_LIMITS.max_read_bytes - DETAIL_HEAD_BYTES;
pub const DETAIL_RECORD_BYTES: usize = 64 * 1024;
pub const DETAIL_ID_LENGTH: usize = 128;
pub const BUSY_HOLD_MS: i64 = 5000;
pub const LOOP_HOLD_MS: i64 = 60_000;

/// The 9 supported engines (all other engines fall back to generic non-claude handling).
pub const SUPPORTED_ENGINES: [&str; 9] = [
    "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
];

pub const DETAIL_LIMITS: DetailLimits = DetailLimits {
    max_read_bytes: 256 * 1024,
    max_output_bytes: 128 * 1024,
    max_events: 128,
};

const FD_DIR: &str = "/proc/self/fd";

// Unix open(2) flags for safe non-following, non-blocking, directory opens (via libc).
#[cfg(unix)]
const O_NONBLOCK_FLAG: i32 = libc::O_NONBLOCK;
#[cfg(unix)]
const O_DIRECTORY_FLAG: i32 = libc::O_DIRECTORY;
#[cfg(unix)]
const O_NOFOLLOW_FLAG: i32 = libc::O_NOFOLLOW;

#[cfg(not(unix))]
const O_NONBLOCK_FLAG: i32 = 0;
#[cfg(not(unix))]
const O_DIRECTORY_FLAG: i32 = 0;
#[cfg(not(unix))]
const O_NOFOLLOW_FLAG: i32 = 0;

// ---------------------------------------------------------------------------
// 1:1 Aligned Type Stubs (protocol.ts, tasks.ts, claude-command-history.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Lost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalStatus {
    Completed,
    Failed,
    Cancelled,
}

impl From<TerminalStatus> for TaskStatus {
    fn from(s: TerminalStatus) -> Self {
        match s {
            TerminalStatus::Completed => TaskStatus::Completed,
            TerminalStatus::Failed => TaskStatus::Failed,
            TerminalStatus::Cancelled => TaskStatus::Cancelled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetailKind {
    #[serde(rename = "claude-subagent")]
    ClaudeSubagent,
    #[serde(rename = "opencode-subagent")]
    OpencodeSubagent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmoTask {
    pub id: String,
    pub title: String,
    pub category: Option<String>,
    pub model: Option<String>,
    pub status: TaskStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub turns: Option<u64>,
    pub tool_calls: Option<u64>,
    pub tokens: Option<u64>,
    pub detail_kind: Option<DetailKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetailEventKind {
    Text,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailEvent {
    pub kind: DetailEventKind,
    pub text: String,
    pub at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailLimits {
    pub max_read_bytes: usize,
    pub max_output_bytes: usize,
    pub max_events: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundAgentDetailData {
    pub agent_id: String,
    pub session_id: String,
    pub title: Option<String>,
    pub agent: Option<String>,
    pub prompt: Option<String>,
    pub events: Vec<DetailEvent>,
    pub truncated: bool,
    pub incomplete: bool,
    pub limits: DetailLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailRefusal {
    NotFound,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BackgroundAgentDetailResult {
    Detail { detail: BackgroundAgentDetailData },
    Refusal { refusal: DetailRefusal },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionRef {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    pub pane_id: String,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub agent_session: Option<AgentSessionRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEnd {
    pub id: String,
    pub at: i64,
    pub status: TerminalStatus,
    pub call: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryVersion {
    pub id: String,
    pub size: u64,
    #[serde(rename = "mtimeMs")]
    pub mtime_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEnd {
    pub id: String,
    pub at: i64,
    pub status: TerminalStatus,
    pub call: Option<String>,
    pub from: u64,
    pub to: u64,
    pub digest: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEvidence {
    pub version: HistoryVersion,
    pub through: u64,
    pub complete: bool,
    pub ends: Vec<HistoryEnd>,
}

#[must_use]
pub fn same_history(older: &HistoryVersion, newer: &HistoryVersion) -> bool {
    older.id == newer.id
        && newer.size >= older.size
        && (newer.size != older.size || newer.mtime_ms == older.mtime_ms)
}

// ---------------------------------------------------------------------------
// Decoupled CommandHistoryProvider Trait (zero circular dependency)
// ---------------------------------------------------------------------------

pub trait CommandHistoryProvider: Send + Sync {
    fn command_history(
        &self,
        path: &Path,
        limit: u64,
        schedule: bool,
        needed: Option<&HashSet<String>>,
    ) -> Option<HistoryEvidence>;

    fn vouched_ends(&self, path: &Path, id: &str, ends: &[HistoryEnd]) -> Option<Vec<HistoryEnd>>;

    fn watch_command_history(
        &self,
        path: &Path,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn FnOnce() + Send>>;

    fn reset_command_history(&self);
}

#[derive(Debug, Default)]
pub struct NoopCommandHistoryProvider;

impl CommandHistoryProvider for NoopCommandHistoryProvider {
    fn command_history(
        &self,
        _path: &Path,
        _limit: u64,
        _schedule: bool,
        _needed: Option<&HashSet<String>>,
    ) -> Option<HistoryEvidence> {
        None
    }

    fn vouched_ends(
        &self,
        _path: &Path,
        _id: &str,
        _ends: &[HistoryEnd],
    ) -> Option<Vec<HistoryEnd>> {
        None
    }

    fn watch_command_history(
        &self,
        _path: &Path,
        _on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }

    fn reset_command_history(&self) {}
}

// ---------------------------------------------------------------------------
// Optional I/O Hooks (mirrors `detailIo` in TS for deterministic fault injection)
// ---------------------------------------------------------------------------

pub trait DetailIoHooks: Send + Sync {
    fn open_file(&self, path: &Path, flags: i32) -> io::Result<File>;
    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

struct DefaultDetailIo;

impl DetailIoHooks for DefaultDetailIo {
    fn open_file(&self, path: &Path, flags: i32) -> io::Result<File> {
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }

    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        file.read_at(buf, offset)
    }
}

fn detail_io_slot() -> &'static Mutex<Option<Arc<dyn DetailIoHooks>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<dyn DetailIoHooks>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn set_detail_io_hooks(hooks: Option<Arc<dyn DetailIoHooks>>) {
    if let Ok(mut guard) = detail_io_slot().lock() {
        *guard = hooks;
    }
}

fn open_with_hooks(path: &Path, flags: i32) -> io::Result<File> {
    let hook = detail_io_slot().lock().ok().and_then(|g| g.clone());
    match hook {
        Some(h) => h.open_file(path, flags),
        None => DefaultDetailIo.open_file(path, flags),
    }
}

fn read_at_with_hooks(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let hook = detail_io_slot().lock().ok().and_then(|g| g.clone());
    match hook {
        Some(h) => h.read_at(file, buf, offset),
        None => DefaultDetailIo.read_at(file, buf, offset),
    }
}

// ---------------------------------------------------------------------------
// Public Data Structures
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNotification {
    #[serde(rename = "taskId")]
    pub task_id: String,
    #[serde(rename = "toolUseId")]
    pub tool_use_id: Option<String>,
    pub status: TerminalStatus,
    pub summary: String,
    pub result: String,
    pub agent: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlainStat {
    pub size: u64,
    #[serde(rename = "mtimeMs")]
    pub mtime_ms: f64,
    pub id: String,
    pub exact: String,
}

impl PlainStat {
    #[must_use]
    pub fn to_history_version(&self) -> HistoryVersion {
        HistoryVersion {
            id: self.id.clone(),
            size: self.size,
            mtime_ms: self.mtime_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLinesResult {
    pub offset: u64,
    pub skipping: bool,
    pub more: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentsSignature {
    pub sig: String,
    #[serde(rename = "latestMs")]
    pub latest_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentDetail {
    pub title: Option<String>,
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitDetailResult {
    pub prompt: Option<String>,
    pub events: Vec<DetailEvent>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeSubagentState {
    pub tasks: Vec<OmoTask>,
    #[serde(rename = "historyNeeded")]
    pub history_needed: bool,
    #[serde(rename = "historyPending")]
    pub history_pending: bool,
    pub settled: bool,
    pub behind: bool,
    pub watch: Vec<String>,
    pub running: usize,
    #[serde(rename = "turnRunning")]
    pub turn_running: usize,
    #[serde(rename = "promptAt")]
    pub prompt_at: Option<i64>,
    pub resting: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusySource {
    Herdr,
    Chat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSession {
    pub path: String,
    #[serde(rename = "startedAt")]
    pub started_at: Option<i64>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSessionInfo {
    pub path: String,
    pub live: bool,
    #[serde(rename = "startedAt")]
    pub started_at: Option<i64>,
    pub read: u64,
}

// ---------------------------------------------------------------------------
// Time & ISO-8601 Helpers (exact JS Date.parse / toISOString parity)
// ---------------------------------------------------------------------------

#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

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
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parses ISO-8601 date/time strings matching JS `Date.parse` for transcript timestamps.
#[must_use]
pub fn parse_iso_timestamp(input: &str) -> Option<i64> {
    let s = js_trim(input);
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    let mut pos = 0usize;
    let sign = if bytes[pos] == b'+' {
        pos += 1;
        1i64
    } else if bytes[pos] == b'-' {
        pos += 1;
        -1i64
    } else {
        1i64
    };
    let year_len = if bytes.first().copied() == Some(b'+') || bytes.first().copied() == Some(b'-') {
        6
    } else {
        4
    };
    if pos + year_len > bytes.len() {
        return None;
    }
    let year_str = std::str::from_utf8(&bytes[pos..pos + year_len]).ok()?;
    if !year_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = sign * year_str.parse::<i64>().ok()?;
    pos += year_len;

    let mut month: u32 = 1;
    let mut day: u32 = 1;
    if pos < bytes.len() && bytes[pos] == b'-' {
        pos += 1;
        if pos + 2 > bytes.len() {
            return None;
        }
        let m_str = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
        if !m_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        month = m_str.parse::<u32>().ok()?;
        if !(1..=12).contains(&month) {
            return None;
        }
        pos += 2;
        if pos < bytes.len() && bytes[pos] == b'-' {
            pos += 1;
            if pos + 2 > bytes.len() {
                return None;
            }
            let d_str = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
            if !d_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            day = d_str.parse::<u32>().ok()?;
            if day < 1 || day > days_in_month(year, month) {
                return None;
            }
            pos += 2;
        }
    }

    let mut hour: i64 = 0;
    let mut minute: i64 = 0;
    let mut second: i64 = 0;
    let mut millis: i64 = 0;
    let mut tz_offset_ms: i64 = 0;

    if pos < bytes.len() {
        if bytes[pos] != b'T' && bytes[pos] != b't' && bytes[pos] != b' ' {
            return None;
        }
        pos += 1;
        if pos + 5 > bytes.len() || bytes[pos + 2] != b':' {
            return None;
        }
        let h_str = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
        let min_str = std::str::from_utf8(&bytes[pos + 3..pos + 5]).ok()?;
        if !h_str.bytes().all(|b| b.is_ascii_digit())
            || !min_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        hour = h_str.parse::<i64>().ok()?;
        minute = min_str.parse::<i64>().ok()?;
        pos += 5;

        if pos < bytes.len() && bytes[pos] == b':' {
            pos += 1;
            if pos + 2 > bytes.len() {
                return None;
            }
            let s_str = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
            if !s_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            second = s_str.parse::<i64>().ok()?;
            pos += 2;

            if pos < bytes.len() && bytes[pos] == b'.' {
                pos += 1;
                let frac_start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == frac_start {
                    return None;
                }
                let frac = &bytes[frac_start..pos];
                let d0 = i64::from(frac[0] - b'0');
                let d1 = if frac.len() > 1 {
                    i64::from(frac[1] - b'0')
                } else {
                    0
                };
                let d2 = if frac.len() > 2 {
                    i64::from(frac[2] - b'0')
                } else {
                    0
                };
                millis = d0 * 100 + d1 * 10 + d2;
            }
        }

        if hour == 24 && minute == 0 && second == 0 && millis == 0 {
            // valid midnight end-of-day
        } else if !(0..=23).contains(&hour)
            || !(0..=59).contains(&minute)
            || !(0..=59).contains(&second)
        {
            return None;
        }

        if pos < bytes.len() {
            if bytes[pos] == b'Z' || bytes[pos] == b'z' {
                pos += 1;
            } else if bytes[pos] == b'+' || bytes[pos] == b'-' {
                let tz_sign = if bytes[pos] == b'+' { 1i64 } else { -1i64 };
                pos += 1;
                if pos + 2 > bytes.len() {
                    return None;
                }
                let tzh = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
                if !tzh.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let tz_hour = tzh.parse::<i64>().ok()?;
                pos += 2;
                if pos < bytes.len() && bytes[pos] == b':' {
                    pos += 1;
                }
                let tz_min = if pos + 2 <= bytes.len() {
                    let tzm = std::str::from_utf8(&bytes[pos..pos + 2]).ok()?;
                    if !tzm.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    pos += 2;
                    tzm.parse::<i64>().ok()?
                } else {
                    0
                };
                if tz_hour > 23 || tz_min > 59 {
                    return None;
                }
                tz_offset_ms = tz_sign * (tz_hour * 3600 + tz_min * 60) * 1000;
            } else {
                return None;
            }
        }
    }

    if pos != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, i64::from(month), i64::from(day));
    let total_ms = days
        .checked_mul(86_400_000)?
        .checked_add(hour * 3_600_000)?
        .checked_add(minute * 60_000)?
        .checked_add(second * 1000)?
        .checked_add(millis)?
        .checked_sub(tz_offset_ms)?;
    // JS Date range: +/- 8.64e15 ms
    if !(-8_640_000_000_000_000..=8_640_000_000_000_000).contains(&total_ms) {
        return None;
    }
    Some(total_ms)
}

/// Formats epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ`, matching `Date.prototype.toISOString()`.
#[must_use]
pub fn format_iso_timestamp(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let hour = rem / 3_600_000;
    let minute = (rem % 3_600_000) / 60_000;
    let second = (rem % 60_000) / 1000;
    let milli = rem % 1000;
    if (0..=9999).contains(&y) {
        format!("{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
    } else if y < 0 {
        format!(
            "-{:06}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z",
            -y
        )
    } else {
        format!("+{y:06}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
    }
}

fn stamp_val(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_str).and_then(parse_iso_timestamp)
}

fn iso(at: Option<i64>) -> Option<String> {
    at.map(format_iso_timestamp)
}

fn time_of(value: Option<&str>) -> i64 {
    value.and_then(parse_iso_timestamp).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Basic Value & String Helpers (JS semantics)
// ---------------------------------------------------------------------------

fn js_slice_utf16(s: &str, max_units: usize) -> String {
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
    s[..end].to_string()
}

fn text_val(value: Option<&Value>) -> Option<String> {
    let s = value.and_then(Value::as_str)?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(js_slice_utf16(trimmed, 300))
    }
}

fn as_obj(value: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
    value.and_then(Value::as_object)
}

#[must_use]
pub fn is_agent_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[must_use]
pub fn valid_detail_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= DETAIL_ID_LENGTH && is_agent_id(id)
}

/// Inserts `(key, value)` as newest entry in `map` (updating recency if present),
/// evicting the oldest entry if `map.len() > cap`.
pub fn remember<T>(map: &mut IndexMap<String, T>, key: String, value: T, cap: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > cap {
        map.shift_remove_index(0);
    }
}

// ---------------------------------------------------------------------------
// hcNotes (1:1 port from server/transcript-records.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HcNote {
    pub text: String,
    pub source: String,
}

fn parse_from_attr(attrs: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let at_boundary = if i == 0 {
            true
        } else {
            attrs[..i].chars().next_back().is_some_and(is_js_whitespace)
        };
        if at_boundary && attrs[i..].starts_with("from=\"") {
            let start = i + 6;
            if let Some(rel_end) = attrs[start..].find('"') {
                let val = js_trim(&attrs[start..start + rel_end]);
                if !val.is_empty() {
                    return Some(val.to_string());
                }
                return None;
            }
        }
        if let Some(ch) = attrs[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    None
}

/// Parses `<hc ...>...</hc>` notes (returns `None` if text is not exclusively hc notes).
#[must_use]
pub fn hc_notes(input: &str) -> Option<Vec<HcNote>> {
    let mut notes: Vec<HcNote> = Vec::new();
    let mut depth: i32 = 0;
    let mut open: usize = 0;
    let mut attributes = "";
    let mut after: usize = 0;

    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel_lt) = input[pos..].find('<') else {
            break;
        };
        let tag_start = pos + rel_lt;
        let rest = &input[tag_start + 1..];
        let (is_close, after_slash) = if let Some(r) = rest.strip_prefix('/') {
            (true, r)
        } else {
            (false, rest)
        };
        let Some(after_hc) = after_slash.strip_prefix("hc") else {
            pos = tag_start + 1;
            continue;
        };
        let (attr_str, tag_end) = if after_hc.starts_with('>') {
            let end = tag_start + 1 + usize::from(is_close) + 2 + 1;
            ("", end)
        } else if after_hc.chars().next().is_some_and(is_js_whitespace) {
            // Find '>' with no '<' or '>' inside
            let mut end_rel = None;
            for (idx, ch) in after_hc.char_indices() {
                if ch == '<' {
                    break;
                }
                if ch == '>' {
                    end_rel = Some(idx);
                    break;
                }
            }
            let Some(er) = end_rel else {
                pos = tag_start + 1;
                continue;
            };
            let end = tag_start + 1 + usize::from(is_close) + 2 + er + 1;
            (&after_hc[..er], end)
        } else {
            pos = tag_start + 1;
            continue;
        };

        if is_close {
            depth -= 1;
            if depth < 0 {
                return None;
            }
            if depth > 0 {
                pos = tag_end;
                continue;
            }
            let body = js_trim(&input[open..tag_start]);
            if body.is_empty() {
                return None;
            }
            let source = match parse_from_attr(attributes) {
                Some(from) => format!("peer:{from}"),
                None => "hc".to_string(),
            };
            notes.push(HcNote {
                text: body.to_string(),
                source,
            });
            after = tag_end;
        } else {
            let prev_depth = depth;
            depth += 1;
            if prev_depth > 0 {
                pos = tag_end;
                continue;
            }
            if !js_trim(&input[after..tag_start]).is_empty() {
                return None;
            }
            attributes = attr_str;
            open = tag_end;
        }
        pos = tag_end;
    }

    if depth != 0 || notes.is_empty() || !js_trim(&input[after..]).is_empty() {
        return None;
    }
    if notes.len() == 1 || notes.iter().all(|n| n.source == "hc") {
        Some(notes)
    } else {
        None
    }
}

fn strip_pasted_content_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while pos < input.len() {
        let Some(rel) = input[pos..].find('<') else {
            out.push_str(&input[pos..]);
            break;
        };
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        let rest = &input[start..];
        let prefix_len = if rest.starts_with("<pasted_content id=\"") {
            20
        } else if rest.starts_with("</pasted_content id=\"") {
            21
        } else {
            0
        };
        if prefix_len > 0 {
            let after_prefix = &rest[prefix_len..];
            // Match [^"\r\n]{1,64}">
            let mut chars = 0usize;
            let mut byte_idx = 0usize;
            let mut matched_end = None;
            for (idx, ch) in after_prefix.char_indices() {
                if ch == '"' {
                    if (1..=64).contains(&chars) && after_prefix[idx + 1..].starts_with('>') {
                        matched_end = Some(prefix_len + idx + 2);
                    }
                    break;
                }
                if ch == '\r' || ch == '\n' {
                    break;
                }
                chars += 1;
                byte_idx = idx + ch.len_utf8();
                if chars > 64 {
                    break;
                }
            }
            let _ = byte_idx;
            if let Some(skip) = matched_end {
                pos = start + skip;
                continue;
            }
        }
        out.push('<');
        pos = start + 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Task Notifications
// ---------------------------------------------------------------------------

fn extract_tag<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let from = block.find(&open)? + open.len();
    let rel_to = block[from..].find(&close)?;
    Some(js_trim(&block[from..from + rel_to]))
}

#[must_use]
pub fn task_notification(content: &str) -> Option<TaskNotification> {
    let block = js_trim(content);
    if !block.starts_with("<task-notification>") || !block.ends_with("</task-notification>") {
        return None;
    }
    let task_id = extract_tag(block, "task-id")?;
    let raw = extract_tag(block, "status")?;
    let summary = extract_tag(block, "summary")?;
    if !is_agent_id(task_id) {
        return None;
    }
    let from = block.find("<result>");
    let to = block.rfind("</result>");
    let result = match (from, to) {
        (Some(f), Some(t)) if t > f => js_trim(&block[f + "<result>".len()..t]).to_string(),
        _ => String::new(),
    };
    let status = match raw {
        "completed" => TerminalStatus::Completed,
        "failed" | "error" => TerminalStatus::Failed,
        _ => TerminalStatus::Cancelled,
    };
    Some(TaskNotification {
        task_id: task_id.to_string(),
        tool_use_id: extract_tag(block, "tool-use-id").map(ToString::to_string),
        status,
        summary: summary.to_string(),
        result,
        agent: summary.starts_with("Agent \""),
    })
}

fn blocks_in(entry: &serde_json::Map<String, Value>) -> Vec<String> {
    match entry.get("type").and_then(Value::as_str) {
        Some("queue-operation") => {
            if entry.get("operation").and_then(Value::as_str) == Some("enqueue")
                && let Some(c) = entry.get("content").and_then(Value::as_str)
            {
                return vec![c.to_string()];
            }
            Vec::new()
        }
        Some("attachment") => {
            if let Some(att) = as_obj(entry.get("attachment"))
                && att.get("commandMode").and_then(Value::as_str) == Some("task-notification")
                && let Some(p) = att.get("prompt").and_then(Value::as_str)
            {
                return vec![p.to_string()];
            }
            Vec::new()
        }
        Some("user") => {
            let content = as_obj(entry.get("message")).and_then(|m| m.get("content"));
            match content {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| {
                        let b = v.as_object()?;
                        if b.get("type").and_then(Value::as_str) == Some("text") {
                            b.get("text")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        } else {
                            None
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

#[must_use]
pub fn line_notifications(line: &str) -> Vec<TaskNotification> {
    if !line.contains("<task-notification>") {
        return Vec::new();
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    blocks_in(&entry)
        .into_iter()
        .filter_map(|b| task_notification(&b))
        .collect()
}

// ---------------------------------------------------------------------------
// File System & Identity Helpers (100% safe Rust, Linux /proc/self/fd aware)
// ---------------------------------------------------------------------------

fn identity(meta: &fs::Metadata) -> String {
    format!("{}:{}", meta.dev(), meta.ino())
}

fn mtime_ms_of(meta: &fs::Metadata) -> f64 {
    (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1e6
}

fn ctime_ms_of(meta: &fs::Metadata) -> f64 {
    (meta.ctime() as f64) * 1000.0 + (meta.ctime_nsec() as f64) / 1e6
}

fn fd_paths_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        cfg!(target_os = "linux")
            && fs::symlink_metadata(FD_DIR)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false)
    })
}

fn fd_path(file: &File) -> Option<PathBuf> {
    fs::read_link(format!("{FD_DIR}/{}", file.as_raw_fd())).ok()
}

#[must_use]
pub fn plain(path: &Path, max: Option<u64>) -> Option<PlainStat> {
    let meta = fs::symlink_metadata(path).ok()?;
    let size = meta.size();
    if !meta.file_type().is_file() || max.is_some_and(|m| size > m) {
        return None;
    }
    let id = identity(&meta);
    Some(PlainStat {
        size,
        mtime_ms: mtime_ms_of(&meta),
        exact: id.clone(),
        id,
    })
}

fn open_plain(path: &Path, exact: &str, max: Option<u64>) -> Option<(File, u64)> {
    let file = open_with_hooks(path, O_NONBLOCK_FLAG | O_NOFOLLOW_FLAG).ok()?;
    let opened = file.metadata().ok()?;
    let size = opened.size();
    if opened.file_type().is_file() && max.is_none_or(|m| size <= m) && identity(&opened) == exact {
        Some((file, size))
    } else {
        None
    }
}

pub fn read_lines<F>(
    path: &Path,
    from: u64,
    file: &PlainStat,
    limit: usize,
    mut each: F,
    skipping: bool,
) -> ReadLinesResult
where
    F: FnMut(&str, u64),
{
    let size = file.size;
    let Some((fd, _)) = open_plain(path, &file.exact, None) else {
        return ReadLinesResult {
            offset: from,
            skipping,
            more: true,
            failed: true,
        };
    };
    let remaining = size.saturating_sub(from);
    let length = usize::try_from(remaining).unwrap_or(usize::MAX).min(limit);
    let mut buffer = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match read_at_with_hooks(&fd, &mut buffer[got..], from + got as u64) {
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
    let more = from + (got as u64) < size;
    let mut start = 0usize;
    if skipping {
        match buffer[..got].iter().position(|&b| b == b'\n') {
            None => {
                return ReadLinesResult {
                    offset: from + got as u64,
                    skipping: true,
                    more,
                    failed: false,
                };
            }
            Some(nl) => start = nl + 1,
        }
    }
    let end = buffer[..got]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    if end <= start {
        if skipping {
            return ReadLinesResult {
                offset: from + start as u64,
                skipping: false,
                more,
                failed: false,
            };
        }
        return if more && limit >= READ_BUDGET {
            ReadLinesResult {
                offset: from + got as u64,
                skipping: true,
                more,
                failed: false,
            }
        } else {
            ReadLinesResult {
                offset: from + start as u64,
                skipping: false,
                more,
                failed: false,
            }
        };
    }
    let decoded = String::from_utf8_lossy(&buffer[start..end]);
    let mut offset = from + start as u64;
    for line in decoded.split('\n') {
        offset += (line.len() as u64) + 1;
        if !line.is_empty() {
            each(line, offset);
        }
    }
    ReadLinesResult {
        offset: from + end as u64,
        skipping: false,
        more,
        failed: false,
    }
}

#[must_use]
pub fn read_bytes(path: &Path, exact: &str, from: u64, length: usize) -> Option<Vec<u8>> {
    let (fd, _) = open_plain(path, exact, None)?;
    let mut buffer = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        match read_at_with_hooks(&fd, &mut buffer[got..], from + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    buffer.truncate(got);
    Some(buffer)
}

fn read_at_exact(file: &File, from: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; length];
    let mut got = 0usize;
    while got < length {
        let n = read_at_with_hooks(file, &mut buffer[got..], from + got as u64)?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buffer.truncate(got);
    Ok(buffer)
}

// ---------------------------------------------------------------------------
// Folder & File TOCTOU Protection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum LookResult {
    Folder { id: String },
    File { id: String, size: u64 },
    Missing,
    Other,
    Error,
}

fn is_absent_err(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::NotFound) || err.raw_os_error() == Some(20) // ENOTDIR
}

fn look(path: &Path) -> LookResult {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                LookResult::Other
            } else if ft.is_dir() {
                LookResult::Folder {
                    id: identity(&meta),
                }
            } else if ft.is_file() {
                LookResult::File {
                    id: identity(&meta),
                    size: meta.size(),
                }
            } else {
                LookResult::Other
            }
        }
        Err(err) => {
            if is_absent_err(&err) {
                LookResult::Missing
            } else {
                LookResult::Error
            }
        }
    }
}

fn folder_id(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    if ft.is_dir() && !ft.is_symlink() {
        Some(identity(&meta))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct ChainStep {
    path: PathBuf,
    id: String,
}

struct Folder {
    path: PathBuf,
    fd: Option<File>,
    chain: Vec<ChainStep>,
}

fn open_folder(store: &Path, session_id: &str) -> Result<Folder, DetailRefusal> {
    let session_dir = store.join(session_id);
    let path = session_dir.join("subagents");
    let steps = [store.to_path_buf(), session_dir, path.clone()];
    let mut chain = Vec::with_capacity(3);
    for step in steps {
        match look(&step) {
            LookResult::Missing => return Err(DetailRefusal::NotFound),
            LookResult::Folder { id } => chain.push(ChainStep { path: step, id }),
            LookResult::File { .. } | LookResult::Other | LookResult::Error => {
                return Err(DetailRefusal::Unavailable);
            }
        }
    }
    if !fd_paths_supported() {
        return Ok(Folder {
            path,
            fd: None,
            chain,
        });
    }
    let fd = open_with_hooks(&path, O_DIRECTORY_FLAG | O_NOFOLLOW_FLAG)
        .map_err(|_| DetailRefusal::Unavailable)?;
    let opened = fd.metadata().map_err(|_| DetailRefusal::Unavailable)?;
    let last_id = chain.last().map(|s| s.id.as_str());
    if opened.file_type().is_dir()
        && Some(identity(&opened).as_str()) == last_id
        && fd_path(&fd).as_deref() == Some(path.as_path())
    {
        Ok(Folder {
            path,
            fd: Some(fd),
            chain,
        })
    } else {
        Err(DetailRefusal::Unavailable)
    }
}

fn session_id_from_parent(parent_path: &Path) -> String {
    let name = parent_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    name.strip_suffix(".jsonl").unwrap_or(name).to_string()
}

fn subagents_dir(parent_path: &Path) -> PathBuf {
    let s = parent_path.to_string_lossy();
    let stripped = s.strip_suffix(".jsonl").unwrap_or(&s);
    PathBuf::from(stripped).join("subagents")
}

fn session_folder(parent_path: &Path) -> Result<Folder, DetailRefusal> {
    let parent_dir = parent_path.parent().unwrap_or_else(|| Path::new("."));
    let store = fs::canonicalize(parent_dir).map_err(|_| DetailRefusal::Unavailable)?;
    let sid = session_id_from_parent(parent_path);
    open_folder(&store, &sid)
}

fn intact(folder: &Folder) -> bool {
    folder
        .chain
        .iter()
        .all(|step| folder_id(&step.path).as_deref() == Some(step.id.as_str()))
        && match &folder.fd {
            None => true,
            Some(f) => fd_path(f).as_deref() == Some(folder.path.as_path()),
        }
}

struct Opened {
    file: File,
    size: u64,
    id: String,
    path: PathBuf,
    where_path: PathBuf,
}

fn open_in(folder: &Folder, name: &str, max: Option<u64>) -> Result<Opened, DetailRefusal> {
    let path = folder.path.join(name);
    let where_path = match &folder.fd {
        None => path.clone(),
        Some(f) => PathBuf::from(format!("{FD_DIR}/{}/{name}", f.as_raw_fd())),
    };
    let looked = match look(&where_path) {
        LookResult::Missing => return Err(DetailRefusal::NotFound),
        LookResult::Error => return Err(DetailRefusal::Unavailable),
        LookResult::File { id, size } if max.is_none_or(|m| size <= m) => (id, size),
        LookResult::File { .. } | LookResult::Folder { .. } | LookResult::Other => {
            return Err(DetailRefusal::NotFound);
        }
    };
    let file = open_with_hooks(&where_path, O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG)
        .map_err(|_| DetailRefusal::Unavailable)?;
    let opened = file.metadata().map_err(|_| DetailRefusal::Unavailable)?;
    let size = opened.size();
    if opened.file_type().is_file()
        && identity(&opened) == looked.0
        && max.is_none_or(|m| size <= m)
        && (folder.fd.is_none() || fd_path(&file).as_deref() == Some(path.as_path()))
    {
        Ok(Opened {
            file,
            size,
            id: looked.0,
            path,
            where_path,
        })
    } else {
        Err(DetailRefusal::Unavailable)
    }
}

fn still_there(file: &Opened) -> bool {
    match look(&file.where_path) {
        LookResult::File { id, .. } if id == file.id => {}
        _ => return false,
    }
    match file.file.metadata() {
        Ok(meta) if identity(&meta) == file.id => {}
        _ => return false,
    }
    !fd_paths_supported() || fd_path(&file.file).as_deref() == Some(file.path.as_path())
}

// ---------------------------------------------------------------------------
// Background Commands Scanning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CommandLaunch {
    at: i64,
    title: String,
    call: Option<String>,
    seq: u64,
}

#[derive(Debug, Clone)]
struct CommandTold {
    at: i64,
    status: TaskStatus,
    call: Option<String>,
    seq: Option<u64>,
    source_id: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct Commands {
    calls: IndexMap<String, String>,
    launches: IndexMap<String, CommandLaunch>,
    seq: u64,
    ends: IndexMap<String, Vec<CommandTold>>,
    wakeup: Option<String>,
}

const BACKGROUND_TOOLS: [&str; 3] = ["Bash", "Monitor", "ScheduleWakeup"];

fn command_line(line: &str) -> bool {
    BACKGROUND_TOOLS
        .iter()
        .any(|name| line.contains(&format!("\"name\":\"{name}\"")))
        || line.contains("\"backgroundTaskId\"")
        || line.contains("\"local_workflow\"")
        || line.contains("\"timeoutMs\"")
        || line.contains("\"scheduledFor\"")
        || line.contains("\"scheduled_task_fire\"")
        || line.contains("\"task_id\"")
        || line.contains("\"shell_id\"")
}

fn command_ends(
    result: Option<&serde_json::Map<String, Value>>,
    at: i64,
    notices: &[TaskNotification],
) -> Vec<CommandEnd> {
    let mut ends = Vec::new();
    let mut ids = HashSet::new();
    let stopped = result.and_then(|r| {
        if r.get("task_type").and_then(Value::as_str).is_some() {
            r.get("task_id").and_then(Value::as_str)
        } else {
            r.get("shell_id").and_then(Value::as_str)
        }
    });
    if let Some(id) = stopped {
        ids.insert(id.to_string());
        ends.push(CommandEnd {
            id: id.to_string(),
            at,
            status: TerminalStatus::Cancelled,
            call: None,
        });
    }
    for notice in notices {
        if !notice.agent && !ids.contains(&notice.task_id) {
            ids.insert(notice.task_id.clone());
            ends.push(CommandEnd {
                id: notice.task_id.clone(),
                at,
                status: notice.status,
                call: notice.tool_use_id.clone(),
            });
        }
    }
    ends
}

fn scan_commands(
    commands: &mut Commands,
    entry: &serde_json::Map<String, Value>,
    at: Option<i64>,
    notices: &[TaskNotification],
) {
    let Some(at) = at else { return };
    commands.seq += 1;
    let seq = commands.seq;

    let blocks: Vec<&serde_json::Map<String, Value>> = as_obj(entry.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    for block in &blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !BACKGROUND_TOOLS.contains(&name) {
            continue;
        }
        let Some(id) = block.get("id").and_then(Value::as_str) else {
            continue;
        };
        let input = as_obj(block.get("input"));
        let title = input
            .and_then(|i| text_val(i.get("description")))
            .or_else(|| input.and_then(|i| text_val(i.get("command"))))
            .or_else(|| input.and_then(|i| text_val(i.get("reason"))));
        if let Some(t) = title {
            remember(
                &mut commands.calls,
                id.to_string(),
                js_slice_utf16(&t, TITLE_LENGTH),
                512,
            );
        }
    }

    let failed = blocks.iter().any(|b| {
        b.get("type").and_then(Value::as_str) == Some("tool_result")
            && b.get("is_error").and_then(Value::as_bool) == Some(true)
    });
    let result = if failed {
        None
    } else {
        as_obj(entry.get("toolUseResult"))
    };

    let workflow = result.is_some_and(|r| {
        r.get("taskType").and_then(Value::as_str) == Some("local_workflow")
            && r.get("status").and_then(Value::as_str) == Some("async_launched")
    });
    let monitor = result.is_some_and(|r| r.get("timeoutMs").and_then(Value::as_f64).is_some());
    let launched = result.and_then(|r| {
        if workflow || monitor {
            r.get("taskId").and_then(Value::as_str)
        } else {
            r.get("backgroundTaskId").and_then(Value::as_str)
        }
    });

    if let Some(launched_id) = launched.filter(|s| is_agent_id(s)) {
        let call = blocks
            .iter()
            .find_map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    b.get("tool_use_id").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .map(ToString::to_string);
        let title = if workflow {
            result.and_then(|r| text_val(r.get("workflowName")))
        } else {
            call.as_deref().and_then(|c| commands.calls.get(c).cloned())
        };
        remember(
            &mut commands.launches,
            launched_id.to_string(),
            CommandLaunch {
                at,
                title: title.unwrap_or_else(|| "Background command".to_string()),
                call: call.clone(),
                seq,
            },
            MAX_NAMES,
        );
        if let Some(c) = call {
            commands.calls.shift_remove(&c);
        }
    }

    let scheduled = result.and_then(|r| r.get("scheduledFor").and_then(Value::as_f64));
    let fired = entry.get("type").and_then(Value::as_str) == Some("system")
        && entry.get("subtype").and_then(Value::as_str) == Some("scheduled_task_fire")
        && entry.get("taskKind").and_then(Value::as_str) == Some("loop");

    let mut ends = command_ends(result, at, notices);
    if (fired || scheduled.is_some())
        && commands.wakeup.is_some()
        && let Some(wk) = commands.wakeup.take()
    {
        ends.push(CommandEnd {
            id: wk,
            at,
            status: TerminalStatus::Completed,
            call: None,
        });
    }

    let wakeup_call = blocks.iter().find_map(|b| {
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            b.get("tool_use_id").and_then(Value::as_str)
        } else {
            None
        }
    });
    if let (Some(sched), Some(wk_call)) = (scheduled, wakeup_call)
        && sched > 0.0
        && is_agent_id(wk_call)
    {
        let title = commands
            .calls
            .get(wk_call)
            .cloned()
            .unwrap_or_else(|| "Wakeup".to_string());
        remember(
            &mut commands.launches,
            wk_call.to_string(),
            CommandLaunch {
                at,
                title,
                call: Some(wk_call.to_string()),
                seq,
            },
            MAX_NAMES,
        );
        commands.calls.shift_remove(wk_call);
        commands.wakeup = Some(wk_call.to_string());
    }

    for end in ends {
        let end_status: TaskStatus = end.status.into();
        let mut told = commands.ends.get(&end.id).cloned().unwrap_or_default();
        if told
            .iter()
            .any(|k| k.at == end.at && k.status == end_status && k.call == end.call)
        {
            continue;
        }
        told.push(CommandTold {
            at: end.at,
            status: end_status,
            call: end.call,
            seq: Some(seq),
            source_id: None,
        });
        if told.len() > ENDS_PER_ID {
            let drain = told.len() - ENDS_PER_ID;
            told.drain(..drain);
        }
        remember(&mut commands.ends, end.id, told, MAX_NAMES);
    }
}

#[must_use]
pub fn command_terminals(line: &str, session: &str) -> Vec<CommandEnd> {
    if !line.contains("<task-notification>")
        && !line.contains("\"task_id\"")
        && !line.contains("\"shell_id\"")
    {
        return Vec::new();
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if entry.contains_key("sessionId")
        && entry.get("sessionId").and_then(Value::as_str) != Some(session)
    {
        return Vec::new();
    }
    let Some(at) = stamp_val(entry.get("timestamp")) else {
        return Vec::new();
    };
    let failed = as_obj(entry.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|v| {
                v.as_object().is_some_and(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_result")
                        && b.get("is_error").and_then(Value::as_bool) == Some(true)
                })
            })
        });
    let result = if failed {
        None
    } else {
        as_obj(entry.get("toolUseResult"))
    };
    let notices: Vec<TaskNotification> = blocks_in(&entry)
        .into_iter()
        .filter_map(|b| task_notification(&b))
        .collect();
    command_ends(result, at, &notices)
        .into_iter()
        .filter(|e| e.id.encode_utf16().count() <= 300)
        .collect()
}

// ---------------------------------------------------------------------------
// Parent Transcript Scanning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Start {
    end: u64,
    at: Option<i64>,
    turn: bool,
}

#[derive(Debug, Clone)]
struct EchoSnapshot {
    command: Option<String>,
    rest_at: Option<u64>,
    prompt_at: Option<i64>,
    turn_open: bool,
    starts: Vec<Start>,
}

#[derive(Debug, Clone)]
struct NoteEntry {
    at: i64,
    status: TerminalStatus,
}

#[derive(Debug, Clone)]
struct ResultEntry {
    at: i64,
    error: bool,
}

#[derive(Debug, Clone)]
struct Parent {
    version: HistoryVersion,
    history_limit: u64,
    id: String,
    offset: u64,
    skipping: bool,
    windowed: bool,
    first_at: Option<i64>,
    behind: bool,
    notes: HashMap<String, NoteEntry>,
    calls: HashSet<String>,
    results: HashMap<String, ResultEntry>,
    commands: Commands,
    stop_calls: IndexMap<String, String>,
    stops: IndexMap<String, i64>,
    prompt_at: Option<i64>,
    rest_at: Option<u64>,
    whole: bool,
    starts: Vec<Start>,
    turn_open: bool,
    loop_at: Option<u64>,
    loop_time: Option<i64>,
    echo: Option<EchoSnapshot>,
    answered: bool,
    stopping: bool,
    hooked: bool,
}

fn turn_at(parent: &Parent) -> Option<u64> {
    parent.starts.iter().rev().find(|s| s.turn).map(|s| s.end)
}

fn open_turn(parent: &mut Parent, end: u64, at: Option<i64>) {
    if parent.turn_open {
        return;
    }
    parent.turn_open = true;
    add_start(
        parent,
        Start {
            end,
            at,
            turn: true,
        },
    );
}

fn add_start(parent: &mut Parent, start: Start) {
    if let Some(last) = parent.starts.last_mut()
        && last.end == start.end
    {
        last.turn = last.turn || start.turn;
        return;
    }
    parent.starts.push(start);
    if parent.starts.len() > 64 {
        parent.starts.remove(0);
    }
}

fn extract_timestamp_fast(line: &str) -> Option<i64> {
    let marker = "\"timestamp\":\"";
    let start = line.find(marker)? + marker.len();
    let end = line[start..].find('"')?;
    if end == 0 {
        return None;
    }
    parse_iso_timestamp(&line[start..start + end])
}

fn has_command_echo(line: &str) -> bool {
    line.contains("\"content\":\"<command-name>")
        || line.contains("\"content\":\"<command-message>")
        || line.contains("\"content\":\"<command-args>")
}

fn has_slash_re(line: &str) -> bool {
    let marker = "\"role\":\"user\",\"content\":\"/";
    let mut pos = 0usize;
    while let Some(rel) = line[pos..].find(marker) {
        let after = pos + rel + marker.len();
        if let Some(ch) = line[after..].chars().next()
            && ch != '"'
            && !is_js_whitespace(ch)
        {
            return true;
        }
        pos = pos + rel + 1;
    }
    false
}

fn command_of(line: &str) -> Option<String> {
    // 1. /"role":"user","content":"\/([^"\s\\]+)/
    let marker1 = "\"role\":\"user\",\"content\":\"/";
    if let Some(idx) = line.find(marker1) {
        let rest = &line[idx + marker1.len()..];
        let mut end = 0usize;
        for (i, ch) in rest.char_indices() {
            if ch == '"' || ch == '\\' || is_js_whitespace(ch) {
                break;
            }
            end = i + ch.len_utf8();
        }
        if end > 0 {
            return Some(rest[..end].to_string());
        }
    }
    // 2. /"content":"(?:<command-message>[^<]*<\/command-message>(?:\\n|\s)*)?<command-name>\/?([^<\s]+)<\/command-name>/
    let marker2 = "\"content\":\"";
    let mut search_pos = 0usize;
    while let Some(rel) = line[search_pos..].find(marker2) {
        let mut rest = &line[search_pos + rel + marker2.len()..];
        if let Some(after_msg_open) = rest.strip_prefix("<command-message>")
            && let Some(close_idx) = after_msg_open.find("</command-message>")
            && !after_msg_open[..close_idx].contains('<')
        {
            rest = &after_msg_open[close_idx + "</command-message>".len()..];
            // Skip (?:\\n|\s)*
            loop {
                if let Some(r) = rest.strip_prefix("\\n") {
                    rest = r;
                } else if let Some(ch) = rest.chars().next() {
                    if is_js_whitespace(ch) {
                        rest = &rest[ch.len_utf8()..];
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        if let Some(after_cn) = rest.strip_prefix("<command-name>") {
            let after_slash = after_cn.strip_prefix('/').unwrap_or(after_cn);
            let mut end = 0usize;
            for (i, ch) in after_slash.char_indices() {
                if ch == '<' || is_js_whitespace(ch) {
                    break;
                }
                end = i + ch.len_utf8();
            }
            if end > 0 && after_slash[end..].starts_with("</command-name>") {
                return Some(after_slash[..end].to_string());
            }
        }
        search_pos = search_pos + rel + 1;
    }
    None
}

fn has_local_output(line: &str) -> bool {
    line.contains("\"content\":\"<local-command-stdout>")
        || line.contains("\"content\":\"<local-command-stderr>")
}

fn has_bash_re(line: &str) -> bool {
    line.contains("\"content\":\"<bash-input>")
        || line.contains("\"content\":\"<bash-stdout>")
        || line.contains("\"content\":\"<bash-stderr>")
}

fn has_local_caveat(line: &str) -> bool {
    line.contains("\"content\":\"<local-command-caveat>")
}

fn has_self_resumed_re(line: &str) -> bool {
    line.contains("\"turnOrigin\":\"scheduled\"")
        || line.contains("\"turnOrigin\":\"task_notification\"")
        || line.contains("\"wakeupSource\":\"")
}

fn origin_kind(entry: &serde_json::Map<String, Value>) -> Option<&str> {
    match entry.get("origin") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Object(m)) => m.get("kind").and_then(Value::as_str),
        _ => None,
    }
}

fn prompted(entry: &serde_json::Map<String, Value>) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    let content = as_obj(entry.get("message")).and_then(|m| m.get("content"));
    let text_only = match content {
        Some(Value::Array(arr)) => arr.iter().all(|b| {
            b.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("text")
        }),
        _ => true,
    };
    let joined = if text_only {
        blocks_in(entry).join("\n")
    } else {
        String::new()
    };
    if joined.contains("<hc") && hc_notes(&strip_pasted_content_tags(&joined)).is_some() {
        return false;
    }
    if let Some(Value::Array(arr)) = content
        && arr.iter().any(|b| {
            b.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("tool_result")
        })
    {
        return false;
    }
    if let Some(kind) = origin_kind(entry) {
        return kind == "human";
    }
    if entry
        .get("permissionMode")
        .and_then(Value::as_str)
        .is_none()
    {
        return false;
    }
    let flat = blocks_in(entry).join("");
    !js_trim_start(&flat).starts_with("<task-notification>")
}

fn echoed(entry: &serde_json::Map<String, Value>, line: &str) -> bool {
    if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || !has_command_echo(line)
    {
        return false;
    }
    match origin_kind(entry) {
        None | Some("human") => true,
        Some(_) => false,
    }
}

fn acknowledgement(
    entry: &serde_json::Map<String, Value>,
    block: &serde_json::Map<String, Value>,
) -> bool {
    if as_obj(entry.get("toolUseResult"))
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        == Some("async_launched")
    {
        return true;
    }
    let words = match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| p.as_object()?.get("text")?.as_str())
            .collect::<String>(),
        _ => String::new(),
    };
    words.starts_with("Async agent launched")
}

fn self_resumed(parent: &mut Parent, line: &str, end: u64) {
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let origin = entry.get("turnOrigin").and_then(Value::as_str);
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || (origin != Some("scheduled")
            && origin != Some("task_notification")
            && entry.get("wakeupSource").and_then(Value::as_str).is_none())
    {
        return;
    }
    parent.loop_at = Some(end);
    parent.loop_time = stamp_val(entry.get("timestamp"));
}

fn ends_turn(line: &str) -> bool {
    if !line.contains("\"stop_reason\":\"end_turn\"") {
        return false;
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let Some(message) = as_obj(entry.get("message")) else {
        return false;
    };
    let has_tool_use = message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_use")
            })
        });
    entry.get("type").and_then(Value::as_str) == Some("assistant")
        && entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
        && entry.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true)
        && entry.get("isVirtual").and_then(Value::as_bool) != Some(true)
        && message.get("stop_reason").and_then(Value::as_str) == Some("end_turn")
        && !has_tool_use
}

fn rests(parent: &mut Parent, written: Option<i64>, end: u64) {
    parent.rest_at = written.map(|_| end);
    if parent.rest_at.is_some() {
        parent.turn_open = false;
        parent.loop_at = None;
    }
}

fn scan_parent_line(parent: &mut Parent, line: &str, end: u64) {
    let user = line.contains("\"type\":\"user\"");
    let own = !line.contains("\"origin\":") && !line.contains("\"permissionMode\":");
    let local = !line.contains("\"isSidechain\":true")
        && ((user
            && own
            && (has_local_output(line)
                || has_bash_re(line)
                || (has_local_caveat(line) && line.contains("\"isMeta\":true"))))
            || line.contains("\"subtype\":\"local_command\""));

    if local {
        if line.contains("\"content\":\"<bash-input>") {
            add_start(
                parent,
                Start {
                    end,
                    at: extract_timestamp_fast(line),
                    turn: false,
                },
            );
        }
        if has_local_output(line)
            && let Some(echo) = parent.echo.take()
        {
            parent.rest_at = echo.rest_at;
            parent.prompt_at = echo.prompt_at;
            parent.turn_open = echo.turn_open;
            parent.starts = echo.starts;
        }
    } else if line.contains("\"subtype\":\"turn_duration\"") {
        parent.echo = None;
        if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
            && entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
        {
            if parent.answered {
                parent.hooked = false;
            }
            parent.answered = false;
            parent.stopping = false;
            rests(parent, stamp_val(entry.get("timestamp")), end);
        }
    } else if line.contains("\"subtype\":\"stop_hook_summary\"") {
        if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
            && entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
        {
            let has_context = entry
                .get("hookAdditionalContext")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let stopped = entry.get("preventedContinuation").and_then(Value::as_bool) == Some(true);
            parent.hooked = true;
            if !stopped && has_context {
                parent.rest_at = None;
            } else if parent.answered || (stopped && parent.stopping) {
                rests(parent, stamp_val(entry.get("timestamp")), end);
            }
            parent.answered = false;
            parent.stopping = false;
        }
    } else if line.contains("\"subtype\":\"scheduled_task_fire\"")
        && !line.contains("\"isSidechain\":true")
    {
        if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
            && entry.get("type").and_then(Value::as_str) == Some("system")
        {
            let written = stamp_val(entry.get("timestamp"));
            if entry.get("isSidechain").and_then(Value::as_bool) != Some(true) {
                parent.loop_at = Some(end);
                parent.loop_time = written;
                parent.answered = false;
                parent.stopping = false;
            }
            if entry.get("taskKind").and_then(Value::as_str) == Some("loop") {
                parent.echo = None;
                parent.rest_at = None;
                open_turn(parent, end, written);
            }
        }
    } else if user && line.contains("\"isCompactSummary\":true") {
        // compaction summary runs no turn
    } else if (line.contains("\"type\":\"user\"")
        || line.contains("\"type\":\"assistant\"")
        || line.contains("\"type\":\"api-request\""))
        && !line.contains("\"isSidechain\":true")
        && !line.contains("\"type\":\"progress\"")
    {
        let echo = user && own && (has_command_echo(line) || has_slash_re(line));
        let command = if echo { command_of(line) } else { None };
        parent.echo = if !echo {
            None
        } else if parent.echo.as_ref().is_some_and(|e| e.command == command) {
            parent.echo.clone()
        } else {
            Some(EchoSnapshot {
                command,
                rest_at: parent.rest_at,
                prompt_at: parent.prompt_at,
                turn_open: parent.turn_open,
                starts: parent.starts.clone(),
            })
        };
        parent.rest_at = None;
        let written = extract_timestamp_fast(line);
        open_turn(parent, end, written);
        if user && has_self_resumed_re(line) {
            self_resumed(parent, line, end);
        }
        if parent.answered
            && (line.contains("\"type\":\"api-request\"")
                || (user && !line.contains("\"isMeta\":true")))
        {
            parent.hooked = false;
        }
        parent.answered = ends_turn(line);
        parent.stopping = parent.answered
            || (parent.stopping
                && user
                && line.contains("\"isMeta\":true")
                && !has_self_resumed_re(line));
        if parent.answered && !parent.hooked {
            rests(parent, written, end);
        }
    } else if line.contains("\"queued_command\"")
        && !line.contains("\"isSidechain\":true")
        && let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
        && entry.get("type").and_then(Value::as_str) == Some("attachment")
        && let Some(att) = as_obj(entry.get("attachment"))
        && att.get("type").and_then(Value::as_str) == Some("queued_command")
    {
        add_start(
            parent,
            Start {
                end,
                at: stamp_val(entry.get("timestamp")),
                turn: false,
            },
        );
        parent.echo = None;
        parent.answered = false;
        parent.stopping = false;
        if att.get("commandMode").and_then(Value::as_str) == Some("prompt") {
            parent.rest_at = None;
        }
    }

    let mentioned = line.contains("<task-notification>");
    let calling = line.contains("\"name\":\"Agent\"") || line.contains("\"name\":\"Task\"");
    let answering = !parent.calls.is_empty() && line.contains("\"tool_result\"");
    let commanding = command_line(line);
    let prompting = line.contains("\"type\":\"user\"") && !line.contains("\"tool_use_id\"");
    if !mentioned && !calling && !answering && !commanding && !prompting {
        return;
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let at = stamp_val(entry.get("timestamp"));
    if prompting && !local && (prompted(&entry) || echoed(&entry, line)) {
        if let Some(ts) = at {
            parent.prompt_at = Some(ts);
        }
        add_start(
            parent,
            Start {
                end,
                at,
                turn: true,
            },
        );
        parent.turn_open = true;
    }
    let notices: Vec<TaskNotification> = if mentioned {
        blocks_in(&entry)
            .into_iter()
            .filter_map(|b| task_notification(&b))
            .collect()
    } else {
        Vec::new()
    };
    if let Some(ts) = at {
        for notice in &notices {
            if notice.agent {
                let replace = parent
                    .notes
                    .get(&notice.task_id)
                    .is_none_or(|known| ts >= known.at);
                if replace {
                    parent.notes.insert(
                        notice.task_id.clone(),
                        NoteEntry {
                            at: ts,
                            status: notice.status,
                        },
                    );
                }
            }
        }
    }
    if commanding || !notices.is_empty() {
        scan_commands(&mut parent.commands, &entry, at, &notices);
    }
    if let Some(Value::Array(content)) = as_obj(entry.get("message")).and_then(|m| m.get("content"))
    {
        for value in content {
            let Some(block) = value.as_object() else {
                continue;
            };
            if commanding {
                scan_stop(parent, &entry, block, at);
            }
            if calling
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
                && matches!(
                    block.get("name").and_then(Value::as_str),
                    Some("Agent" | "Task")
                )
            {
                if let Some(id) = block.get("id").and_then(Value::as_str) {
                    parent.calls.insert(id.to_string());
                }
            } else if answering
                && block.get("type").and_then(Value::as_str) == Some("tool_result")
                && let (Some(ts), Some(call_id)) =
                    (at, block.get("tool_use_id").and_then(Value::as_str))
                && parent.calls.contains(call_id)
                && !acknowledgement(&entry, block)
            {
                parent.results.insert(
                    call_id.to_string(),
                    ResultEntry {
                        at: ts,
                        error: block.get("is_error").and_then(Value::as_bool) == Some(true),
                    },
                );
            }
        }
    }
    if parent.calls.len() > MAX_NAMES {
        parent.calls.clear();
    }
    if parent.stop_calls.len() > MAX_NAMES {
        parent.stop_calls.clear();
    }
    if parent.results.len() > MAX_NAMES {
        parent.results.clear();
    }
}

fn scan_stop(
    parent: &mut Parent,
    entry: &serde_json::Map<String, Value>,
    block: &serde_json::Map<String, Value>,
    at: Option<i64>,
) {
    if block.get("type").and_then(Value::as_str) == Some("tool_use")
        && block.get("name").and_then(Value::as_str) == Some("TaskStop")
    {
        if let Some(id) = block.get("id").and_then(Value::as_str)
            && let Some(asked) = as_obj(block.get("input")).and_then(|i| text_val(i.get("task_id")))
        {
            remember(&mut parent.stop_calls, id.to_string(), asked, MAX_NAMES);
        }
        return;
    }
    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
        return;
    }
    let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
        return;
    };
    let Some(asked) = parent.stop_calls.shift_remove(call_id) else {
        return;
    };
    let Some(ts) = at else { return };
    if block.get("is_error").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let answered = as_obj(entry.get("toolUseResult"))
        .and_then(|r| r.get("task_id"))
        .and_then(Value::as_str);
    let mut ids = vec![asked];
    if let Some(ans) = answered
        && !ids.iter().any(|x| x == ans)
    {
        ids.push(ans.to_string());
    }
    for id in ids {
        remember(&mut parent.stops, id, ts, MAX_NAMES);
    }
}

// ---------------------------------------------------------------------------
// Subagent Meta, Work, Tail & Listing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Meta {
    title: Option<String>,
    name: Option<String>,
    agent: Option<String>,
    tool_use_id: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedMeta {
    key: String,
    meta: Option<Meta>,
}

#[derive(Debug, Clone)]
struct Work {
    id: String,
    offset: u64,
    skipping: bool,
    behind: bool,
    hungry: bool,
    first_at: Option<i64>,
    last_at: Option<i64>,
    dispatch_at: Option<i64>,
    model: Option<String>,
    turns: u64,
    tool_calls: u64,
    tokens: Option<u64>,
    last_message: Option<String>,
    turn_ended_at: Option<i64>,
    commands: Commands,
}

#[derive(Debug, Clone)]
struct Tail {
    known: bool,
    first_at: Option<i64>,
    last_at: Option<i64>,
    dispatch_at: Option<i64>,
    turn_ended_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct CachedTail {
    id: String,
    key: String,
    tail: Tail,
}

#[derive(Debug, Clone)]
struct CachedListing {
    sig: String,
    read_at: i64,
    ids: Vec<String>,
    chain: Vec<ChainStep>,
}

#[derive(Debug, Clone)]
struct StaleEntry {
    at: i64,
    ids: HashSet<String>,
}

fn is_dispatch(entry: &serde_json::Map<String, Value>) -> bool {
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        || entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    if blocks_in(entry)
        .iter()
        .any(|b| js_trim_start(b).starts_with("<task-notification>"))
    {
        return false;
    }
    match as_obj(entry.get("message")).and_then(|m| m.get("content")) {
        Some(Value::String(s)) => !js_trim(s).is_empty(),
        Some(Value::Array(arr)) => {
            arr.iter().any(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("text")
            }) && !arr.iter().any(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_result")
            })
        }
        _ => false,
    }
}

fn approved_shutdown(entry: &serde_json::Map<String, Value>) -> bool {
    let Some(result) = as_obj(entry.get("toolUseResult")) else {
        return false;
    };
    let req_ok = result
        .get("request_id")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("shutdown-"));
    let msg_ok = result
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("Shutdown approved"));
    result.get("success").and_then(Value::as_bool) == Some(true) && req_ok && msg_ok
}

fn turn_after(
    entry: &serde_json::Map<String, Value>,
    at: Option<i64>,
    turn_ended_at: Option<i64>,
) -> Option<i64> {
    match entry.get("type").and_then(Value::as_str) {
        Some("user") => {
            if approved_shutdown(entry) {
                at
            } else {
                None
            }
        }
        Some("assistant") => {
            if as_obj(entry.get("message"))
                .and_then(|m| m.get("stop_reason"))
                .and_then(Value::as_str)
                == Some("end_turn")
            {
                at
            } else {
                None
            }
        }
        _ => turn_ended_at,
    }
}

fn folder_version(dir: &Path) -> (String, f64) {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            let mtime = mtime_ms_of(&meta);
            let ctime = ctime_ms_of(&meta);
            (
                format!("{}:{}:{mtime}:{ctime}", meta.dev(), meta.ino()),
                mtime.max(ctime),
            )
        }
        _ => ("-".to_string(), 0.0),
    }
}

fn stale_fresh(known: Option<&StaleEntry>, now: i64) -> bool {
    known.is_some_and(|k| now >= k.at && now - k.at < STALE_RECHECK_MS)
}

// ---------------------------------------------------------------------------
// Ordered JSON Value (preserves insertion order for tool_use JSON.stringify)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum OrderedValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<OrderedValue>),
    Object(IndexMap<String, OrderedValue>),
}

impl<'de> Deserialize<'de> for OrderedValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = OrderedValue;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }
            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(OrderedValue::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OrderedValue::Number(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OrderedValue::Number(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(
                    serde_json::Number::from_f64(v)
                        .map_or(OrderedValue::Null, OrderedValue::Number),
                )
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OrderedValue::String(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OrderedValue::String(v))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(OrderedValue::Null)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(OrderedValue::Null)
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element()? {
                    vec.push(elem);
                }
                Ok(OrderedValue::Array(vec))
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut obj = IndexMap::new();
                while let Some((k, v)) = map.next_entry::<String, OrderedValue>()? {
                    obj.insert(k, v);
                }
                Ok(OrderedValue::Object(obj))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl Serialize for OrderedValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            OrderedValue::Null => serializer.serialize_unit(),
            OrderedValue::Bool(b) => serializer.serialize_bool(*b),
            OrderedValue::Number(n) => n.serialize(serializer),
            OrderedValue::String(s) => serializer.serialize_str(s),
            OrderedValue::Array(a) => a.serialize(serializer),
            OrderedValue::Object(m) => m.serialize(serializer),
        }
    }
}

impl OrderedValue {
    fn as_object(&self) -> Option<&IndexMap<String, OrderedValue>> {
        match self {
            OrderedValue::Object(m) => Some(m),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            OrderedValue::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            OrderedValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[OrderedValue]> {
        match self {
            OrderedValue::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Background Agent Detail Reading
// ---------------------------------------------------------------------------

fn user_text_ordered(entry: &IndexMap<String, OrderedValue>) -> Option<String> {
    let content = entry
        .get("message")
        .and_then(OrderedValue::as_object)
        .and_then(|m| m.get("content"))?;
    match content {
        OrderedValue::String(s) => {
            if js_trim(s).is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
        OrderedValue::Array(arr) => {
            if arr.iter().any(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(OrderedValue::as_str)
                    == Some("tool_result")
            }) {
                return None;
            }
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|b| {
                    let o = b.as_object()?;
                    if o.get("type").and_then(OrderedValue::as_str) == Some("text") {
                        o.get("text").and_then(OrderedValue::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            let joined = parts.join("\n");
            if js_trim(&joined).is_empty() {
                None
            } else {
                Some(joined)
            }
        }
        _ => None,
    }
}

fn cut_utf8(s: &str, max: usize) -> String {
    let bytes = s.as_bytes();
    let slice = &bytes[..bytes.len().min(max)];
    let lossy = String::from_utf8_lossy(slice);
    lossy.trim_end_matches('\u{FFFD}').to_string()
}

struct ReadDetailOut {
    prompt: Option<String>,
    events: Vec<DetailEvent>,
    truncated: bool,
    incomplete: bool,
    foreign: bool,
}

struct DetailReader<'a> {
    session_id: &'a str,
    agent_id: &'a str,
    incomplete: bool,
    foreign: bool,
    prompt: Option<String>,
    dispatch_open: bool,
    events: Vec<DetailEvent>,
}

impl<'a> DetailReader<'a> {
    fn skipped(&mut self, promptable: bool) {
        self.incomplete = true;
        if promptable {
            self.dispatch_open = false;
        }
    }

    fn take(&mut self, chunk: &[u8], from: usize, to: usize, promptable: bool) {
        let decoded = String::from_utf8_lossy(&chunk[from..to]);
        for line in decoded.split('\n') {
            if line.is_empty() {
                continue;
            }
            if line.len() > DETAIL_RECORD_BYTES {
                self.skipped(promptable);
                continue;
            }
            let Ok(OrderedValue::Object(entry)) = serde_json::from_str::<OrderedValue>(line) else {
                self.skipped(promptable);
                continue;
            };
            let entry_type = entry.get("type").and_then(OrderedValue::as_str);
            let is_content = matches!(entry_type, Some("user" | "assistant"));
            let is_sidechain = entry.get("isSidechain").and_then(OrderedValue::as_bool);
            let declared = is_sidechain == Some(false)
                || (entry.contains_key("sessionId")
                    && entry.get("sessionId").and_then(OrderedValue::as_str)
                        != Some(self.session_id))
                || (entry.contains_key("agentId")
                    && entry.get("agentId").and_then(OrderedValue::as_str) != Some(self.agent_id));
            if declared
                || (is_content
                    && (is_sidechain != Some(true)
                        || entry.get("sessionId").and_then(OrderedValue::as_str)
                            != Some(self.session_id)
                        || entry.get("agentId").and_then(OrderedValue::as_str)
                            != Some(self.agent_id)))
            {
                self.foreign = true;
                return;
            }
            let at = iso(entry
                .get("timestamp")
                .and_then(OrderedValue::as_str)
                .and_then(parse_iso_timestamp));
            if entry_type == Some("user") {
                if promptable
                    && self.dispatch_open
                    && entry.get("isMeta").and_then(OrderedValue::as_bool) != Some(true)
                    && entry
                        .get("isCompactSummary")
                        .and_then(OrderedValue::as_bool)
                        != Some(true)
                {
                    self.prompt = user_text_ordered(&entry);
                    self.dispatch_open = false;
                }
                continue;
            }
            if entry_type != Some("assistant") {
                continue;
            }
            let blocks = entry
                .get("message")
                .and_then(OrderedValue::as_object)
                .and_then(|m| m.get("content"))
                .and_then(OrderedValue::as_array);
            if let Some(arr) = blocks {
                for value in arr {
                    let Some(block) = value.as_object() else {
                        continue;
                    };
                    let btype = block.get("type").and_then(OrderedValue::as_str);
                    if btype == Some("text") {
                        if let Some(t) = block.get("text").and_then(OrderedValue::as_str)
                            && !js_trim(t).is_empty()
                        {
                            self.events.push(DetailEvent {
                                kind: DetailEventKind::Text,
                                text: t.to_string(),
                                at: at.clone(),
                            });
                        }
                    } else if btype == Some("tool_use")
                        && let Some(name) = block.get("name").and_then(OrderedValue::as_str)
                        && !name.is_empty()
                    {
                        let input_json = match block.get("input") {
                            None => "{}".to_string(),
                            Some(inp) => {
                                serde_json::to_string(inp).unwrap_or_else(|_| "{}".to_string())
                            }
                        };
                        self.events.push(DetailEvent {
                            kind: DetailEventKind::Tool,
                            text: format!("{} {input_json}", js_trim(name)),
                            at: at.clone(),
                        });
                    }
                }
            }
        }
    }

    fn complete(&mut self, chunk: &[u8], start: usize, promptable: bool) {
        let end = chunk.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        if end > start && !self.foreign {
            self.take(chunk, start, end, promptable);
        }
        if end < chunk.len() {
            self.skipped(promptable);
        }
    }
}

fn read_detail_records(
    file: &File,
    size: u64,
    session_id: &str,
    agent_id: &str,
) -> io::Result<ReadDetailOut> {
    let gap = size > DETAIL_LIMITS.max_read_bytes as u64;
    let mut reader = DetailReader {
        session_id,
        agent_id,
        incomplete: false,
        foreign: false,
        prompt: None,
        dispatch_open: true,
        events: Vec::new(),
    };

    if !gap {
        let buf = read_at_exact(file, 0, size as usize)?;
        reader.complete(&buf, 0, true);
    } else {
        let head = read_at_exact(file, 0, DETAIL_HEAD_BYTES)?;
        reader.complete(&head, 0, true);
        let from = size - DETAIL_TAIL_BYTES as u64;
        let tail = read_at_exact(file, from, DETAIL_TAIL_BYTES)?;
        let start = if tail.first().copied() == Some(b'\n') {
            1
        } else {
            reader.incomplete = true;
            tail.iter()
                .position(|&b| b == b'\n')
                .map_or(tail.len(), |i| i + 1)
        };
        if !reader.foreign {
            reader.complete(&tail, start, false);
        }
    }

    Ok(ReadDetailOut {
        prompt: reader.prompt,
        events: reader.events,
        truncated: gap,
        incomplete: reader.incomplete,
        foreign: reader.foreign,
    })
}

#[must_use]
pub fn fit_detail(
    mut prompt: Option<String>,
    mut events: Vec<DetailEvent>,
    mut truncated: bool,
) -> FitDetailResult {
    if events.len() > DETAIL_LIMITS.max_events {
        let drain = events.len() - DETAIL_LIMITS.max_events;
        events.drain(..drain);
        truncated = true;
    }
    let mut left = DETAIL_LIMITS.max_output_bytes;
    if let Some(p) = prompt.as_mut() {
        if p.len() > left {
            *p = cut_utf8(p, left);
            truncated = true;
        }
        left = left.saturating_sub(p.len());
    }
    let mut first = events.len();
    while first > 0 {
        let bytes = events[first - 1].text.len();
        if bytes > left {
            break;
        }
        left -= bytes;
        first -= 1;
    }
    if first > 0 {
        events.drain(..first);
        truncated = true;
    }
    FitDetailResult {
        prompt,
        events,
        truncated,
    }
}

#[must_use]
pub fn background_agent_detail(parent_path: &Path, agent_id: &str) -> BackgroundAgentDetailResult {
    if !valid_detail_id(agent_id) || plain(parent_path, None).is_none() {
        return BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable,
        };
    }
    let session_id = session_id_from_parent(parent_path);
    let folder = match session_folder(parent_path) {
        Ok(f) => f,
        Err(refusal) => return BackgroundAgentDetailResult::Refusal { refusal },
    };
    let meta_opened = match open_in(
        &folder,
        &format!("agent-{agent_id}.meta.json"),
        Some(MAX_META_BYTES),
    ) {
        Ok(m) => m,
        Err(refusal) => return BackgroundAgentDetailResult::Refusal { refusal },
    };
    let bytes = match read_at_exact(&meta_opened.file, 0, meta_opened.size as usize) {
        Ok(b) => {
            if !still_there(&meta_opened) {
                return BackgroundAgentDetailResult::Refusal {
                    refusal: DetailRefusal::Unavailable,
                };
            }
            b
        }
        Err(_) => {
            return BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::Unavailable,
            };
        }
    };
    drop(meta_opened);

    let record = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        });
    let Some(record) = record else {
        return BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound,
        };
    };
    let agent_type = text_val(record.get("agentType"));
    if agent_type.is_none() {
        return BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound,
        };
    }

    let file_opened = match open_in(&folder, &format!("agent-{agent_id}.jsonl"), None) {
        Ok(f) => f,
        Err(refusal) => return BackgroundAgentDetailResult::Refusal { refusal },
    };
    let read = match read_detail_records(&file_opened.file, file_opened.size, &session_id, agent_id)
    {
        Ok(r) => {
            if !still_there(&file_opened) {
                return BackgroundAgentDetailResult::Refusal {
                    refusal: DetailRefusal::Unavailable,
                };
            }
            r
        }
        Err(_) => {
            return BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::Unavailable,
            };
        }
    };
    drop(file_opened);

    if !intact(&folder) {
        return BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable,
        };
    }
    if read.foreign {
        return BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound,
        };
    }
    let fitted = fit_detail(read.prompt, read.events, read.truncated);
    BackgroundAgentDetailResult::Detail {
        detail: BackgroundAgentDetailData {
            agent_id: agent_id.to_string(),
            session_id,
            title: text_val(record.get("description")).or_else(|| text_val(record.get("name"))),
            agent: agent_type,
            prompt: fitted.prompt,
            events: fitted.events,
            truncated: fitted.truncated,
            incomplete: read.incomplete,
            limits: DETAIL_LIMITS,
        },
    }
}

#[must_use]
pub fn subagent_details<'a, I>(parent_path: &Path, ids: I) -> IndexMap<String, SubagentDetail>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut found = IndexMap::new();
    let mut seen = HashSet::new();
    let mut wanted = Vec::new();
    for id in ids {
        if is_agent_id(id) && seen.insert(id.to_string()) {
            wanted.push(id.to_string());
        }
    }
    if wanted.is_empty() {
        return found;
    }
    let Ok(folder) = session_folder(parent_path) else {
        return found;
    };
    for id in wanted {
        let Ok(meta) = open_in(
            &folder,
            &format!("agent-{id}.meta.json"),
            Some(MAX_META_BYTES),
        ) else {
            continue;
        };
        let record = if still_there(&meta) {
            read_at_exact(&meta.file, 0, meta.size as usize)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|v| match v {
                    Value::Object(m) => Some(m),
                    _ => None,
                })
        } else {
            None
        };
        drop(meta);
        if let Some(record) = record {
            found.insert(
                id,
                SubagentDetail {
                    title: text_val(record.get("description"))
                        .or_else(|| text_val(record.get("name"))),
                    agent: text_val(record.get("agentType")),
                },
            );
        }
    }
    if intact(&folder) {
        found
    } else {
        IndexMap::new()
    }
}

// ---------------------------------------------------------------------------
// Stateful Scanner (encapsulates module-level caches)
// ---------------------------------------------------------------------------

pub struct SubagentScanner {
    parents: IndexMap<String, Parent>,
    metas: IndexMap<String, CachedMeta>,
    works: IndexMap<String, Work>,
    tails: IndexMap<String, CachedTail>,
    listings: IndexMap<String, CachedListing>,
    stale_agents: IndexMap<String, StaleEntry>,
    previous: IndexMap<String, HashMap<String, OmoTask>>,
    history_provider: Arc<dyn CommandHistoryProvider>,
}

impl Default for SubagentScanner {
    fn default() -> Self {
        Self::new(Arc::new(NoopCommandHistoryProvider))
    }
}

impl SubagentScanner {
    #[must_use]
    pub fn new(history_provider: Arc<dyn CommandHistoryProvider>) -> Self {
        Self {
            parents: IndexMap::new(),
            metas: IndexMap::new(),
            works: IndexMap::new(),
            tails: IndexMap::new(),
            listings: IndexMap::new(),
            stale_agents: IndexMap::new(),
            previous: IndexMap::new(),
            history_provider,
        }
    }

    pub fn set_history_provider(&mut self, provider: Arc<dyn CommandHistoryProvider>) {
        self.history_provider = provider;
    }

    pub fn forget_subagents(&mut self) {
        self.history_provider.reset_command_history();
        self.parents.clear();
        self.metas.clear();
        self.works.clear();
        self.tails.clear();
        self.listings.clear();
        self.stale_agents.clear();
        self.previous.clear();
    }

    fn scan_parent(&mut self, path: &Path) -> Option<Parent> {
        let stat = plain(path, None)?;
        let key = path.to_string_lossy().into_owned();
        let stat_ver = stat.to_history_version();
        let needs_new = self.parents.get(&key).is_none_or(|p| {
            p.id != stat.id || p.offset > stat.size || !same_history(&p.version, &stat_ver)
        });
        let mut parent = if needs_new {
            let from = stat.size.saturating_sub(PARENT_WINDOW as u64);
            Parent {
                version: stat_ver.clone(),
                history_limit: if from > 0 { stat.size } else { 0 },
                id: stat.id.clone(),
                offset: from,
                skipping: from > 0,
                windowed: from > 0,
                first_at: None,
                behind: false,
                notes: HashMap::new(),
                calls: HashSet::new(),
                results: HashMap::new(),
                commands: Commands::default(),
                stop_calls: IndexMap::new(),
                stops: IndexMap::new(),
                prompt_at: None,
                rest_at: None,
                whole: false,
                starts: Vec::new(),
                turn_open: false,
                loop_at: None,
                loop_time: None,
                echo: None,
                answered: false,
                stopping: false,
                hooked: false,
            }
        } else {
            self.parents.shift_remove(&key)?
        };

        parent.version = stat_ver;
        if parent.offset >= stat.size {
            parent.behind = false;
        }
        let mut left = PARENT_WINDOW as u64;
        while parent.offset < stat.size && left > 0 {
            if parent.skipping {
                parent.rest_at = None;
            }
            let p_offset = parent.offset;
            let p_skipping = parent.skipping;
            let read = read_lines(
                path,
                p_offset,
                &stat,
                READ_BUDGET,
                |line, end| {
                    if parent.first_at.is_none() {
                        parent.first_at = extract_timestamp_fast(line);
                    }
                    scan_parent_line(&mut parent, line, end);
                },
                p_skipping,
            );
            let consumed = read.offset.saturating_sub(parent.offset);
            parent.offset = read.offset;
            parent.skipping = read.skipping;
            parent.behind = read.more;
            parent.whole = read.offset >= stat.size && !read.skipping;
            if read.skipping {
                parent.rest_at = None;
                parent.echo = None;
                parent.answered = false;
                parent.stopping = false;
                open_turn(&mut parent, read.offset, None);
            }
            left = left.saturating_sub(consumed);
            if consumed == 0 {
                break;
            }
        }

        let snapshot = parent.clone();
        remember(&mut self.parents, key, parent, 256);
        Some(snapshot)
    }

    fn read_meta(&mut self, path: &Path, where_path: &Path) -> Option<Meta> {
        let stat = plain(where_path, Some(MAX_META_BYTES))?;
        let key_str = format!("{}:{}:{}", stat.id, stat.mtime_ms, stat.size);
        let cache_key = path.to_string_lossy().into_owned();
        if let Some(known) = self.metas.get(&cache_key)
            && known.key == key_str
        {
            return known.meta.clone();
        }
        let (file, size) = open_plain(where_path, &stat.exact, Some(MAX_META_BYTES))?;
        let bytes = read_at_exact(&file, 0, size as usize).ok()?;
        let parsed = serde_json::from_slice::<Value>(&bytes).ok()?;
        let meta = parsed.as_object().map(|record| Meta {
            title: text_val(record.get("description")).or_else(|| text_val(record.get("name"))),
            name: text_val(record.get("name")),
            agent: text_val(record.get("agentType")),
            tool_use_id: text_val(record.get("toolUseId")),
        });
        remember(
            &mut self.metas,
            cache_key,
            CachedMeta {
                key: key_str,
                meta: meta.clone(),
            },
            4096,
        );
        meta
    }

    fn scan_work(
        &mut self,
        path: &Path,
        where_path: &Path,
        budget_left: &mut usize,
    ) -> Option<Work> {
        let stat = plain(where_path, None)?;
        let cache_key = path.to_string_lossy().into_owned();
        let needs_new = self
            .works
            .get(&cache_key)
            .is_none_or(|w| w.id != stat.id || w.offset > stat.size);
        let mut work = if needs_new {
            Work {
                id: stat.id.clone(),
                offset: 0,
                skipping: false,
                behind: false,
                hungry: false,
                first_at: None,
                last_at: None,
                dispatch_at: None,
                model: None,
                turns: 0,
                tool_calls: 0,
                tokens: None,
                last_message: None,
                turn_ended_at: None,
                commands: Commands::default(),
            }
        } else {
            self.works.shift_remove(&cache_key)?
        };

        if work.offset >= stat.size {
            work.behind = false;
            work.hungry = false;
            let snap = work.clone();
            remember(&mut self.works, cache_key, work, 4096);
            return Some(snap);
        }
        if *budget_left == 0 {
            work.behind = true;
            work.hungry = true;
            let snap = work.clone();
            remember(&mut self.works, cache_key, work, 4096);
            return Some(snap);
        }

        let limit = (*budget_left).min(READ_BUDGET);
        let w_offset = work.offset;
        let w_skipping = work.skipping;
        let read = read_lines(
            where_path,
            w_offset,
            &stat,
            limit,
            |line, _| {
                let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
                    return;
                };
                let at = stamp_val(entry.get("timestamp"));
                if let Some(ts) = at {
                    if work.first_at.is_none() {
                        work.first_at = Some(ts);
                    }
                    work.last_at = Some(ts);
                }
                if let Some(ts) = at
                    && is_dispatch(&entry)
                {
                    work.dispatch_at = Some(ts);
                }
                work.turn_ended_at = turn_after(&entry, at, work.turn_ended_at);
                let notices: Vec<TaskNotification> = if line.contains("<task-notification>") {
                    blocks_in(&entry)
                        .into_iter()
                        .filter_map(|b| task_notification(&b))
                        .collect()
                } else {
                    Vec::new()
                };
                if !notices.is_empty() || command_line(line) {
                    scan_commands(&mut work.commands, &entry, at, &notices);
                }
                if entry.get("type").and_then(Value::as_str) != Some("assistant") {
                    return;
                }
                let message = as_obj(entry.get("message"));
                let msg_id = message.and_then(|m| text_val(m.get("id")));
                if msg_id.is_none() || msg_id != work.last_message {
                    work.turns += 1;
                }
                work.last_message = msg_id;
                if let Some(Value::Array(arr)) = message.and_then(|m| m.get("content")) {
                    for b in arr {
                        if b.as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str)
                            == Some("tool_use")
                        {
                            work.tool_calls += 1;
                        }
                    }
                }
                if let Some(model) = message.and_then(|m| text_val(m.get("model")))
                    && !model.starts_with('<')
                {
                    work.model = Some(model);
                }
                if let Some(usage) = message.and_then(|m| as_obj(m.get("usage"))) {
                    let sum: u64 = [
                        "input_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                        "output_tokens",
                    ]
                    .iter()
                    .map(|name| {
                        usage
                            .get(*name)
                            .and_then(Value::as_f64)
                            .map_or(0, |v| v as u64)
                    })
                    .sum();
                    work.tokens = Some(sum);
                }
            },
            w_skipping,
        );
        let consumed = read.offset.saturating_sub(work.offset) as usize;
        *budget_left = budget_left.saturating_sub(consumed);
        work.hungry = read.offset == work.offset && read.more && limit < READ_BUDGET;
        work.offset = read.offset;
        work.skipping = read.skipping;
        work.behind = read.more;
        let snap = work.clone();
        remember(&mut self.works, cache_key, work, 4096);
        Some(snap)
    }

    fn read_tail(&mut self, path: &Path, where_path: &Path, stat: &PlainStat) -> Tail {
        let key = format!("{}:{}", stat.size, stat.mtime_ms);
        let cache_key = path.to_string_lossy().into_owned();
        if let Some(kept) = self.tails.get(&cache_key)
            && kept.id == stat.id
            && kept.key == key
        {
            return kept.tail.clone();
        }
        let prev_first = self
            .tails
            .get(&cache_key)
            .filter(|k| k.id == stat.id)
            .and_then(|k| k.tail.first_at);
        let mut tail = Tail {
            known: false,
            first_at: prev_first,
            last_at: None,
            dispatch_at: None,
            turn_ended_at: None,
        };
        if stat.size == 0 {
            tail.known = true;
            return tail;
        }
        let from = stat.size.saturating_sub(TAIL_BYTES as u64);
        let len = (stat.size - from) as usize;
        let Some(chunk) = read_bytes(where_path, &stat.exact, from, len) else {
            return tail;
        };
        let end = chunk.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let start = if from == 0 {
            0
        } else {
            chunk.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1)
        };
        let mut decisive = false;
        if end > start {
            let decoded = String::from_utf8_lossy(&chunk[start..end]);
            for line in decoded.split('\n') {
                let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let at = stamp_val(entry.get("timestamp"));
                if let Some(ts) = at {
                    if from == 0 && tail.first_at.is_none() {
                        tail.first_at = Some(ts);
                    }
                    tail.last_at = Some(ts);
                }
                if let Some(ts) = at
                    && is_dispatch(&entry)
                {
                    tail.dispatch_at = Some(ts);
                }
                if matches!(
                    entry.get("type").and_then(Value::as_str),
                    Some("user" | "assistant")
                ) {
                    decisive = true;
                }
                tail.turn_ended_at = turn_after(&entry, at, tail.turn_ended_at);
            }
        }
        tail.known = (from == 0 && end > 0) || decisive;
        if tail.first_at.is_none()
            && from > 0
            && let Some(head) = read_bytes(where_path, &stat.exact, 0, TAIL_BYTES)
            && let Some(nl) = head.iter().position(|&b| b == b'\n')
        {
            let first_line = String::from_utf8_lossy(&head[..nl]);
            if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(&first_line) {
                tail.first_at = stamp_val(entry.get("timestamp"));
            }
        }
        remember(
            &mut self.tails,
            cache_key,
            CachedTail {
                id: stat.id.clone(),
                key,
                tail: tail.clone(),
            },
            4096,
        );
        tail
    }

    fn agent_ids(&mut self, parent_path: &Path, folder: Option<&Folder>) -> Vec<String> {
        let dir = subagents_dir(parent_path);
        let dir_key = dir.to_string_lossy().into_owned();
        let (sig, latest_ms) = folder_version(&dir);
        let Some(folder) = folder else {
            self.listings.shift_remove(&dir_key);
            return Vec::new();
        };
        if sig == "-" {
            self.listings.shift_remove(&dir_key);
            return Vec::new();
        }
        if let Some(known) = self.listings.get(&dir_key)
            && known.sig == sig
            && (known.read_at as f64) - latest_ms >= 1000.0
            && known
                .chain
                .iter()
                .all(|step| folder_id(&step.path).as_deref() == Some(step.id.as_str()))
        {
            return known.ids.clone();
        }
        let read_path = match &folder.fd {
            None => folder.path.clone(),
            Some(f) => PathBuf::from(format!("{FD_DIR}/{}", f.as_raw_fd())),
        };
        let Ok(entries) = fs::read_dir(&read_path) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        for entry in entries.take(MAX_NAMES) {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            if let Some(name_str) = name.to_str()
                && let Some(id) = name_str
                    .strip_prefix("agent-")
                    .and_then(|s| s.strip_suffix(".meta.json"))
                && is_agent_id(id)
            {
                ids.push(id.to_string());
            }
        }
        if !intact(folder) {
            return Vec::new();
        }
        remember(
            &mut self.listings,
            dir_key,
            CachedListing {
                sig,
                read_at: now_ms(),
                ids: ids.clone(),
                chain: folder.chain.clone(),
            },
            256,
        );
        ids
    }

    #[must_use]
    pub fn subagents_signature(
        &self,
        parent_path: &Path,
        watch: &[String],
        now: i64,
    ) -> SubagentsSignature {
        let dir = subagents_dir(parent_path);
        let dir_key = dir.to_string_lossy().into_owned();
        let (folder_sig, folder_latest) = folder_version(&dir);
        let mut watched = Vec::with_capacity(1 + watch.len());
        watched.push(plain(parent_path, None));
        for id in watch {
            watched.push(plain(&dir.join(format!("agent-{id}.jsonl")), None));
        }
        let stale = self.stale_agents.get(&dir_key);
        let old = match stale {
            None => "-".to_string(),
            Some(s) if s.ids.is_empty() => "0".to_string(),
            Some(s) if stale_fresh(Some(s), now) => s.at.to_string(),
            Some(_) => "due".to_string(),
        };
        let watched_str = watched
            .iter()
            .enumerate()
            .map(|(index, stat)| match stat {
                Some(s) => format!(
                    "{}:{}:{}:{}",
                    s.id,
                    s.size,
                    s.mtime_ms,
                    index > 0 && (now as f64) - s.mtime_ms > RECENT_MS as f64
                ),
                None => "-".to_string(),
            })
            .collect::<Vec<_>>()
            .join(",");
        let latest_ms = watched
            .iter()
            .filter_map(|s| s.as_ref().map(|st| st.mtime_ms))
            .fold(folder_latest, f64::max);
        SubagentsSignature {
            sig: format!("{folder_sig}:{old}:{}:{watched_str}", watch.join(",")),
            latest_ms,
        }
    }

    #[must_use]
    pub fn background_command(&mut self, parent_path: &Path, id: &str) -> bool {
        if self
            .scan_parent(parent_path)
            .is_some_and(|p| p.commands.launches.contains_key(id))
        {
            return true;
        }
        let dir_prefix = format!(
            "{}{}",
            subagents_dir(parent_path).to_string_lossy(),
            std::path::MAIN_SEPARATOR
        );
        self.works.iter().any(|(path, work)| {
            path.starts_with(&dir_prefix) && work.commands.launches.contains_key(id)
        })
    }

    pub fn claude_subagent_state(
        &mut self,
        parent_path: &Path,
        live: bool,
        now: i64,
        since: Option<i64>,
        history: Option<Option<&HistoryEvidence>>,
    ) -> ClaudeSubagentState {
        let dir = subagents_dir(parent_path);
        let dir_key = dir.to_string_lossy().into_owned();
        let parent_key = parent_path.to_string_lossy().into_owned();
        let folder = session_folder(parent_path).ok();
        let in_folder = |name: &str| -> PathBuf {
            match &folder {
                None => dir.join(name),
                Some(f) => match &f.fd {
                    None => f.path.join(name),
                    Some(fd) => PathBuf::from(format!("{FD_DIR}/{}/{name}", fd.as_raw_fd())),
                },
            }
        };

        let known_stale = self.stale_agents.get(&dir_key).cloned();
        let skip: Option<HashSet<String>> = if stale_fresh(known_stale.as_ref(), now) {
            known_stale.as_ref().map(|k| k.ids.clone())
        } else {
            None
        };
        let mut stale = HashSet::new();
        let ids = self.agent_ids(parent_path, folder.as_ref());
        let mut files: Vec<(String, f64, PlainStat)> = Vec::new();
        for id in ids {
            if skip.as_ref().is_some_and(|s| s.contains(&id)) {
                stale.insert(id);
                continue;
            }
            if let Some(stat) = plain(&in_folder(&format!("agent-{id}.jsonl")), None) {
                if (now as f64) - stat.mtime_ms > RECENT_MS as f64 {
                    stale.insert(id);
                } else {
                    let m = stat.mtime_ms;
                    files.push((id, m, stat));
                }
            }
        }
        files.sort_by(|a, b| {
            let a_key = dir.join(format!("agent-{}.jsonl", a.0));
            let b_key = dir.join(format!("agent-{}.jsonl", b.0));
            let a_hungry = u8::from(
                self.works
                    .get(a_key.to_string_lossy().as_ref())
                    .is_some_and(|w| w.hungry),
            );
            let b_hungry = u8::from(
                self.works
                    .get(b_key.to_string_lossy().as_ref())
                    .is_some_and(|w| w.hungry),
            );
            b_hungry.cmp(&a_hungry).then_with(|| b.1.total_cmp(&a.1))
        });
        files.truncate(MAX_AGENTS);

        let stale_at = if skip.is_some() {
            known_stale.map_or(now, |k| k.at)
        } else {
            now
        };
        remember(
            &mut self.stale_agents,
            dir_key.clone(),
            StaleEntry {
                at: stale_at,
                ids: stale,
            },
            256,
        );

        let parent = self.scan_parent(parent_path);
        if parent.is_none() && files.is_empty() {
            return ClaudeSubagentState {
                tasks: Vec::new(),
                history_needed: false,
                history_pending: false,
                settled: true,
                behind: false,
                watch: Vec::new(),
                running: 0,
                turn_running: 0,
                prompt_at: None,
                resting: false,
            };
        }

        let mut budget_left = READ_BUDGET;
        let mut behind = false;
        let mut running: Vec<OmoTask> = Vec::new();
        let mut ended: Vec<OmoTask> = Vec::new();
        let prompt_at = parent.as_ref().and_then(|p| p.prompt_at);
        let mut turn_running = 0usize;
        let mut all: HashMap<String, OmoTask> = HashMap::new();
        let mut sources: Vec<Commands> = Vec::new();
        if let Some(p) = &parent {
            sources.push(p.commands.clone());
        }
        let mut halts: HashMap<usize, i64> = HashMap::new();
        let mut settled = parent.as_ref().is_some_and(|p| !p.behind);

        let keep = |task: OmoTask,
                    dispatched: i64,
                    all: &mut HashMap<String, OmoTask>,
                    running: &mut Vec<OmoTask>,
                    ended: &mut Vec<OmoTask>,
                    turn_running: &mut usize| {
            all.insert(task.id.clone(), task.clone());
            if task.status == TaskStatus::Running {
                running.push(task);
                if prompt_at.is_none_or(|p| dispatched >= p) {
                    *turn_running += 1;
                }
            } else {
                let at = {
                    let e = time_of(task.ended_at.as_deref());
                    if e != 0 {
                        e
                    } else {
                        time_of(task.started_at.as_deref())
                    }
                };
                if at != 0 && now - at <= RECENT_MS {
                    ended.push(task);
                }
            }
        };

        for (id, _mtime, stat) in &files {
            let meta_path = dir.join(format!("agent-{id}.meta.json"));
            let work_path = dir.join(format!("agent-{id}.jsonl"));
            let meta = self.read_meta(&meta_path, &in_folder(&format!("agent-{id}.meta.json")));
            let work = self.scan_work(
                &work_path,
                &in_folder(&format!("agent-{id}.jsonl")),
                &mut budget_left,
            );
            if work.as_ref().is_some_and(|w| w.behind) {
                behind = true;
            }
            let work_source_idx = if let Some(w) = &work {
                let idx = sources.len();
                sources.push(w.commands.clone());
                Some(idx)
            } else {
                None
            };
            let (Some(meta), Some(work)) = (meta, work) else {
                settled = false;
                continue;
            };
            if work.behind {
                settled = false;
            }
            let tail = self.read_tail(&work_path, &in_folder(&format!("agent-{id}.jsonl")), stat);
            let view = if tail.known {
                Some((tail.last_at, tail.turn_ended_at))
            } else if work.behind {
                None
            } else {
                Some((work.last_at, work.turn_ended_at))
            };
            let Some((view_last_at, view_turn_ended_at)) = view else {
                settled = false;
                continue;
            };
            let counted = !work.behind;
            let first_at = tail.first_at.or(work.first_at);

            #[derive(Clone, Copy)]
            struct EndCand {
                at: i64,
                status: TaskStatus,
                turn: bool,
                is_halted: bool,
            }

            let note = parent.as_ref().and_then(|p| p.notes.get(id));
            let answer = meta
                .tool_use_id
                .as_deref()
                .and_then(|tid| parent.as_ref().and_then(|p| p.results.get(tid)));
            let told = match (note, answer) {
                (Some(n), Some(a)) if n.at >= a.at => Some(EndCand {
                    at: n.at,
                    status: n.status.into(),
                    turn: false,
                    is_halted: false,
                }),
                (Some(n), None) => Some(EndCand {
                    at: n.at,
                    status: n.status.into(),
                    turn: false,
                    is_halted: false,
                }),
                (_, Some(a)) => Some(EndCand {
                    at: a.at,
                    status: if a.error {
                        TaskStatus::Failed
                    } else {
                        TaskStatus::Completed
                    },
                    turn: false,
                    is_halted: false,
                }),
                (None, None) => None,
            };
            let stopped = view_turn_ended_at.map(|at| EndCand {
                at,
                status: TaskStatus::Completed,
                turn: true,
                is_halted: false,
            });
            let mut stops_at = Vec::new();
            if let Some(at) = parent.as_ref().and_then(|p| p.stops.get(id)).copied() {
                stops_at.push(at);
            }
            if let Some(name) = meta.name.as_deref()
                && let Some(at) = parent.as_ref().and_then(|p| p.stops.get(name)).copied()
            {
                stops_at.push(at);
            }
            let stop_at = stops_at.into_iter().max();
            let halted = match (stop_at, first_at) {
                (Some(sat), Some(fat))
                    if fat <= sat
                        && !work.behind
                        && tail
                            .dispatch_at
                            .unwrap_or(0)
                            .max(work.dispatch_at.unwrap_or(0))
                            <= sat =>
                {
                    Some(EndCand {
                        at: sat,
                        status: TaskStatus::Cancelled,
                        turn: true,
                        is_halted: true,
                    })
                }
                _ => None,
            };

            let mut end: Option<EndCand> = None;
            for cand in [told, stopped, halted].into_iter().flatten() {
                if end.is_none_or(|cur| cand.at >= cur.at) {
                    end = Some(cand);
                }
            }
            if let (Some(e), Some(src_idx)) = (end, work_source_idx)
                && e.is_halted
            {
                halts.insert(src_idx, e.at);
            }

            let status;
            let ended_at;
            if let Some(e) = end.filter(|e| {
                e.turn || view_last_at.is_none() || view_last_at.is_some_and(|la| la <= e.at)
            }) {
                status = e.status;
                ended_at = Some(e.at);
            } else if let Some(p) = &parent {
                if p.behind {
                    let Some(old) = self.previous.get(&parent_key).and_then(|m| m.get(id)) else {
                        continue;
                    };
                    status = if old.status == TaskStatus::Lost {
                        TaskStatus::Running
                    } else {
                        old.status
                    };
                    ended_at = if status == TaskStatus::Running {
                        None
                    } else {
                        let t = time_of(old.ended_at.as_deref());
                        if t == 0 { None } else { Some(t) }
                    };
                } else if p.windowed && p.first_at.is_some_and(|fa| view_last_at.unwrap_or(0) < fa)
                {
                    continue;
                } else {
                    status = TaskStatus::Running;
                    ended_at = None;
                }
            } else {
                continue;
            }

            let orphan = status == TaskStatus::Running
                && since.is_some_and(|s| view_last_at.is_some_and(|la| la < s - START_SLACK_MS));
            let lost = status == TaskStatus::Running && (!live || orphan);
            let task = OmoTask {
                id: id.clone(),
                title: meta
                    .title
                    .clone()
                    .or_else(|| meta.agent.clone())
                    .unwrap_or_else(|| id.clone()),
                category: meta.agent.clone(),
                model: if counted { work.model.clone() } else { None },
                status: if lost { TaskStatus::Lost } else { status },
                started_at: iso(first_at),
                ended_at: iso(if status == TaskStatus::Running {
                    if lost { view_last_at } else { None }
                } else {
                    ended_at
                }),
                turns: if counted { Some(work.turns) } else { None },
                tool_calls: if counted { Some(work.tool_calls) } else { None },
                tokens: if counted { work.tokens } else { None },
                detail_kind: Some(DetailKind::ClaudeSubagent),
            };
            let dispatched = tail
                .dispatch_at
                .unwrap_or(0)
                .max(work.dispatch_at.unwrap_or(0))
                .max(first_at.unwrap_or(0));
            keep(
                task,
                dispatched,
                &mut all,
                &mut running,
                &mut ended,
                &mut turn_running,
            );
        }

        if let Some(f) = &folder
            && !intact(f)
        {
            self.listings.shift_remove(&dir_key);
            self.stale_agents.shift_remove(&dir_key);
            let prefix = format!("{dir_key}{}", std::path::MAIN_SEPARATOR);
            self.works.retain(|k, _| !k.starts_with(&prefix));
            self.metas.retain(|k, _| !k.starts_with(&prefix));
            self.tails.retain(|k, _| !k.starts_with(&prefix));
            return ClaudeSubagentState {
                tasks: Vec::new(),
                history_needed: false,
                history_pending: false,
                settled: false,
                behind: false,
                watch: Vec::new(),
                running: 0,
                turn_running: 0,
                prompt_at: None,
                resting: false,
            };
        }

        let mut ends_map: HashMap<String, Vec<CommandTold>> = HashMap::new();
        for (src_idx, source) in sources.iter().enumerate() {
            for (id, told) in &source.ends {
                for end in told {
                    let mut e = end.clone();
                    e.source_id = Some(src_idx);
                    ends_map.entry(id.clone()).or_default().push(e);
                }
            }
        }

        let end_of = |ends_map: &HashMap<String, Vec<CommandTold>>,
                      id: &str,
                      launch: &CommandLaunch,
                      src_idx: usize|
         -> Option<CommandTold> {
            let mut first: Option<CommandTold> = None;
            if let Some(list) = ends_map.get(id) {
                for end in list {
                    let named = end.call.is_some() && launch.call.is_some();
                    let after =
                        end.source_id == Some(src_idx) && end.seq.is_some_and(|s| s > launch.seq);
                    if end.at < launch.at
                        || (named && end.call != launch.call)
                        || (end.at == launch.at && !named && !after)
                    {
                        continue;
                    }
                    if first.as_ref().is_none_or(|f| end.at < f.at) {
                        first = Some(end.clone());
                    }
                }
            }
            first
        };

        let is_unresolved = |ends_map: &HashMap<String, Vec<CommandTold>>| -> bool {
            sources.iter().enumerate().any(|(src_idx, source)| {
                let halt = halts.get(&src_idx).copied();
                source.launches.iter().any(|(id, launch)| {
                    end_of(ends_map, id, launch, src_idx).is_none()
                        && halt.is_none_or(|h| launch.at > h)
                })
            })
        };

        let needed_ids = |ends_map: &HashMap<String, Vec<CommandTold>>| -> HashSet<String> {
            let mut set = HashSet::new();
            for (src_idx, source) in sources.iter().enumerate() {
                for (id, launch) in &source.launches {
                    if end_of(ends_map, id, launch, src_idx).is_none() {
                        set.insert(id.clone());
                    }
                }
            }
            set
        };

        let history_needed =
            parent.as_ref().is_some_and(|p| p.windowed) && is_unresolved(&ends_map);
        let owned_evidence: Option<HistoryEvidence>;
        let evidence_ref: Option<&HistoryEvidence> = if history_needed {
            match history {
                None => {
                    let wanted_set = needed_ids(&ends_map);
                    owned_evidence = parent.as_ref().and_then(|p| {
                        self.history_provider.command_history(
                            parent_path,
                            p.history_limit,
                            true,
                            Some(&wanted_set),
                        )
                    });
                    owned_evidence.as_ref()
                }
                Some(h) => h,
            }
        } else {
            None
        };

        let wanted = needed_ids(&ends_map);
        let current = match (evidence_ref, parent.as_ref()) {
            (Some(ev), Some(p)) => {
                ev.version.size == p.version.size && ev.version.mtime_ms == p.version.mtime_ms
            }
            _ => false,
        };
        let told_ends: Option<Vec<HistoryEnd>> = match (evidence_ref, parent.as_ref()) {
            (Some(ev), Some(p)) if same_history(&ev.version, &p.version) => {
                if current {
                    Some(ev.ends.clone())
                } else {
                    let filtered: Vec<HistoryEnd> = ev
                        .ends
                        .iter()
                        .filter(|e| wanted.contains(&e.id))
                        .cloned()
                        .collect();
                    self.history_provider
                        .vouched_ends(parent_path, &p.version.id, &filtered)
                }
            }
            _ => None,
        };
        let valid_evidence = told_ends.is_some();
        if let Some(ends_list) = told_ends {
            for end in ends_list {
                ends_map
                    .entry(end.id.clone())
                    .or_default()
                    .push(CommandTold {
                        at: end.at,
                        status: end.status.into(),
                        call: end.call,
                        seq: None,
                        source_id: None,
                    });
            }
        }
        let history_pending = history_needed
            && is_unresolved(&ends_map)
            && !(valid_evidence
                && evidence_ref.is_some_and(|ev| {
                    ev.complete
                        && parent
                            .as_ref()
                            .is_some_and(|p| ev.through >= p.history_limit)
                }));
        if history_pending {
            settled = false;
        }

        for (src_idx, source) in sources.iter().enumerate() {
            let halt = halts.get(&src_idx).copied();
            for (id, launch) in &source.launches {
                if all.contains_key(id) {
                    continue;
                }
                let resolved_end = end_of(&ends_map, id, launch, src_idx)
                    .map(|e| (e.at, e.status))
                    .or_else(|| {
                        halt.filter(|&h| launch.at <= h)
                            .map(|h| (h, TaskStatus::Cancelled))
                    });
                let lost = !live || since.is_some_and(|s| launch.at < s - START_SLACK_MS);
                let (status, ended_at) = match resolved_end {
                    Some((at, st)) => (st, Some(at)),
                    None => (
                        if lost {
                            TaskStatus::Lost
                        } else {
                            TaskStatus::Running
                        },
                        None,
                    ),
                };
                let task = OmoTask {
                    id: id.clone(),
                    title: launch.title.clone(),
                    category: Some("shell".to_string()),
                    model: None,
                    status,
                    started_at: iso(Some(launch.at)),
                    ended_at: iso(ended_at),
                    turns: None,
                    tool_calls: None,
                    tokens: None,
                    detail_kind: None,
                };
                let dispatched = time_of(task.started_at.as_deref());
                keep(
                    task,
                    dispatched,
                    &mut all,
                    &mut running,
                    &mut ended,
                    &mut turn_running,
                );
            }
        }

        remember(&mut self.previous, parent_key, all, 256);
        running.sort_by_key(|t| time_of(t.started_at.as_deref()));
        ended.sort_by(|a, b| {
            let la = {
                let e = time_of(a.ended_at.as_deref());
                if e != 0 {
                    e
                } else {
                    time_of(a.started_at.as_deref())
                }
            };
            let lb = {
                let e = time_of(b.ended_at.as_deref());
                if e != 0 {
                    e
                } else {
                    time_of(b.started_at.as_deref())
                }
            };
            lb.cmp(&la)
        });
        let resting = parent
            .as_ref()
            .is_some_and(|p| !p.behind && p.whole && p.rest_at.is_some());
        let running_count = running.len();
        let mut tasks = running;
        tasks.extend(ended.into_iter().take(RECENT_LIMIT));

        ClaudeSubagentState {
            tasks,
            history_needed,
            history_pending,
            settled,
            behind: behind && budget_left < READ_BUDGET,
            watch: files.into_iter().map(|(id, _, _)| id).collect(),
            running: running_count,
            turn_running,
            prompt_at,
            resting,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn whole_claude_subagents<C>(
        &mut self,
        parent_path: &Path,
        live: bool,
        now: i64,
        since: Option<i64>,
        until: Option<i64>,
        mut clock: C,
        history: Option<Option<&HistoryEvidence>>,
    ) -> Vec<OmoTask>
    where
        C: FnMut() -> i64,
    {
        let key = parent_path.to_string_lossy().into_owned();
        loop {
            let from = self.parents.get(&key).map(|p| p.offset);
            let state = self.claude_subagent_state(parent_path, live, now, since, history);
            let parent_behind = self
                .parents
                .get(&key)
                .is_some_and(|p| p.behind && Some(p.offset) != from);
            if !(state.behind || parent_behind) || until.is_some_and(|u| clock() >= u) {
                return state.tasks;
            }
        }
    }

    fn parent_snapshot(&self, path: &Path) -> Option<Parent> {
        let key = path.to_string_lossy().into_owned();
        self.parents.get(&key).cloned()
    }
}

// ---------------------------------------------------------------------------
// Global Scanner Facade (1:1 parity with module-level TS exports)
// ---------------------------------------------------------------------------

fn global_scanner() -> &'static Mutex<SubagentScanner> {
    static SCANNER: OnceLock<Mutex<SubagentScanner>> = OnceLock::new();
    SCANNER.get_or_init(|| Mutex::new(SubagentScanner::default()))
}

pub fn set_global_history_provider(provider: Arc<dyn CommandHistoryProvider>) {
    if let Ok(mut guard) = global_scanner().lock() {
        guard.set_history_provider(provider);
    }
}

pub fn forget_subagents() {
    if let Ok(mut guard) = global_scanner().lock() {
        guard.forget_subagents();
    }
}

#[must_use]
pub fn subagents_signature(parent_path: &Path, watch: &[String], now: i64) -> SubagentsSignature {
    match global_scanner().lock() {
        Ok(guard) => guard.subagents_signature(parent_path, watch, now),
        Err(_) => SubagentsSignature {
            sig: String::new(),
            latest_ms: 0.0,
        },
    }
}

#[must_use]
pub fn background_command(parent_path: &Path, id: &str) -> bool {
    match global_scanner().lock() {
        Ok(mut guard) => guard.background_command(parent_path, id),
        Err(_) => false,
    }
}

#[must_use]
pub fn claude_subagent_state(
    parent_path: &Path,
    live: bool,
    now: i64,
    since: Option<i64>,
    history: Option<Option<&HistoryEvidence>>,
) -> ClaudeSubagentState {
    match global_scanner().lock() {
        Ok(mut guard) => guard.claude_subagent_state(parent_path, live, now, since, history),
        Err(_) => ClaudeSubagentState {
            tasks: Vec::new(),
            history_needed: false,
            history_pending: false,
            settled: true,
            behind: false,
            watch: Vec::new(),
            running: 0,
            turn_running: 0,
            prompt_at: None,
            resting: false,
        },
    }
}

#[must_use]
pub fn claude_subagents(
    parent_path: &Path,
    live: bool,
    now: i64,
    since: Option<i64>,
) -> Vec<OmoTask> {
    claude_subagent_state(parent_path, live, now, since, None).tasks
}

#[must_use]
pub fn whole_claude_subagents<C>(
    parent_path: &Path,
    live: bool,
    now: i64,
    since: Option<i64>,
    until: Option<i64>,
    clock: C,
    history: Option<Option<&HistoryEvidence>>,
) -> Vec<OmoTask>
where
    C: FnMut() -> i64,
{
    match global_scanner().lock() {
        Ok(mut guard) => {
            guard.whole_claude_subagents(parent_path, live, now, since, until, clock, history)
        }
        Err(_) => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// ClaudeSubagentStatus (turn/hold/loop/refresh/poll state machine)
// ---------------------------------------------------------------------------

static TASK_READ_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static LOOKUP_CLAIM_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
struct Signal {
    source: BusySource,
    at: i64,
    sent_at: Option<i64>,
    quiet: Option<(String, u64)>,
}

#[derive(Debug, Clone)]
struct Barrier {
    size: u64,
    at: i64,
}

#[derive(Debug, Clone)]
struct Claim {
    turn: i64,
    barriers: Vec<Barrier>,
    held: Vec<Barrier>,
}

impl Claim {
    fn new() -> Self {
        Self {
            turn: -1,
            barriers: Vec::new(),
            held: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct LoopState {
    fire: i64,
    since: Option<i64>,
}

fn found_firing(written: Option<i64>, now: i64) -> Option<i64> {
    written
        .filter(|&w| now - w < LOOP_HOLD_MS)
        .map(|w| w.min(now))
}

#[derive(Debug, Clone)]
struct Turns {
    path: String,
    id: String,
    retired: i64,
    herdr: Claim,
    chat: Claim,
    loop_state: LoopState,
}

#[derive(Debug, Clone)]
struct QuietState {
    path: String,
    id: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct Tracked {
    read: u64,
    key: String,
    path: Option<String>,
    started_at: Option<i64>,
    pid: Option<u32>,
    at: i64,
    pid_at: i64,
    live: bool,
    running: usize,
    turn_running: usize,
    prompt_at: Option<i64>,
    resting: bool,
    holding: bool,
    looping: bool,
    sig: Option<String>,
    rested_on_work: bool,
    reset: bool,
    turns: Option<Turns>,
    quiet: Option<QuietState>,
    watch: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupToken {
    pub pane_id: String,
    pub key: String,
    pub id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureStep {
    Done,
    NeedsPid(LookupToken),
    NeedsResolve(LookupToken),
}

pub type ResolveFn = Box<dyn Fn(&HerdrPane) -> Option<ResolvedSession> + Send + Sync>;
pub type PidFn = Box<dyn Fn(&HerdrPane) -> Option<u32> + Send + Sync>;
pub type ResetFn = Box<dyn Fn(&str) + Send + Sync>;
pub type ChangeFn = Box<dyn Fn(&str, usize, usize, Option<i64>, bool) + Send + Sync>;
pub type ClockFn = Box<dyn Fn() -> i64 + Send + Sync>;

pub struct ClaudeSubagentDeps {
    pub resolve: ResolveFn,
    pub pid: Option<PidFn>,
    pub on_reset: Option<ResetFn>,
    pub on_change: ChangeFn,
    pub poll_ms: u64,
    pub refresh_ms: i64,
    pub now: ClockFn,
    pub history_provider: Option<Arc<dyn CommandHistoryProvider>>,
}

impl ClaudeSubagentDeps {
    #[must_use]
    pub fn new(
        resolve: impl Fn(&HerdrPane) -> Option<ResolvedSession> + Send + Sync + 'static,
        on_change: impl Fn(&str, usize, usize, Option<i64>, bool) + Send + Sync + 'static,
    ) -> Self {
        Self {
            resolve: Box::new(resolve),
            pid: None,
            on_reset: None,
            on_change: Box::new(on_change),
            poll_ms: 2000,
            refresh_ms: 5000,
            now: Box::new(now_ms),
            history_provider: None,
        }
    }
}

pub struct ClaudeSubagentStatus {
    deps: ClaudeSubagentDeps,
    history_watches: HashMap<String, Box<dyn FnOnce() + Send>>,
    panes: IndexMap<String, Tracked>,
    sessions: HashMap<String, Option<String>>,
    lookups: HashMap<String, LookupToken>,
    deferred: HashMap<String, Vec<Signal>>,
    stopped: bool,
    refreshing: bool,
    queued: Option<Vec<HerdrPane>>,
    history_dirty: Arc<Mutex<Vec<String>>>,
}

impl ClaudeSubagentStatus {
    #[must_use]
    pub fn new(deps: ClaudeSubagentDeps) -> Self {
        Self {
            deps,
            history_watches: HashMap::new(),
            panes: IndexMap::new(),
            sessions: HashMap::new(),
            lookups: HashMap::new(),
            deferred: HashMap::new(),
            stopped: false,
            refreshing: false,
            queued: None,
            history_dirty: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn start(&mut self) {
        self.stopped = false;
    }

    pub fn stop(&mut self) {
        self.stopped = true;
        for (_, release) in self.history_watches.drain() {
            release();
        }
        self.lookups.clear();
        self.sessions.clear();
        self.deferred.clear();
        self.queued = None;
    }

    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    #[must_use]
    pub fn count_of(&self, pane_id: &str) -> usize {
        self.panes.get(pane_id).map_or(0, |t| t.running)
    }

    #[must_use]
    pub fn holds_queue(&self, pane_id: &str) -> bool {
        self.panes
            .get(pane_id)
            .and_then(|t| t.turns.as_ref())
            .is_some_and(|turns| turns.herdr.held.len() + turns.chat.held.len() > 0)
    }

    #[must_use]
    pub fn loop_holds(&self, pane_id: &str) -> bool {
        let since = self
            .panes
            .get(pane_id)
            .and_then(|t| t.turns.as_ref())
            .and_then(|turns| turns.loop_state.since);
        since.is_some_and(|s| (self.deps.now)() - s < LOOP_HOLD_MS)
    }

    #[must_use]
    pub fn loop_told(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|t| t.looping)
    }

    #[must_use]
    pub fn rests_on(&self, pane_id: &str) -> bool {
        self.panes
            .get(pane_id)
            .is_some_and(|t| t.resting && (t.running > 0 || t.rested_on_work))
    }

    pub fn rests_on_now(&mut self, pane_id: &str) -> bool {
        let check = if self.stopped {
            None
        } else {
            self.panes.get(pane_id).and_then(|tracked| {
                if !tracked.live {
                    return None;
                }
                let path = tracked.path.as_deref()?;
                let turns = tracked.turns.as_ref()?;
                if turns.path == path {
                    Some((tracked.resting, path.to_string(), turns.id.clone()))
                } else {
                    None
                }
            })
        };
        if let Some((resting, path, turns_id)) = check {
            let parent = global_scanner()
                .lock()
                .ok()
                .and_then(|mut g| g.scan_parent(Path::new(&path)));
            if resting && parent.is_some_and(|p| p.id != turns_id || p.rest_at.is_none()) {
                self.poll(Some(pane_id));
            }
        }
        self.rests_on(pane_id)
    }

    pub fn loop_holds_now(&mut self, pane_id: &str) -> bool {
        let check = if self.stopped {
            None
        } else {
            self.panes.get(pane_id).and_then(|tracked| {
                if !tracked.live {
                    return None;
                }
                let path = tracked.path.as_deref()?;
                let turns = tracked.turns.as_ref()?;
                if turns.path == path {
                    Some((
                        path.to_string(),
                        turns.id.clone(),
                        turns.loop_state.fire,
                        turns.loop_state.since,
                        tracked.looping,
                    ))
                } else {
                    None
                }
            })
        };
        if let Some((path, turns_id, loop_fire, loop_since, tracked_looping)) = check {
            let parent = global_scanner()
                .lock()
                .ok()
                .and_then(|mut g| g.scan_parent(Path::new(&path)));
            if let Some(parent) = parent {
                let changed = match parent.loop_at {
                    None => loop_since.is_some(),
                    Some(la) => parent.id != turns_id || (la as i64) != loop_fire,
                };
                if changed || self.loop_holds(pane_id) != tracked_looping {
                    self.poll(Some(pane_id));
                }
            }
        }
        self.loop_holds(pane_id)
    }

    pub fn busy(&mut self, pane_id: &str, source: BusySource, sent_at: Option<i64>) {
        let mut signal = Signal {
            source,
            at: (self.deps.now)(),
            sent_at,
            quiet: None,
        };
        if source == BusySource::Herdr
            && let Some(tracked) = self.panes.get_mut(pane_id)
        {
            if let Some(q) = &tracked.quiet
                && tracked.path.as_deref() == Some(q.path.as_str())
            {
                signal.quiet = Some((q.id.clone(), q.size));
            }
            tracked.quiet = None;
        }

        let match_info = self.panes.get(pane_id).and_then(|tracked| {
            if !tracked.live {
                return None;
            }
            let path = tracked.path.as_deref()?;
            let turns = tracked.turns.as_ref()?;
            if turns.path == path {
                Some((path.to_string(), turns.id.clone()))
            } else {
                None
            }
        });

        let mut matched = false;
        if let Some((path, turns_id)) = match_info
            && let Some(stat) = plain(Path::new(&path), None)
            && stat.id == turns_id
        {
            let parent = global_scanner()
                .lock()
                .ok()
                .and_then(|mut g| g.scan_parent(Path::new(&path)));
            if let Some(parent) = parent
                && parent.id == turns_id
                && let Some(tracked) = self.panes.get_mut(pane_id)
                && let Some(turns) = tracked.turns.as_mut()
            {
                match_signal(turns, &parent, &signal, stat.size);
                matched = true;
            }
        }
        if !matched {
            let list = self.deferred.entry(pane_id.to_string()).or_default();
            if list.len() >= 15 {
                let drain = list.len() - 15;
                list.drain(..drain);
            }
            list.push(signal);
        }

        if let Some(tracked) = self.panes.get_mut(pane_id) {
            tracked.sig = None;
            self.poll(Some(pane_id));
        }
    }

    pub fn quiet(&mut self, pane_id: &str, event: bool) {
        let Some(tracked) = self.panes.get_mut(pane_id) else {
            return;
        };
        if let Some(turns) = tracked.turns.as_mut()
            && !turns.herdr.held.is_empty()
        {
            turns.herdr.held.clear();
            tracked.sig = None;
        }
        if !event {
            return;
        }
        let stat = if tracked.live {
            tracked
                .path
                .as_deref()
                .and_then(|p| plain(Path::new(p), None))
        } else {
            None
        };
        if let (Some(st), Some(path)) = (stat, tracked.path.as_ref()) {
            tracked.quiet = Some(QuietState {
                path: path.clone(),
                id: st.id,
                size: st.size,
            });
        } else {
            tracked.quiet = None;
        }
    }

    #[must_use]
    pub fn session_of(&self, pane_id: &str) -> Option<PaneSessionInfo> {
        let tracked = self.panes.get(pane_id)?;
        let path = tracked.path.as_ref()?;
        Some(PaneSessionInfo {
            path: path.clone(),
            live: tracked.live,
            started_at: tracked.started_at,
            read: tracked.read,
        })
    }

    #[must_use]
    pub fn session_id_of(&self, pane_id: &str) -> Option<String> {
        self.sessions
            .get(pane_id)
            .and_then(|v| v.as_ref())
            .filter(|s| !s.is_empty())
            .cloned()
    }

    /// Synchronous refresh: processes `panes` and any queued follow-up snapshots.
    pub fn refresh(&mut self, panes: &[HerdrPane]) {
        let Some(steps) = self.begin_refresh(panes.to_vec()) else {
            return;
        };
        let mut current_steps = steps;
        loop {
            for (pane, step) in current_steps {
                self.drive_ensure_sync(&pane, step);
            }
            match self.finish_refresh_batch() {
                Some(next_steps) => current_steps = next_steps,
                None => break,
            }
        }
    }

    /// Two-phase refresh start for deterministic testing of overlapping/queued refreshes.
    pub fn begin_refresh(&mut self, panes: Vec<HerdrPane>) -> Option<Vec<(HerdrPane, EnsureStep)>> {
        if self.stopped {
            return None;
        }
        let ids: HashSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();
        self.panes.retain(|k, _| ids.contains(k.as_str()));
        self.lookups.retain(|k, _| ids.contains(k.as_str()));
        self.sessions.retain(|k, _| ids.contains(k.as_str()));
        self.deferred.retain(|k, _| ids.contains(k.as_str()));
        let active_paths: HashSet<String> = self
            .panes
            .values()
            .filter(|p| p.live)
            .filter_map(|p| p.path.clone())
            .collect();
        let drop_paths: Vec<String> = self
            .history_watches
            .keys()
            .filter(|p| !active_paths.contains(*p))
            .cloned()
            .collect();
        for p in drop_paths {
            if let Some(release) = self.history_watches.remove(&p) {
                release();
            }
        }
        for pane in &panes {
            self.observe_session(pane);
            let key = format!(
                "{}\0{}",
                pane.agent_session.as_ref().map_or("", |s| s.value.as_str()),
                pane.cwd.as_deref().unwrap_or("")
            );
            let is_claude = pane.agent.as_deref() == Some("claude");
            if !is_claude
                || self
                    .lookups
                    .get(&pane.pane_id)
                    .is_some_and(|l| l.key != key)
            {
                self.lookups.remove(&pane.pane_id);
            }
            if !is_claude && let Some(tracked) = self.panes.get_mut(&pane.pane_id) {
                tracked.live = false;
            }
        }
        if self.refreshing {
            self.queued = Some(panes);
            return None;
        }
        self.refreshing = true;
        let steps = panes
            .into_iter()
            .map(|p| {
                let s = self.begin_ensure(&p);
                (p, s)
            })
            .collect();
        Some(steps)
    }

    /// Finishes the current refresh batch, polling if not stopped and starting any queued batch.
    pub fn finish_refresh_batch(&mut self) -> Option<Vec<(HerdrPane, EnsureStep)>> {
        if !self.stopped {
            self.poll(None);
        }
        if self.stopped {
            self.queued = None;
            self.refreshing = false;
            return None;
        }
        if let Some(next) = self.queued.take() {
            let steps = next
                .into_iter()
                .map(|p| {
                    let s = self.begin_ensure(&p);
                    (p, s)
                })
                .collect();
            Some(steps)
        } else {
            self.refreshing = false;
            None
        }
    }

    pub fn ensure(&mut self, pane: &HerdrPane) {
        let step = self.begin_ensure(pane);
        self.drive_ensure_sync(pane, step);
    }

    fn drive_ensure_sync(&mut self, pane: &HerdrPane, mut step: EnsureStep) {
        loop {
            match step {
                EnsureStep::Done => break,
                EnsureStep::NeedsPid(token) => {
                    let pid = self.deps.pid.as_ref().and_then(|f| f(pane));
                    step = self.finish_pid(&token, pid);
                }
                EnsureStep::NeedsResolve(token) => {
                    let found = (self.deps.resolve)(pane);
                    self.finish_resolve(&token, found);
                    break;
                }
            }
        }
    }

    pub fn begin_ensure(&mut self, pane: &HerdrPane) -> EnsureStep {
        if self.stopped {
            return EnsureStep::Done;
        }
        self.observe_session(pane);
        if pane.agent.as_deref() != Some("claude") {
            self.lookups.remove(&pane.pane_id);
            if let Some(tracked) = self.panes.get_mut(&pane.pane_id) {
                tracked.live = false;
            }
            return EnsureStep::Done;
        }
        let session = pane.agent_session.as_ref().map_or("", |s| s.value.as_str());
        let key = format!("{session}\0{}", pane.cwd.as_deref().unwrap_or(""));
        let claim = LookupToken {
            pane_id: pane.pane_id.clone(),
            key: key.clone(),
            id: LOOKUP_CLAIM_SEQ.fetch_add(1, Ordering::Relaxed) + 1,
        };
        self.lookups.insert(pane.pane_id.clone(), claim.clone());
        let now = (self.deps.now)();
        let tracked = self.panes.get(&pane.pane_id);
        let due = tracked.is_none_or(|t| {
            t.key != key
                || !t.live
                || t.path.is_none()
                || (session.is_empty() && now - t.at >= 6 * self.deps.refresh_ms)
        });
        if !due {
            if let Some(t) = self.panes.get_mut(&pane.pane_id)
                && now - t.pid_at >= self.deps.refresh_ms
            {
                t.pid_at = now;
                return if self.deps.pid.is_some() {
                    EnsureStep::NeedsPid(claim)
                } else {
                    self.finish_pid(&claim, None)
                };
            }
            return EnsureStep::Done;
        }
        self.maybe_need_resolve(&claim)
    }

    pub fn finish_pid(&mut self, token: &LookupToken, pid: Option<u32>) -> EnsureStep {
        if self.stopped || self.lookups.get(&token.pane_id) != Some(token) {
            return EnsureStep::Done;
        }
        let again = self.panes.get(&token.pane_id).is_some_and(|t| {
            t.started_at.is_none() || t.pid.is_none() || (pid.is_some() && pid != t.pid)
        });
        if !again {
            return EnsureStep::Done;
        }
        self.maybe_need_resolve(token)
    }

    fn maybe_need_resolve(&self, token: &LookupToken) -> EnsureStep {
        if self.stopped {
            return EnsureStep::Done;
        }
        let now = (self.deps.now)();
        if let Some(tracked) = self.panes.get(&token.pane_id)
            && tracked.key == token.key
            && tracked.path.is_none()
            && now - tracked.at < self.deps.refresh_ms
        {
            return EnsureStep::Done;
        }
        EnsureStep::NeedsResolve(token.clone())
    }

    pub fn finish_resolve(&mut self, token: &LookupToken, found: Option<ResolvedSession>) {
        if self.stopped || self.lookups.get(&token.pane_id) != Some(token) {
            return;
        }
        let current = self.panes.get(&token.pane_id).cloned();
        let same = current.as_ref().is_some_and(|c| c.key == token.key);
        let same_life = current.as_ref().is_some_and(|c| {
            same || found
                .as_ref()
                .is_some_and(|f| c.path.as_deref() == Some(f.path.as_str()))
        });
        let reset = match (&found, &current) {
            (Some(f), Some(c)) => {
                c.path.as_deref().is_some_and(|cp| cp != f.path.as_str())
                    || (c.pid.is_some() && f.pid.is_some() && c.pid != f.pid)
                    || (c.started_at.is_some()
                        && f.started_at.is_some()
                        && c.started_at != f.started_at)
            }
            _ => false,
        };
        if reset && let Some(cb) = &self.deps.on_reset {
            cb(&token.pane_id);
        }
        let now = (self.deps.now)();
        if reset && found.is_some() {
            self.deferred
                .entry(token.pane_id.clone())
                .or_default()
                .push(Signal {
                    source: BusySource::Herdr,
                    at: now,
                    sent_at: None,
                    quiet: None,
                });
        }
        let read = if same && !reset {
            current.as_ref().map_or(0, |c| c.read)
        } else {
            TASK_READ_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1
        };
        let new_path = found.as_ref().map(|f| f.path.clone()).or_else(|| {
            if same {
                current.as_ref().and_then(|c| c.path.clone())
            } else {
                None
            }
        });
        let new_started_at = match &found {
            Some(f) => f.started_at,
            None => {
                if same {
                    current.as_ref().and_then(|c| c.started_at)
                } else {
                    None
                }
            }
        };
        let new_pid = match &found {
            Some(f) => f.pid,
            None => {
                if same {
                    current.as_ref().and_then(|c| c.pid)
                } else {
                    None
                }
            }
        };
        let new_watch = if same && found.is_none() {
            current.as_ref().map_or_else(Vec::new, |c| c.watch.clone())
        } else {
            Vec::new()
        };
        self.panes.insert(
            token.pane_id.clone(),
            Tracked {
                read,
                key: token.key.clone(),
                path: new_path,
                started_at: new_started_at,
                pid: new_pid,
                at: now,
                pid_at: now,
                live: true,
                running: current.as_ref().map_or(0, |c| c.running),
                turn_running: current.as_ref().map_or(0, |c| c.turn_running),
                prompt_at: current.as_ref().and_then(|c| c.prompt_at),
                resting: current.as_ref().is_some_and(|c| c.resting),
                holding: current.as_ref().is_some_and(|c| c.holding),
                looping: current.as_ref().is_some_and(|c| c.looping),
                rested_on_work: same_life
                    && !reset
                    && current.as_ref().is_some_and(|c| c.rested_on_work),
                turns: if reset {
                    None
                } else {
                    current.and_then(|c| c.turns)
                },
                sig: None,
                quiet: None,
                watch: new_watch,
                reset,
            },
        );
    }

    fn observe_session(&mut self, pane: &HerdrPane) {
        let previous = self.sessions.get(&pane.pane_id).cloned();
        let session = if pane.agent.as_deref() == Some("claude") {
            Some(
                pane.agent_session
                    .as_ref()
                    .map_or_else(String::new, |s| s.value.clone()),
            )
        } else {
            None
        };
        let replaced = match &previous {
            None => false,
            Some(prev) => {
                prev != &session
                    && (prev.is_none()
                        || session.is_none()
                        || (prev.as_deref() != Some("") && session.as_deref() != Some("")))
            }
        };
        let stored = if session.as_deref() == Some("") {
            match previous {
                Some(Some(p)) => Some(p),
                _ => session.clone(),
            }
        } else {
            session.clone()
        };
        self.sessions.insert(pane.pane_id.clone(), stored);
        if !replaced {
            return;
        }
        self.lookups.remove(&pane.pane_id);
        if let Some(cb) = &self.deps.on_reset {
            cb(&pane.pane_id);
        }
        let has_tracked = self.panes.contains_key(&pane.pane_id);
        if !has_tracked {
            return;
        }
        if let Some(tracked) = self.panes.get_mut(&pane.pane_id) {
            tracked.read = TASK_READ_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
            tracked.live = false;
            tracked.reset = true;
            tracked.rested_on_work = false;
            if session.is_some() {
                tracked.path = None;
                tracked.started_at = None;
                tracked.pid = None;
                tracked.at = i64::MIN / 2;
                tracked.watch.clear();
                tracked.sig = None;
            }
        }
        self.poll(Some(&pane.pane_id));
    }

    /// Processes any pending notifications from watched command history providers.
    pub fn drain_history_notifications(&mut self) {
        let dirty: Vec<String> = match self.history_dirty.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => return,
        };
        if dirty.is_empty() || self.stopped {
            return;
        }
        for path in dirty {
            if let Some(release) = self.history_watches.remove(&path) {
                release();
            }
            for pane in self.panes.values_mut() {
                if pane.path.as_deref() == Some(path.as_str()) {
                    pane.sig = None;
                }
            }
        }
        self.poll(None);
    }

    pub fn poll(&mut self, only: Option<&str>) {
        if self.stopped {
            return;
        }
        let pane_ids: Vec<String> = self.panes.keys().cloned().collect();
        for pane_id in pane_ids {
            if only.is_some_and(|o| o != pane_id) {
                continue;
            }
            let mut running = 0usize;
            let mut turn_running = 0usize;
            let mut prompt_at: Option<i64> = None;
            let mut resting = false;

            let live_path = self
                .panes
                .get(&pane_id)
                .filter(|t| t.live)
                .and_then(|t| t.path.clone());

            if let Some(path) = live_path {
                let scan_at = (self.deps.now)();
                let (watch, started_at, prev_sig) = match self.panes.get(&pane_id) {
                    Some(t) => (t.watch.clone(), t.started_at, t.sig.clone()),
                    None => continue,
                };
                let before = subagents_signature(Path::new(&path), &watch, scan_at);
                let before_sig = format!(
                    "{}:{}",
                    before.sig,
                    started_at.map_or_else(|| "null".to_string(), |s| s.to_string())
                );
                if prev_sig.as_deref() == Some(before_sig.as_str()) {
                    continue;
                }

                let state = claude_subagent_state(
                    Path::new(&path),
                    true,
                    (self.deps.now)(),
                    started_at,
                    None,
                );
                running = state.running;
                turn_running = state.turn_running;
                prompt_at = state.prompt_at;
                resting = state.resting;

                if !state.history_needed {
                    if let Some(release) = self.history_watches.remove(&path) {
                        release();
                    }
                } else if !self.history_watches.contains_key(&path) {
                    let provider = self.deps.history_provider.clone().or_else(|| {
                        global_scanner()
                            .lock()
                            .ok()
                            .map(|g| g.history_provider.clone())
                    });
                    if let Some(prov) = provider {
                        let dirty = Arc::clone(&self.history_dirty);
                        let p_clone = path.clone();
                        if let Some(release) = prov.watch_command_history(
                            Path::new(&path),
                            Arc::new(move || {
                                if let Ok(mut g) = dirty.lock() {
                                    g.push(p_clone.clone());
                                }
                            }),
                        ) {
                            self.history_watches.insert(path.clone(), release);
                        }
                    }
                }

                let parent = global_scanner()
                    .lock()
                    .ok()
                    .and_then(|g| g.parent_snapshot(Path::new(&path)));
                let mut waiting = false;
                if let Some(parent) = parent {
                    let now_val = (self.deps.now)();
                    let had_same_turns = self
                        .panes
                        .get(&pane_id)
                        .and_then(|t| t.turns.as_ref())
                        .is_some_and(|t| t.path == path && t.id == parent.id);
                    self.ensure_turns(&pane_id, &path, &parent);
                    if let Some(turns) = self.panes.get_mut(&pane_id).and_then(|t| t.turns.as_mut())
                    {
                        settle(turns, &parent, Some(now_val));
                        match parent.loop_at {
                            None => turns.loop_state.since = None,
                            Some(la) if (la as i64) != turns.loop_state.fire => {
                                turns.loop_state = LoopState {
                                    fire: la as i64,
                                    since: if had_same_turns {
                                        Some(now_val)
                                    } else {
                                        found_firing(parent.loop_time, now_val)
                                    },
                                };
                            }
                            Some(_) => {
                                if let Some(s) = turns.loop_state.since
                                    && s > now_val
                                {
                                    turns.loop_state.since = Some(now_val);
                                }
                            }
                        }
                        if resting && let Some(latest) = turn_at(&parent) {
                            turns.retired = turns.retired.max(latest as i64);
                        }
                        waiting =
                            !turns.herdr.barriers.is_empty() || !turns.chat.barriers.is_empty();
                        if waiting {
                            resting = false;
                        }
                    }
                } else {
                    resting = false;
                }

                let after_now = (self.deps.now)();
                let after = subagents_signature(Path::new(&path), &state.watch, after_now);
                let loop_holds = self.loop_holds(&pane_id);
                if let Some(tracked) = self.panes.get_mut(&pane_id) {
                    tracked.watch = state.watch;
                    tracked.sig = if !waiting
                        && !loop_holds
                        && state.settled
                        && before.sig == after.sig
                        && (scan_at as f64) - before.latest_ms >= 1000.0
                    {
                        Some(format!(
                            "{}:{}",
                            after.sig,
                            tracked
                                .started_at
                                .map_or_else(|| "null".to_string(), |s| s.to_string())
                        ))
                    } else {
                        None
                    };
                }
            }

            let holding = self.holds_queue(&pane_id);
            let looping = self.loop_holds(&pane_id);
            if !looping
                && let Some(turns) = self.panes.get_mut(&pane_id).and_then(|t| t.turns.as_mut())
            {
                turns.loop_state.since = None;
            }
            let emit = if let Some(tracked) = self.panes.get_mut(&pane_id) {
                if !tracked.reset
                    && running == tracked.running
                    && turn_running == tracked.turn_running
                    && prompt_at == tracked.prompt_at
                    && resting == tracked.resting
                    && holding == tracked.holding
                    && looping == tracked.looping
                {
                    false
                } else {
                    tracked.holding = holding;
                    tracked.looping = looping;
                    tracked.rested_on_work = resting
                        && (running > 0
                            || (!tracked.reset
                                && (tracked.running > 0
                                    || (tracked.resting && tracked.rested_on_work))));
                    tracked.reset = false;
                    tracked.running = running;
                    tracked.turn_running = turn_running;
                    tracked.prompt_at = prompt_at;
                    tracked.resting = resting;
                    true
                }
            } else {
                false
            };
            if emit {
                (self.deps.on_change)(&pane_id, running, turn_running, prompt_at, resting);
            }
        }
    }

    fn ensure_turns(&mut self, pane_id: &str, path: &str, parent: &Parent) {
        let already = self
            .panes
            .get(pane_id)
            .and_then(|t| t.turns.as_ref())
            .is_some_and(|t| t.path == path && t.id == parent.id);
        if already {
            return;
        }
        let mut turns = Turns {
            path: path.to_string(),
            id: parent.id.clone(),
            retired: if parent.rest_at.is_some() {
                turn_at(parent).map_or(-1, |e| e as i64)
            } else {
                -1
            },
            herdr: Claim::new(),
            chat: Claim::new(),
            loop_state: LoopState {
                fire: -1,
                since: None,
            },
        };
        if let Some(signals) = self.deferred.remove(pane_id) {
            for signal in signals {
                match_signal(&mut turns, parent, &signal, parent.offset);
            }
        }
        if let Some(tracked) = self.panes.get_mut(pane_id) {
            tracked.turns = Some(turns);
        }
    }
}

fn starts_for(parent: &Parent, source: BusySource) -> Vec<&Start> {
    match source {
        BusySource::Chat => parent.starts.iter().collect(),
        BusySource::Herdr => parent.starts.iter().filter(|s| s.turn).collect(),
    }
}

fn match_signal(turns: &mut Turns, parent: &Parent, signal: &Signal, size: u64) {
    settle(turns, parent, None);
    let (claim, other_turn) = match signal.source {
        BusySource::Herdr => (&mut turns.herdr, turns.chat.turn),
        BusySource::Chat => (&mut turns.chat, turns.herdr.turn),
    };
    let starts = starts_for(parent, signal.source);
    let mut found_end: Option<u64> = None;
    if claim.barriers.is_empty() {
        if let Some(sent_at) = signal.sent_at {
            found_end = starts
                .iter()
                .find(|each| {
                    (each.end as i64) > claim.turn && each.at.is_some_and(|at| at >= sent_at)
                })
                .map(|s| s.end);
        } else if let Some((qid, qsize)) = &signal.quiet {
            if qid == &parent.id {
                let floor = claim.turn.max(*qsize as i64);
                found_end = starts
                    .iter()
                    .find(|each| (each.end as i64) > floor)
                    .map(|s| s.end);
            } else {
                let floor = claim.turn.max(turns.retired).max(other_turn);
                found_end = match_without_anchor(parent, signal.source, &starts, floor);
            }
        } else {
            let floor = claim.turn.max(turns.retired).max(other_turn);
            found_end = match_without_anchor(parent, signal.source, &starts, floor);
        }
    }
    if let Some(end) = found_end {
        claim.turn = end as i64;
    } else {
        claim.barriers.push(Barrier {
            size,
            at: signal.at,
        });
    }
}

fn match_without_anchor(
    parent: &Parent,
    source: BusySource,
    starts: &[&Start],
    floor: i64,
) -> Option<u64> {
    match source {
        BusySource::Chat => starts
            .iter()
            .rev()
            .find(|each| (each.end as i64) > floor)
            .map(|s| s.end),
        BusySource::Herdr => {
            if parent.turn_open {
                let latest = turn_at(parent);
                starts
                    .iter()
                    .rev()
                    .find(|each| each.turn && (each.end as i64) > floor && Some(each.end) == latest)
                    .map(|s| s.end)
            } else {
                None
            }
        }
    }
}

fn settle(turns: &mut Turns, parent: &Parent, now: Option<i64>) {
    for source in [BusySource::Herdr, BusySource::Chat] {
        let claim = match source {
            BusySource::Herdr => &mut turns.herdr,
            BusySource::Chat => &mut turns.chat,
        };
        let starts = starts_for(parent, source);
        while let Some(barrier) = claim.barriers.first() {
            let floor = (barrier.size as i64).max(claim.turn);
            let matched = starts.iter().find(|each| (each.end as i64) > floor);
            match matched {
                None => break,
                Some(start) => {
                    claim.turn = start.end as i64;
                    claim.barriers.remove(0);
                }
            }
        }
        if let Some(now_val) = now {
            let mut remaining = Vec::new();
            for b in claim.barriers.drain(..) {
                if now_val - b.at >= BUSY_HOLD_MS {
                    claim.held.push(b);
                } else {
                    remaining.push(b);
                }
            }
            claim.barriers = remaining;
        }
        claim.held.retain(|barrier| {
            parent.rest_at.is_none_or(|r| r <= barrier.size)
                && !(source == BusySource::Chat
                    && parent.starts.iter().any(|s| s.end > barrier.size))
        });
    }
}
