//! Unanswered queued questions, paginated history chain resolution, and cache invalidation.
//!
//! Port of `ovis/server/codex.ts` lines 789–1035 and 2622–2628.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_conversation_and_ledgers::conversation_shared::{
    FileIdValue, FileIdentity, open_bound, read_bound, same_file,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{CodexRolloutError, Result};
use crate::parser::content_text;
use crate::paths::{
    codex_rollout_path, default_codex_home, read_range, rollout_header, uuid_regex,
};
use crate::turn_end::{open_nonblock, read_at_exact_or_eof};

const QUESTION_SCAN_BYTES: u64 = 4 * 1024 * 1024;
const QUESTION_SCAN_CACHE_MAX: usize = 16;
const HISTORY_CHAIN_CACHE_MAX: usize = 64;
const LINES_BEFORE_CUT_CACHE_MAX: usize = 256;
const INCOMPLETE_CHAIN_TTL: Duration = Duration::from_secs(30);
const COUNT_LINES_CHUNK: usize = 16 * 1024 * 1024;

/// A queued `request_user_input_async` question that has not yet been answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedQuestion {
    pub key: String,
    pub title: String,
    pub options: Vec<String>,
}

/// One file segment in a paginated Codex rollout history chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistorySegment {
    pub path: PathBuf,
    pub end: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<FileIdentity>,
}

#[derive(Debug, Clone)]
struct QuestionScanState {
    ino: FileIdValue,
    size: u64,
    cut: bool,
    asked: Vec<QueuedQuestion>,
    answered: HashSet<String>,
}

#[derive(Debug, Clone)]
struct CachedHistoryChain {
    chain: Vec<HistorySegment>,
    complete: bool,
    at: Instant,
    live: Option<FileIdentity>,
}

#[derive(Debug, Clone, Copy)]
struct HistoryLimits {
    bytes: usize,
    text: usize,
}

static QUESTION_SCANS: LazyLock<Mutex<IndexMap<PathBuf, QuestionScanState>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static HISTORY_CHAINS: LazyLock<Mutex<IndexMap<PathBuf, CachedHistoryChain>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static LINES_BEFORE_CUT: LazyLock<Mutex<IndexMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static HISTORY_LIMITS: LazyLock<Mutex<HistoryLimits>> = LazyLock::new(|| {
    let bytes = 128 * 1024 * 1024;
    Mutex::new(HistoryLimits {
        bytes,
        text: 2 * bytes,
    })
});

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn question_reply_regex() -> Option<&'static Regex> {
    static RE: std::sync::OnceLock<Option<Regex>> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?s)^<send_user_message_question_reply>\s*(.*?)\s*</send_user_message_question_reply>$",
        )
        .ok()
    })
    .as_ref()
}

fn file_identity_from_meta(meta: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        FileIdentity::from_metadata(meta)
    }
    #[cfg(not(unix))]
    {
        FileIdentity::new(FileIdValue::from_u64(0), FileIdValue::from_u64(meta.len()))
    }
}

/// Scans `path` incrementally for unanswered `request_user_input_async` questions, oldest first.
///
/// Mirrors `unansweredCodexQuestions` in `ovis/server/codex.ts`.
pub fn unanswered_codex_questions(path: &Path) -> Result<Vec<QueuedQuestion>> {
    let file = open_nonblock(path)?;
    let stat = file.metadata().map_err(|source| CodexRolloutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !stat.is_file() {
        return Err(CodexRolloutError::NonRegularFile {
            path: path.to_path_buf(),
        });
    }
    let identity = file_identity_from_meta(&stat);
    let file_size = stat.len();

    let mut scan = {
        let map = lock_or_recover(&QUESTION_SCANS);
        if let Some(known) = map.get(path)
            && known.ino == identity.ino
            && file_size >= known.size
        {
            known.clone()
        } else {
            QuestionScanState {
                ino: identity.ino,
                size: file_size.saturating_sub(QUESTION_SCAN_BYTES),
                cut: file_size > QUESTION_SCAN_BYTES,
                asked: Vec::new(),
                answered: HashSet::new(),
            }
        }
    };

    if file_size > scan.size {
        let to_read = usize::try_from(file_size - scan.size).unwrap_or(usize::MAX);
        let bytes = read_at_exact_or_eof(&file, path, scan.size, to_read)?;
        let end = match bytes.iter().rposition(|&b| b == b'\n') {
            Some(pos) => pos + 1,
            None => 0,
        };
        let decoded = String::from_utf8_lossy(&bytes[..end]);
        let mut text: &str = &decoded;
        if scan.cut && end > 0 {
            if let Some(first_nl) = text.find('\n') {
                text = &text[first_nl + 1..];
            }
            scan.cut = false;
        }
        for line in text.split('\n') {
            if !line.contains("request_user_input_async") {
                continue;
            }
            let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if entry.get("type").and_then(Value::as_str) != Some("response_item") {
                continue;
            }
            let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
                continue;
            };
            let payload_type = payload.get("type").and_then(Value::as_str);
            if payload_type == Some("function_call")
                && payload.get("name").and_then(Value::as_str) == Some("request_user_input_async")
            {
                let args_str = payload
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Ok(Value::Object(args)) = serde_json::from_str::<Value>(args_str) else {
                    continue;
                };
                let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
                let questions = args
                    .get("questions")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for (index, raw_q) in questions.iter().enumerate() {
                    let q = raw_q.as_object();
                    let title = q
                        .and_then(|o| o.get("title"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| q.and_then(|o| o.get("question")).and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string();
                    let options = q
                        .and_then(|o| o.get("options"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|opt| match opt {
                                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                                    Value::Object(o) => o
                                        .get("label")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(ToString::to_string),
                                    _ => None,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    scan.asked.push(QueuedQuestion {
                        key: format!("{call_id}:{index}"),
                        title,
                        options,
                    });
                }
            } else if payload_type == Some("message")
                && payload.get("role").and_then(Value::as_str) == Some("user")
            {
                let content = content_text(payload.get("content").unwrap_or(&Value::Null), false);
                let reply_json = question_reply_regex()
                    .and_then(|re| re.captures(js_trim(&content)))
                    .and_then(|caps| caps.get(1))
                    .map_or("[]", |m| m.as_str());
                let Ok(Value::Array(items)) = serde_json::from_str::<Value>(reply_json) else {
                    continue;
                };
                for item in items {
                    let Some(qid_str) = item
                        .as_object()
                        .and_then(|o| o.get("questionItemId"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let Ok(Value::Array(id_arr)) = serde_json::from_str::<Value>(qid_str) else {
                        continue;
                    };
                    if let (Some(Value::String(call_id)), Some(idx_val)) =
                        (id_arr.get(1), id_arr.get(2))
                        && let Some(idx) = json_safe_integer(idx_val)
                    {
                        scan.answered.insert(format!("{call_id}:{idx}"));
                    }
                }
            }
        }
        scan.size += end as u64;
    }

    let unanswered: Vec<QueuedQuestion> = scan
        .asked
        .iter()
        .filter(|q| !scan.answered.contains(&q.key))
        .cloned()
        .collect();

    let mut map = lock_or_recover(&QUESTION_SCANS);
    map.shift_remove(path);
    map.insert(path.to_path_buf(), scan);
    if map.len() > QUESTION_SCAN_CACHE_MAX {
        map.shift_remove_index(0);
    }

    Ok(unanswered)
}

fn json_safe_integer(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f.abs() <= 9_007_199_254_740_991.0
    {
        return Some(f as i64);
    }
    None
}

/// Clears the cached history-chain table.
pub fn forget_history_chains() {
    lock_or_recover(&HISTORY_CHAINS).clear();
}

/// Removes the cached history chain for `path`.
pub fn forget_history_chain(path: &Path) {
    lock_or_recover(&HISTORY_CHAINS).shift_remove(path);
}

/// Clears cached history-chain and question-scan state for `path`.
pub fn forget_codex_state_for(path: &Path) {
    lock_or_recover(&HISTORY_CHAINS).shift_remove(path);
    lock_or_recover(&QUESTION_SCANS).shift_remove(path);
}

/// Clears all in-process Codex rollout caches (history chains, question scans, line counts).
pub fn forget_all_codex_state() {
    lock_or_recover(&HISTORY_CHAINS).clear();
    lock_or_recover(&QUESTION_SCANS).clear();
    lock_or_recover(&LINES_BEFORE_CUT).clear();
}

/// Overrides the history byte/text limits for tests.
///
/// Mirrors `limitCodexHistoryForTests` in `ovis/server/codex.ts`.
pub fn limit_codex_history_for_tests(bytes: usize, text: Option<usize>) {
    let mut limits = lock_or_recover(&HISTORY_LIMITS);
    limits.bytes = bytes;
    limits.text = text.unwrap_or_else(|| bytes.saturating_mul(2));
}

/// Returns the current `(history_bytes, history_text)` limits configured for Codex history scans.
#[must_use]
pub fn codex_history_limits() -> (usize, usize) {
    let limits = lock_or_recover(&HISTORY_LIMITS);
    (limits.bytes, limits.text)
}

fn count_lines(path: &Path, end: u64) -> Result<usize> {
    let stat = fs::metadata(path).map_err(|source| CodexRolloutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let id = file_identity_from_meta(&stat);
    let key = format!("{:?}:{:?}:{end}", id.dev, id.ino);
    if let Some(&known) = lock_or_recover(&LINES_BEFORE_CUT).get(&key) {
        return Ok(known);
    }
    let file =
        open_bound(path).map_err(|e| CodexRolloutError::from_open_bound(path.to_path_buf(), e))?;
    let mut lines = 0usize;
    let mut offset = 0u64;
    while offset < end {
        let to_read = usize::try_from((end - offset).min(COUNT_LINES_CHUNK as u64))
            .unwrap_or(COUNT_LINES_CHUNK);
        let chunk = read_at_exact_or_eof(&file, path, offset, to_read)?;
        if chunk.is_empty() {
            break;
        }
        lines += chunk.iter().filter(|&&b| b == b'\n').count();
        offset += chunk.len() as u64;
    }
    let mut cache = lock_or_recover(&LINES_BEFORE_CUT);
    cache.insert(key, lines);
    if cache.len() > LINES_BEFORE_CUT_CACHE_MAX {
        cache.shift_remove_index(0);
    }
    Ok(lines)
}

fn byte_at(path: &Path, offset: u64) -> Result<Option<u8>> {
    let file =
        open_bound(path).map_err(|e| CodexRolloutError::from_open_bound(path.to_path_buf(), e))?;
    let bytes = read_at_exact_or_eof(&file, path, offset, 1)?;
    Ok(bytes.first().copied())
}

fn first_ordinal(header: &Map<String, Value>) -> u64 {
    header
        .get("history_base")
        .and_then(Value::as_object)
        .and_then(|base| base.get("end_ordinal_exclusive"))
        .and_then(json_safe_integer)
        .and_then(|n| u64::try_from(n).ok())
        .unwrap_or(0)
}

fn holds_cut(path: &Path, ordinal: u64, end: u64) -> Result<bool> {
    let header = match rollout_header(path) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(false),
        Err(CodexRolloutError::Pending) => return Err(CodexRolloutError::Pending),
        Err(_) => return Ok(false),
    };
    let first = first_ordinal(&header);
    if ordinal <= first || end == 0 {
        return Ok(false);
    }
    let expected_lines = usize::try_from(ordinal - first).unwrap_or(usize::MAX);
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size < end || byte_at(path, end - 1)? != Some(b'\n') {
        return Ok(false);
    }
    Ok(count_lines(path, end)? == expected_lines)
}

fn readdir_names(path: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn thread_rollouts(home: &Path, thread_id: &str) -> Vec<PathBuf> {
    let sessions = home.join("sessions");
    let suffix = format!("-{thread_id}.jsonl");
    let segment_marker = format!("-{thread_id}_");
    let mut out = Vec::new();
    for year in readdir_names(&sessions) {
        let year_dir = sessions.join(&year);
        for month in readdir_names(&year_dir) {
            let month_dir = year_dir.join(&month);
            for day in readdir_names(&month_dir) {
                let day_dir = month_dir.join(&day);
                for name in readdir_names(&day_dir) {
                    if name.ends_with(&suffix) || name.contains(&segment_marker) {
                        out.push(day_dir.join(name));
                    }
                }
            }
        }
    }
    out
}

fn remember_chain(
    path: &Path,
    chain: Vec<HistorySegment>,
    complete: bool,
    live: Option<FileIdentity>,
) -> Vec<HistorySegment> {
    let mut cache = lock_or_recover(&HISTORY_CHAINS);
    cache.shift_remove(path);
    cache.insert(
        path.to_path_buf(),
        CachedHistoryChain {
            chain: chain.clone(),
            complete,
            at: Instant::now(),
            live,
        },
    );
    if cache.len() > HISTORY_CHAIN_CACHE_MAX {
        cache.shift_remove_index(0);
    }
    chain
}

fn history_chain(path: &Path, home: &Path) -> Result<Vec<HistorySegment>> {
    let live = fs::metadata(path).ok().map(|m| file_identity_from_meta(&m));
    {
        let cache = lock_or_recover(&HISTORY_CHAINS);
        if let Some(cached) = cache.get(path)
            && let (Some(c_live), Some(n_live)) = (cached.live, live)
            && same_file(c_live, n_live)
            && (cached.complete || cached.at.elapsed() < INCOMPLETE_CHAIN_TTL)
        {
            return Ok(cached.chain.clone());
        }
    }

    let mut chain: Vec<HistorySegment> = Vec::new();
    let mut current = path.to_path_buf();

    for _depth in 0..32 {
        let header_res = if let Some(identity) = chain.last().and_then(|s| s.identity) {
            read_bound(&[(current.clone(), identity)], || rollout_header(&current))
        } else {
            rollout_header(&current)
        };
        let header = match header_res {
            Ok(h) => h,
            Err(CodexRolloutError::Pending) => return Err(CodexRolloutError::Pending),
            Err(_) => return Ok(remember_chain(path, chain, false, live)),
        };
        let base = header
            .as_ref()
            .and_then(|h| h.get("history_base"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if base.is_empty() {
            return Ok(remember_chain(path, chain, true, live));
        }
        let thread_id = base.get("thread_id").and_then(Value::as_str).unwrap_or("");
        let ordinal = base
            .get("end_ordinal_exclusive")
            .and_then(json_safe_integer)
            .and_then(|n| u64::try_from(n).ok());
        let end = base
            .get("end_byte_offset")
            .and_then(json_safe_integer)
            .and_then(|n| (n > 0).then_some(n as u64));

        let (Some(ordinal), Some(end)) = (ordinal, end) else {
            return Ok(remember_chain(path, chain, false, live));
        };
        if !uuid_regex().is_some_and(|re| re.is_match(thread_id)) {
            return Ok(remember_chain(path, chain, false, live));
        }

        let mut holders: Vec<(PathBuf, FileIdentity)> = Vec::new();
        for candidate in thread_rollouts(home, thread_id) {
            let (Ok(meta), Ok(canonical)) =
                (fs::metadata(&candidate), fs::canonicalize(&candidate))
            else {
                continue;
            };
            let identity = file_identity_from_meta(&meta);
            let check = read_bound(
                &[(candidate.clone(), identity), (canonical.clone(), identity)],
                || -> Result<Option<(PathBuf, FileIdentity)>> {
                    let Some(resolved) = codex_rollout_path(&candidate, home)? else {
                        return Ok(None);
                    };
                    if resolved == current || chain.iter().any(|seg| seg.path == resolved) {
                        return Ok(None);
                    }
                    if holds_cut(&resolved, ordinal, end)? {
                        Ok(Some((resolved, identity)))
                    } else {
                        Ok(None)
                    }
                },
            )?;
            if let Some(holder) = check {
                holders.push(holder);
            }
        }

        if holders.len() != 1 {
            return Ok(remember_chain(path, chain, false, live));
        }
        let (holder_path, holder_id) = holders.remove(0);
        chain.push(HistorySegment {
            path: holder_path.clone(),
            end,
            identity: Some(holder_id),
        });
        current = holder_path;
    }

    Ok(remember_chain(path, chain, false, live))
}

fn live_chain(path: &Path, home: &Path) -> Result<Vec<HistorySegment>> {
    let chain = history_chain(path, home)?;
    let all_live = chain.iter().all(|seg| {
        let Some(expected) = seg.identity else {
            return false;
        };
        fs::metadata(&seg.path)
            .ok()
            .is_some_and(|m| same_file(expected, file_identity_from_meta(&m)))
    });
    if all_live {
        return Ok(chain);
    }
    forget_history_chain(path);
    history_chain(path, home)
}

/// Returns whether the resolved history chain for `path` reached the root rollout without gaps.
pub fn chain_complete(path: &Path, home: Option<&Path>) -> Result<bool> {
    let default_home;
    let home_dir = match home {
        Some(h) => h,
        None => {
            default_home = default_codex_home();
            &default_home
        }
    };
    let _ = live_chain(path, home_dir)?;
    Ok(lock_or_recover(&HISTORY_CHAINS)
        .get(path)
        .is_some_and(|entry| entry.complete))
}

/// Returns the ordered history segments for `path` (oldest ancestor first, ending with `path`).
///
/// Mirrors `codexHistorySegments` in `ovis/server/codex.ts`.
pub fn codex_history_segments(path: &Path, home: Option<&Path>) -> Result<Vec<HistorySegment>> {
    let default_home;
    let home_dir = match home {
        Some(h) => h,
        None => {
            default_home = default_codex_home();
            &default_home
        }
    };
    let mut segments = live_chain(path, home_dir)?;
    segments.reverse();
    let size = fs::metadata(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    segments.push(HistorySegment {
        path: path.to_path_buf(),
        end: size,
        identity: None,
    });
    Ok(segments)
}

/// Reads up to `budget` trailing bytes across `path` and its ancestor history chain.
///
/// Mirrors `codexHistoryTail` in `ovis/server/codex.ts`.
pub fn codex_history_tail(path: &Path, budget: u64, home: Option<&Path>) -> Result<String> {
    let default_home;
    let home_dir = match home {
        Some(h) => h,
        None => {
            default_home = default_codex_home();
            &default_home
        }
    };
    let size = fs::metadata(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    let mut segments = Vec::new();
    segments.push(HistorySegment {
        path: path.to_path_buf(),
        end: size,
        identity: None,
    });
    segments.extend(live_chain(path, home_dir)?);

    let mut chunks: Vec<String> = Vec::new();
    let mut remaining = budget;
    for segment in segments {
        if remaining == 0 {
            break;
        }
        let start = segment.end.saturating_sub(remaining);
        chunks.push(read_range(&segment.path, start, segment.end)?);
        remaining = remaining.saturating_sub(segment.end - start);
    }
    chunks.reverse();
    Ok(chunks.join("\n"))
}
