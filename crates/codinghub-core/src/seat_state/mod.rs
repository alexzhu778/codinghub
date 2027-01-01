pub mod decision_d133;
pub mod inspectors;
pub mod proc_scan;

use crate::herdr_adapter::{HerdrAdapter, NormalizedTerminal};
use crate::registry::{
    list_registered_project_dirs, parse_roster_content, RosterMember, SeatEnvRow,
};
use crate::seat_state::decision_d133::{
    dismiss_decision_latch, evaluate_decision_with_latch, read_transcript_messages, DecisionResult,
};
use crate::seat_state::inspectors::{
    count_matching_subcli_jobs, count_running_subcli_jobs, file_fingerprint, find_transcript_path,
    inspect_agy_or_omp, inspect_claude, inspect_codex, read_watch_self_report,
    scan_project_subcli_jobs_cached, CachedSubcliMeta, EngineInspection, RunningSubcliJob,
    STREAMING_WRITE_WINDOW_MS,
};
use crate::seat_state::proc_scan::{inspect_terminal_processes, scan_proc_snapshot};
use crate::{is_test_mode, now_ms};
use codinghub_engines::{
    engine_uses_watch_idle_correction, load_engine_capabilities, EngineCapability,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};

pub const DEFAULT_ACTIVE_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_IDLE_INTERVAL_MS: u64 = 5_000;
pub const DEFAULT_DONE_SETTLE_MS: i64 = 10_000;
pub const SHELL_OFFLINE_GRACE_MS: i64 = 30_000;
pub const SINGLE_TICK_BUDGET_MS: u64 = 200;
const EVENT_COALESCE_MS: u64 = 150;
const MIN_EVENT_TICK_INTERVAL_MS: u64 = 300;
const MORE_PENDING_BACKOFF_MS: [u64; 3] = [50, 100, 200];
pub const UNKNOWN_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DIAG_TEXT_LEN: usize = 256;
const MAX_FIELD_TEXT_LEN: usize = 256;
const MAX_DECISION_QUESTION_LEN: usize = 512;

const EXCLUDED_HERDR_RECORD_IDS: &[&str] = &["codinghub/mail-stuck"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeatStateRecord {
    #[serde(rename = "projectRoot")]
    pub project_root: Option<String>,
    pub seat: Option<String>,
    pub position: Option<String>,
    pub terminal: Option<String>,
    #[serde(rename = "terminalName")]
    pub terminal_name: Option<String>,
    pub engine: Option<String>,
    #[serde(rename = "nativeId")]
    pub native_id: Option<String>,
    #[serde(rename = "terminalLive")]
    pub terminal_live: bool,
    pub state: String,
    pub reasons: Vec<String>,
    #[serde(rename = "foregroundBusy")]
    pub foreground_busy: bool,
    #[serde(rename = "mailDeliverable")]
    pub mail_deliverable: bool,
    #[serde(rename = "blockedReason")]
    pub blocked_reason: Option<String>,
    #[serde(rename = "errorDetail")]
    pub error_detail: Option<String>,
    #[serde(rename = "unknownReason")]
    pub unknown_reason: Option<String>,
    #[serde(rename = "herdrRawState")]
    pub herdr_raw_state: Option<String>,
    #[serde(rename = "herdrRecordIds")]
    pub herdr_record_ids: Vec<String>,
    #[serde(rename = "watchArmed")]
    pub watch_armed: bool,
    #[serde(rename = "runningSubclis")]
    pub running_subclis: u32,
    #[serde(rename = "runningNativeSubagents")]
    pub running_native_subagents: u32,
    #[serde(rename = "runningBgCommands")]
    pub running_bg_commands: u32,
    #[serde(rename = "unattributedPids")]
    pub unattributed_pids: Vec<u32>,
    #[serde(rename = "stateSinceMs")]
    pub state_since_ms: i64,
    #[serde(rename = "lastStoppedAtMs")]
    pub last_stopped_at_ms: Option<i64>,
    #[serde(rename = "updatedAtMs")]
    pub updated_at_ms: i64,
    #[serde(rename = "probeTier")]
    pub probe_tier: String,
    #[serde(rename = "needsDecision")]
    pub needs_decision: bool,
    #[serde(rename = "decisionQuestion")]
    pub decision_question: Option<String>,
    #[serde(rename = "decisionCount", default)]
    pub decision_count: u32,
    #[serde(skip)]
    pub has_transcript_evidence: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeatEventFrame {
    pub seq: u64,
    pub kind: String,
    #[serde(rename = "prevState")]
    pub prev_state: Option<String>,
    #[serde(rename = "currState")]
    pub curr_state: String,
    pub record: SeatStateRecord,
    #[serde(rename = "emittedAtMs")]
    pub emitted_at_ms: i64,
}

#[derive(Debug, Clone, Default)]
struct PerSeatTracker {
    prev_bytes: Option<u64>,
    resident_baseline: Option<HashSet<u32>>,
}

#[derive(Debug, Clone)]
struct CachedInspection {
    path: PathBuf,
    size: u64,
    mtime_ns: i128,
    subagents_mtime_ns: Option<i128>,
    watch_self_idle: Option<bool>,
    ext_busy: Option<bool>,
    watch_armed: bool,
    inspection: EngineInspection,
    decision: DecisionResult,
}

fn secret_redactors() -> &'static Vec<(Regex, &'static str)> {
    static REDACTORS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    REDACTORS.get_or_init(|| {
        vec![
            // URL userinfo (scheme://user:pass@host) -> keep scheme + host.
            (
                Regex::new(r#"(?i)([a-z][a-z0-9+.-]*://)[^/\s@"'<>]+@"#).unwrap(),
                "${1}[REDACTED]@",
            ),
            // CodingHub external session identity tag `[CH-ID:...]`.
            (
                Regex::new(r#"(?i)\[CH-ID:[^\]]+\]"#).unwrap(),
                "[REDACTED]",
            ),
            // Authorization headers with quoted value (may contain spaces).
            (
                Regex::new(
                    r#"(?i)\b(?:proxy-)?authorization\s*[=:]\s*(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')"#,
                )
                .unwrap(),
                "[REDACTED]",
            ),
            // Authorization headers with optional scheme (unquoted).
            (
                Regex::new(
                    r#"(?i)\b(?:proxy-)?authorization\s*[=:]\s*(?:(?:bearer|basic)\s+)?[^\s,;'"<>]+"#,
                )
                .unwrap(),
                "[REDACTED]",
            ),
            // JSON quoted key + quoted value (may contain spaces), e.g. `"api_key": "my secret value"`.
            (
                Regex::new(
                    r#"(?i)"[A-Za-z0-9_.-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)[A-Za-z0-9_.-]*"\s*:\s*"(?:[^"\\]|\\.)*""#,
                )
                .unwrap(),
                "[REDACTED]",
            ),
            // JSON quoted key + unquoted value, e.g. `"token": abc123`.
            (
                Regex::new(
                    r#"(?i)"[A-Za-z0-9_.-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)[A-Za-z0-9_.-]*"\s*:\s*[^\s,}\]"'<>]+"#,
                )
                .unwrap(),
                "[REDACTED]",
            ),
            // Shell/env/log key="value with spaces" or key='value with spaces'.
            (
                Regex::new(
                    r#"(?i)(^|[^A-Za-z0-9_-])[A-Za-z0-9_-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)[A-Za-z0-9_-]*\s*[=:]\s*(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')"#,
                )
                .unwrap(),
                "${1}[REDACTED]",
            ),
            // key=value / key: value for secret/token/password/api_key fields (unquoted).
            (
                Regex::new(
                    r#"(?i)(^|[^A-Za-z0-9_-])[A-Za-z0-9_-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|client[_-]?secret|api[_-]?key|password|passwd|secret|token)[A-Za-z0-9_-]*\s*[=:]\s*[^\s,;'"<>]+"#,
                )
                .unwrap(),
                "${1}[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\bBasic\s+[A-Za-z0-9+/=._-]+").unwrap(),
                "[REDACTED]",
            ),
            // Provider-specific token formats: GitHub, GitLab, Google AI/Cloud, AWS, Slack, JWT.
            (
                Regex::new(r"(?i)\bgithub_pat_[A-Za-z0-9_]{8,}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\b(?:ghp|gho|ghs|ghu|ghr)_[A-Za-z0-9_]{8,}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\bglpat-[A-Za-z0-9_-]{8,}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\bAIza[0-9A-Za-z_-]{16,}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\bxox[a-zA-Z]-[0-9A-Za-z-]{8,}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\b")
                    .unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\b(?:sk|pk|pat)[-_][A-Za-z0-9_-]{4,}").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\buser_[A-Za-z0-9_-]{6,}").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(
                    r"(?i)\b(?:sk|pk|ghp|gho|ghs|ghu|ghr|pat|api[_-]?key|token|secret|password)[=: ]+[A-Za-z0-9._~+/=-]{6,}",
                )
                .unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+\b").unwrap(),
                "[REDACTED]",
            ),
        ]
    })
}

pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for (re, replacement) in secret_redactors() {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

fn redact_json_value(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secrets(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json_value).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_json_value(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn sanitize_text(value: Option<String>, max_len: usize) -> Option<String> {
    let raw = value?;
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut redacted = redact_secrets(trimmed);
    if redacted.chars().count() > max_len {
        let keep = max_len.saturating_sub(3);
        redacted = format!("{}...", redacted.chars().take(keep).collect::<String>());
    }
    Some(redacted)
}

/// Resolve `seat-unknown.log` path (`core/l2/seat-state.mjs:1550-1565`).
/// In test mode without explicit `CODINGHUB_STATE_DIR` or `CODINGHUB_PROJECTS_FILE`,
/// returns `None` so tests NEVER write to the real user state directory.
pub fn resolve_unknown_log_path(env: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(dir) = env
        .get("CODINGHUB_STATE_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(dir).join("seat-unknown.log"));
    }
    if let Some(proj_file) = env
        .get("CODINGHUB_PROJECTS_FILE")
        .or_else(|| env.get("MULTI_CLI_PROJECTS_FILE"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        && let Some(parent) = Path::new(proj_file).parent()
    {
        return Some(parent.join("seat-unknown.log"));
    }
    if is_test_mode(env) {
        return None;
    }
    let home = env
        .get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(crate::real_os_home_dir)?;
    Some(home.join(".local").join("state").join("codinghub").join("seat-unknown.log"))
}

/// Append a JSONL entry to `seat-unknown.log` under an exclusive `flock` lock
/// with 2MiB size-based rotation (`I-457`).
pub fn append_unknown_log_entry(log_path: &Path, entry: &Value) {
    let Some(parent) = log_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));

    let lock_path = PathBuf::from(format!("{}.lock", log_path.display()));
    let Ok(lock_file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    else {
        return;
    };
    // Acquire exclusive advisory lock to serialize rotation + append across processes/threads.
    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return;
    }

    let size = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    if size >= UNKNOWN_LOG_MAX_BYTES {
        let rotated = PathBuf::from(format!("{}.1", log_path.display()));
        let _ = std::fs::rename(log_path, rotated);
    }

    let sanitized_entry = redact_json_value(entry);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path)
        && let Ok(line) = serde_json::to_string(&sanitized_entry)
    {
        let _ = writeln!(f, "{line}");
        let _ = std::fs::set_permissions(log_path, std::fs::Permissions::from_mode(0o600));
    }

    let _ = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
}

/// Single authoritative finalizer (B4 + Errata 12 + `C1364` #1 secret redaction):
/// - `foregroundBusy = (state == "working" && reasons.contains("main_turn"))`
/// - `mailDeliverable = (terminalLive && state != "offline" && state != "blocked" && !foregroundBusy)`
///   so `state == "unknown"` with `terminalLive == true` ALWAYS keeps `mailDeliverable = true`.
/// - Redacts all secrets/tokens/credentials from diagnostic & terminal-sourced strings.
pub fn finalize_seat_record(mut rec: SeatStateRecord) -> SeatStateRecord {
    rec.herdr_record_ids = rec
        .herdr_record_ids
        .into_iter()
        .filter_map(|id| sanitize_text(Some(id), MAX_DIAG_TEXT_LEN))
        .filter(|id| !EXCLUDED_HERDR_RECORD_IDS.contains(&id.as_str()))
        .take(32)
        .collect();
    let valid_state = matches!(
        rec.state.as_str(),
        "offline" | "working" | "done" | "idle" | "blocked" | "error" | "unknown"
    );
    if !valid_state {
        rec.state = "unknown".to_string();
    }
    rec.foreground_busy =
        rec.state == "working" && rec.reasons.iter().any(|r| r == "main_turn");
    let is_duplicate_live = rec
        .unknown_reason
        .as_deref()
        .is_some_and(|r| r.starts_with("duplicate_live_terminals:"));
    rec.mail_deliverable = rec.terminal_live
        && rec.state != "offline"
        && rec.state != "blocked"
        && !rec.foreground_busy
        && !is_duplicate_live;

    rec.project_root = sanitize_text(rec.project_root, MAX_FIELD_TEXT_LEN);
    rec.seat = sanitize_text(rec.seat, MAX_FIELD_TEXT_LEN);
    rec.position = sanitize_text(rec.position, MAX_FIELD_TEXT_LEN);
    rec.terminal = sanitize_text(rec.terminal, MAX_FIELD_TEXT_LEN);
    rec.terminal_name = sanitize_text(rec.terminal_name, MAX_FIELD_TEXT_LEN);
    rec.engine = sanitize_text(rec.engine, MAX_FIELD_TEXT_LEN);
    rec.native_id = sanitize_text(rec.native_id, MAX_FIELD_TEXT_LEN);
    rec.herdr_raw_state = sanitize_text(rec.herdr_raw_state, MAX_DIAG_TEXT_LEN);
    rec.decision_question = sanitize_text(rec.decision_question, MAX_DECISION_QUESTION_LEN);

    if rec.state != "blocked" {
        rec.blocked_reason = None;
    } else {
        rec.blocked_reason = sanitize_text(rec.blocked_reason, MAX_DIAG_TEXT_LEN);
    }
    if rec.state != "error" {
        rec.error_detail = None;
    } else {
        rec.error_detail = sanitize_text(rec.error_detail, MAX_DIAG_TEXT_LEN);
    }
    if rec.state != "unknown" {
        rec.unknown_reason = None;
    } else {
        rec.unknown_reason = sanitize_text(rec.unknown_reason, MAX_DIAG_TEXT_LEN);
    }
    rec
}

fn normalize_engine_name(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || matches!(s.as_str(), "—" | "-" | "?") {
        return None;
    }
    Some(match s.as_str() {
        "claude-code" | "claudecode" => "claude".to_string(),
        "codex-cli" => "codex".to_string(),
        "antigravity" => "agy".to_string(),
        other => other.to_string(),
    })
}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || matches!(s, "—" | "-" | "?") {
        return None;
    }
    Some(s.to_string())
}

fn probe_tier_for_engine(engine: Option<&str>) -> &'static str {
    match engine.unwrap_or("") {
        "claude" | "codex" | "agy" => "certified",
        "pi" | "omp" | "opencode" | "kimi" | "grok" | "zcode" => "degraded",
        _ => "certified",
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum MemberMatch {
    Matched(RosterMember),
    Ambiguous(usize),
    None,
}

/// D-064 / B8 seat identity matching:
/// 1. `roster.md` `hcTerm` == `terminal.address`
/// 2. `codinghub.seat` / `seat` / `agent_panel.seat` label
/// 3. `nativeId` / `agent_panel.session_id` label
/// 4. Unique `terminal.name` match (if multiple candidates match, return Ambiguous -> `unknown` + log).
fn match_member_d064(terminal: &NormalizedTerminal, members: &[RosterMember]) -> MemberMatch {
    let candidates: Vec<&RosterMember> = members
        .iter()
        .filter(|m| {
            let nm = m.name.trim();
            !nm.is_empty() && !nm.eq_ignore_ascii_case("human")
        })
        .collect();
    if candidates.is_empty() {
        return MemberMatch::None;
    }

    let addr = terminal.address.as_deref().unwrap_or("").trim();
    let name = terminal.name.as_deref().unwrap_or("").trim();
    let label_seat = terminal
        .labels
        .get("codinghub.seat")
        .or_else(|| terminal.labels.get("seat"))
        .or_else(|| terminal.labels.get("agent_panel.seat"))
        .and_then(|v| v.as_str())
        .and_then(|s| clean_opt(Some(s)));
    let label_session = terminal
        .labels
        .get("agent_panel.session_id")
        .or_else(|| terminal.labels.get("codinghub.nativeId"))
        .and_then(|v| v.as_str())
        .and_then(|s| clean_opt(Some(s)));

    // Priority 1: hcTerm matches terminal address (or name / label_seat)
    let p1: Vec<&RosterMember> = candidates
        .iter()
        .copied()
        .filter(|m| {
            clean_opt(m.hc_term.as_deref())
                .map(|ht| {
                    (!addr.is_empty() && ht == addr)
                        || (!name.is_empty() && ht == name)
                        || label_seat.as_deref() == Some(ht.as_str())
                })
                .unwrap_or(false)
        })
        .collect();
    if p1.len() == 1 {
        return MemberMatch::Matched(p1[0].clone());
    }
    if p1.len() > 1 {
        return MemberMatch::Ambiguous(p1.len());
    }

    // Priority 2: codinghub.seat label matches member name
    if let Some(ls) = label_seat.as_deref() {
        let p2: Vec<&RosterMember> = candidates
            .iter()
            .copied()
            .filter(|m| m.name.trim() == ls)
            .collect();
        if p2.len() == 1 {
            return MemberMatch::Matched(p2[0].clone());
        }
        if p2.len() > 1 {
            return MemberMatch::Ambiguous(p2.len());
        }
    }

    // Priority 3: nativeId matches session_id label
    if let Some(lsess) = label_session.as_deref() {
        let p3: Vec<&RosterMember> = candidates
            .iter()
            .copied()
            .filter(|m| clean_opt(m.native_id.as_deref()).as_deref() == Some(lsess))
            .collect();
        if p3.len() == 1 {
            return MemberMatch::Matched(p3[0].clone());
        }
        if p3.len() > 1 {
            return MemberMatch::Ambiguous(p3.len());
        }
    }

    MemberMatch::None
}

fn path_within(child: &str, parent: &str) -> bool {
    let c = Path::new(child);
    let p = Path::new(parent);
    c == p || c.starts_with(p)
}

#[derive(Debug, Clone)]
struct HerdrSignals {
    terminal_live: bool,
    raw_state: Option<String>,
    record_ids: Vec<String>,
    blocked: bool,
    blocked_reason: Option<String>,
    error: bool,
    error_detail: Option<String>,
    working: bool,
    idle: bool,
}

fn extract_herdr_signals(terminal: &NormalizedTerminal) -> HerdrSignals {
    let term_state = terminal
        .state
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let explicit_dead = matches!(
        term_state.as_str(),
        "exited" | "dead" | "offline" | "closed" | "finished"
    );
    if explicit_dead {
        return HerdrSignals {
            terminal_live: false,
            raw_state: Some(term_state),
            record_ids: Vec::new(),
            blocked: false,
            blocked_reason: None,
            error: false,
            error_detail: None,
            working: false,
            idle: false,
        };
    }

    let raw_status = terminal
        .status
        .as_ref()
        .and_then(|s| s.get("state").and_then(|v| v.as_str()).or_else(|| s.as_str()))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if !term_state.is_empty() {
                Some(term_state.clone())
            } else {
                None
            }
        });

    let mut record_ids = Vec::new();
    let mut record_blocked = false;
    let mut record_blocked_reason = None;
    if let Some(records) = terminal.raw.get("records").and_then(|v| v.as_array()) {
        for rec in records {
            if let Some(id) = rec
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                if EXCLUDED_HERDR_RECORD_IDS.contains(&id) {
                    continue;
                }
                record_ids.push(id.to_string());
                let rtype = rec
                    .get("type")
                    .or_else(|| rec.get("kind"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    rtype.as_str(),
                    "blocked" | "waiting_approval" | "waiting_input" | "needs_input" | "permission"
                ) {
                    record_blocked = true;
                    record_blocked_reason = Some(id.to_string());
                }
            }
        }
    }

    let raw_str = raw_status.as_deref().unwrap_or("");
    // Wide blocked detection (B3), matching `scripts/activity/probe-core.mjs:270-288`
    let status_blocked = matches!(
        raw_str,
        "blocked" | "waiting_approval" | "waiting_input" | "needs_input"
    ) || terminal
        .raw
        .get("blocked")
        .and_then(|v| v.as_bool())
        == Some(true);
    let blocked = status_blocked || record_blocked;
    let blocked_reason = if blocked {
        let non_empty = |v: Option<&Value>| v.and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        non_empty(terminal.raw.get("blockedReason"))
            .or_else(|| non_empty(terminal.raw.get("turn").and_then(|t| t.get("reason"))))
            .or(record_blocked_reason)
            .or_else(|| record_ids.first().cloned())
            .or_else(|| ["msg", "message", "detail", "reason"].iter().find_map(|k| non_empty(terminal.status.as_ref().and_then(|s| s.get(*k)))))
            .or_else(|| Some("herdr_blocked".to_string()))
    } else { None };

    let error = matches!(raw_str, "error" | "failed" | "crashed");
    let error_detail = if error {
        terminal
            .raw
            .get("errorDetail")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                terminal
                    .raw
                    .get("turn")
                    .and_then(|t| t.get("error"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                terminal
                    .status
                    .as_ref()
                    .and_then(|s| s.get("detail").or_else(|| s.get("message")))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| Some("herdr_error".to_string()))
    } else {
        None
    };

    let working = matches!(raw_str, "working" | "running" | "busy" | "thinking" | "streaming");
    let idle = matches!(raw_str, "idle" | "done" | "ready" | "waiting");

    HerdrSignals {
        terminal_live: true,
        raw_state: raw_status,
        record_ids,
        blocked,
        blocked_reason,
        error,
        error_detail,
        working,
        idle,
    }
}

fn expand_tilde(raw: &str, home_dir: &Path) -> Option<PathBuf> {
    let s = raw.trim();
    if s.is_empty() || matches!(s, "—" | "-" | "?") {
        return None;
    }
    if s == "~" {
        return Some(home_dir.to_path_buf());
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return Some(home_dir.join(rest));
    }
    Some(PathBuf::from(s))
}

fn read_proc_env_var(proc_root: &Path, pid: u32, key: &str) -> Option<String> {
    let bytes = std::fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    let prefix = format!("{key}=");
    for part in bytes.split(|b| *b == 0) {
        if let Ok(s) = std::str::from_utf8(part)
            && let Some(val) = s.strip_prefix(&prefix)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Resolve multi-account config/home directories matching `core/l2/seat-state.mjs:1328-1546`.
fn resolve_account_dirs(
    engine: Option<&str>,
    terminal: &NormalizedTerminal,
    seat_name: Option<&str>,
    seat_envs: &[SeatEnvRow],
    proc_root: &Path,
    home_dir: &Path,
    env: &HashMap<String, String>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push_unique = |p: Option<PathBuf>| {
        if let Some(path) = p
            && !dirs.iter().any(|d| d == &path)
        {
            dirs.push(path);
        }
    };

    let proc_env_key = match engine {
        Some("claude") => Some("CLAUDE_CONFIG_DIR"),
        Some("codex") => Some("CODEX_HOME"),
        Some("kimi") => Some("KIMI_CODE_HOME"),
        Some("grok") => Some("GROK_HOME"),
        Some("agy") => Some("HOME"),
        _ => None,
    };

    if let Some(key) = proc_env_key {
        for pid in [terminal.fg_pid, terminal.pid].into_iter().flatten() {
            if let Some(val) = read_proc_env_var(proc_root, pid, key) {
                push_unique(expand_tilde(&val, home_dir));
            }
        }
    }

    // Terminal labels (`agent_panel.account_home`, `agent_panel.instance_dir`, `codinghub.agy_home`)
    for label_key in [
        "codinghub.agy_home",
        "agent_panel.account_home",
        "agent_panel.instance_dir",
    ] {
        if let Some(raw) = terminal.labels.get(label_key).and_then(|v| v.as_str()) {
            push_unique(expand_tilde(raw, home_dir));
        }
    }

    // Roster `seatEnvs` table (`accountHome`, `instanceDir`)
    if let Some(name) = seat_name {
        for row in seat_envs {
            if row.name.trim() == name {
                if let Some(ah) = row.account_home.as_deref() {
                    push_unique(expand_tilde(ah, home_dir));
                }
                if let Some(id) = row.instance_dir.as_deref() {
                    push_unique(expand_tilde(id, home_dir));
                }
            }
        }
    }

    // Server env overrides for secondary accounts
    if let Some(key) = proc_env_key
        && key != "HOME"
        && let Some(val) = env.get(key)
    {
        push_unique(expand_tilde(val, home_dir));
    }

    dirs
}

fn is_terminal_exited(terminal: &NormalizedTerminal) -> bool {
    matches!(
        terminal
            .state
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "exited" | "dead" | "offline" | "closed" | "finished"
    )
}

/// Core 4-layer evidence fusion for a single live terminal.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_terminal_state(
    terminal: &NormalizedTerminal,
    project_root: Option<&str>,
    member_match: &MemberMatch,
    seat_envs: &[SeatEnvRow],
    proc_root: &Path,
    proc_snapshot: &proc_scan::ProcSnapshot,
    home_dir: &Path,
    env: &HashMap<String, String>,
    catalog: &BTreeMap<String, EngineCapability>,
    prev_record: Option<&SeatStateRecord>,
    prev_bytes: Option<u64>,
    resident_baseline: Option<&HashSet<u32>>,
    now_ms: i64,
) -> (SeatStateRecord, Option<u64>) {
    evaluate_terminal_state_cached(
        terminal,
        project_root,
        member_match,
        seat_envs,
        proc_root,
        proc_snapshot,
        home_dir,
        env,
        catalog,
        prev_record,
        prev_bytes,
        resident_baseline,
        None,
        None,
        None,
        now_ms,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_terminal_state_cached(
    terminal: &NormalizedTerminal,
    project_root: Option<&str>,
    member_match: &MemberMatch,
    seat_envs: &[SeatEnvRow],
    proc_root: &Path,
    proc_snapshot: &proc_scan::ProcSnapshot,
    home_dir: &Path,
    env: &HashMap<String, String>,
    catalog: &BTreeMap<String, EngineCapability>,
    prev_record: Option<&SeatStateRecord>,
    prev_bytes: Option<u64>,
    resident_baseline: Option<&HashSet<u32>>,
    precomputed_subcli_count: Option<u32>,
    transcript_path_cache: Option<&Mutex<HashMap<String, PathBuf>>>,
    inspection_cache: Option<&Mutex<HashMap<String, CachedInspection>>>,
    now_ms: i64,
) -> (SeatStateRecord, Option<u64>) {
    let herdr_sig = extract_herdr_signals(terminal);

    // D-064 ambiguous match => conservative `unknown`
    if let MemberMatch::Ambiguous(n) = member_match {
        let rec = finalize_seat_record(SeatStateRecord {
            project_root: project_root.map(|s| s.to_string()),
            seat: None,
            position: None,
            terminal: terminal.address.clone(),
            terminal_name: terminal.name.clone(),
            engine: None,
            native_id: None,
            terminal_live: herdr_sig.terminal_live,
            state: "unknown".to_string(),
            reasons: Vec::new(),
            foreground_busy: false,
            mail_deliverable: true,
            blocked_reason: None,
            error_detail: None,
            unknown_reason: Some(format!("ambiguous_roster_match:{n}")),
            herdr_raw_state: herdr_sig.raw_state,
            herdr_record_ids: herdr_sig.record_ids,
            watch_armed: false,
            running_subclis: 0,
            running_native_subagents: 0,
            running_bg_commands: 0,
            unattributed_pids: Vec::new(),
            state_since_ms: prev_record
                .filter(|p| p.state == "unknown")
                .map(|p| p.state_since_ms)
                .unwrap_or(now_ms),
            last_stopped_at_ms: prev_record.and_then(|p| p.last_stopped_at_ms),
            updated_at_ms: now_ms,
            probe_tier: "certified".to_string(),
            needs_decision: false,
            decision_question: None,
            decision_count: 0,
            has_transcript_evidence: false,
        });
        return (rec, prev_bytes);
    }

    let member = match member_match {
        MemberMatch::Matched(m) => Some(m),
        _ => None,
    };

    let seat = clean_opt(member.map(|m| m.name.as_str()))
        .or_else(|| {
            clean_opt(
                terminal
                    .labels
                    .get("codinghub.seat")
                    .or_else(|| terminal.labels.get("seat"))
                    .and_then(|v| v.as_str()),
            )
        })
        .or_else(|| clean_opt(terminal.name.as_deref()))
        .or_else(|| clean_opt(terminal.address.as_deref()));

    let position = clean_opt(member.map(|m| m.position.as_str())).or_else(|| {
        clean_opt(
            terminal
                .labels
                .get("codinghub.role")
                .or_else(|| terminal.labels.get("codinghub.position"))
                .and_then(|v| v.as_str()),
        )
    });

    let engine = member
        .and_then(|m| m.engine.as_deref())
        .and_then(normalize_engine_name)
        .or_else(|| {
            terminal
                .labels
                .get("codinghub.engine")
                .or_else(|| terminal.labels.get("engine"))
                .or_else(|| terminal.labels.get("agent_panel.agent"))
                .and_then(|v| v.as_str())
                .and_then(normalize_engine_name)
        })
        .or_else(|| {
            terminal
                .status
                .as_ref()
                .and_then(|s| s.get("app"))
                .and_then(|v| v.as_str())
                .and_then(normalize_engine_name)
        })
        .or_else(|| {
            terminal
                .raw
                .get("agent")
                .and_then(|v| v.as_str())
                .and_then(normalize_engine_name)
        });

    let native_id = clean_opt(member.and_then(|m| m.native_id.as_deref())).or_else(|| {
        clean_opt(
            terminal
                .labels
                .get("codinghub.nativeId")
                .or_else(|| terminal.labels.get("codinghub.sessionId"))
                .or_else(|| terminal.labels.get("agent_panel.session_id"))
                .and_then(|v| v.as_str()),
        )
    });

    let probe_tier = probe_tier_for_engine(engine.as_deref()).to_string();

    if !herdr_sig.terminal_live {
        let rec = finalize_seat_record(SeatStateRecord {
            project_root: project_root.map(|s| s.to_string()),
            seat,
            position,
            terminal: terminal.address.clone(),
            terminal_name: terminal.name.clone(),
            engine,
            native_id,
            terminal_live: false,
            state: "offline".to_string(),
            reasons: Vec::new(),
            foreground_busy: false,
            mail_deliverable: false,
            blocked_reason: None,
            error_detail: None,
            unknown_reason: None,
            herdr_raw_state: herdr_sig.raw_state,
            herdr_record_ids: Vec::new(),
            watch_armed: false,
            running_subclis: 0,
            running_native_subagents: 0,
            running_bg_commands: 0,
            unattributed_pids: Vec::new(),
            state_since_ms: prev_record
                .filter(|p| p.state == "offline")
                .map(|p| p.state_since_ms)
                .unwrap_or(now_ms),
            last_stopped_at_ms: prev_record.and_then(|p| p.last_stopped_at_ms),
            updated_at_ms: now_ms,
            probe_tier,
            needs_decision: false,
            decision_question: None,
            decision_count: 0,
            has_transcript_evidence: false,
        });
        return (rec, prev_bytes);
    }

    if member.is_some_and(|m| !m.position.eq_ignore_ascii_case("human") && !m.name.eq_ignore_ascii_case("human") && m.engine.as_deref().and_then(normalize_engine_name).is_some()) {
        let probe = proc_scan::inspect_bare_shell_no_children(proc_root, proc_snapshot, terminal.pid, terminal.fg_pid, &terminal.fg_argv);
        let age = terminal.created_ms.filter(|&c| c > 0).map(|c| (now_ms - c).max(0)).or_else(|| probe.proc_age_ms.map(|a| a as i64));
        if probe.is_bare_shell_no_children && age.is_some_and(|a| a >= SHELL_OFFLINE_GRACE_MS) {
            return (finalize_seat_record(SeatStateRecord {
                project_root: project_root.map(str::to_string), seat, position,
                terminal: terminal.address.clone(), terminal_name: terminal.name.clone(), engine, native_id,
                terminal_live: true, state: "offline".to_string(), herdr_raw_state: herdr_sig.raw_state, herdr_record_ids: herdr_sig.record_ids,
                state_since_ms: prev_record.filter(|p| p.state == "offline").map(|p| p.state_since_ms).unwrap_or(now_ms),
                last_stopped_at_ms: prev_record.and_then(|p| p.last_stopped_at_ms), updated_at_ms: now_ms, probe_tier, ..Default::default()
            }), prev_bytes);
        }
    }

    // Layer 3: subcli jobs (pre-scanned once per project per tick when available) & watch self-report
    let running_subclis = match precomputed_subcli_count {
        Some(c) => c,
        None => match project_root {
            Some(root) if seat.is_some() || position.is_some() => count_running_subcli_jobs(
                Path::new(root),
                seat.as_deref(),
                position.as_deref(),
                proc_root,
                proc_snapshot,
            ),
            _ => 0,
        },
    };
    let watch = match seat.as_deref() {
        Some(s) => read_watch_self_report(
            project_root.map(Path::new),
            s,
            env,
            proc_root,
            proc_snapshot,
            now_ms,
        ),
        None => Default::default(),
    };

    // Layer 4: transcript inspection (with path cache & unchanged-file inspection cache)
    let transcript_path = match (engine.as_deref(), native_id.as_deref()) {
        (Some(eng), Some(nid)) => {
            let cache_key = format!(
                "{eng}\0{nid}\0{}",
                terminal.address.as_deref().unwrap_or("")
            );
            let cached_hit = transcript_path_cache
                .and_then(|c| c.lock().ok().and_then(|g| g.get(&cache_key).cloned()))
                .filter(|p| p.is_file());
            if let Some(p) = cached_hit {
                Some(p)
            } else {
                let account_dirs = resolve_account_dirs(
                    Some(eng),
                    terminal,
                    seat.as_deref(),
                    seat_envs,
                    proc_root,
                    home_dir,
                    env,
                );
                let found = find_transcript_path(eng, nid, home_dir, &account_dirs);
                if let (Some(p), Some(cache)) = (found.as_ref(), transcript_path_cache)
                    && let Ok(mut g) = cache.lock()
                {
                    if g.len() >= 1024 {
                        g.clear();
                    }
                    g.insert(cache_key, p.clone());
                }
                found
            }
        }
        _ => None,
    };

    // Pre-pass /proc to see if subtree has active processes
    let proc_info = inspect_terminal_processes(
        proc_root,
        proc_snapshot,
        terminal.pid,
        terminal.fg_pid,
        false,
        herdr_sig.working,
        resident_baseline,
    );
    let has_active_subtree_procs = !proc_info.active_bg_pids.is_empty();

    let (engine_insp, decision): (EngineInspection, DecisionResult) =
        match (engine.as_deref(), transcript_path.as_deref()) {
            (Some(eng), Some(tp)) if matches!(eng, "claude" | "codex" | "agy" | "omp") => {
                let fp = file_fingerprint(tp);
                let subagents_mtime_ns = if eng == "claude" {
                    let sub_dir = tp
                        .parent()
                        .and_then(|p| {
                            let sid = native_id
                                .as_deref()
                                .or_else(|| tp.file_stem().and_then(|s| s.to_str()))?;
                            Some(p.join(sid).join("subagents"))
                        });
                    sub_dir
                        .as_deref()
                        .and_then(file_fingerprint)
                        .map(|(_, mt)| mt)
                } else {
                    None
                };
                let term_key = terminal.address.as_deref().unwrap_or("");
                let cached = fp.and_then(|(sz, mt)| {
                    let cache = inspection_cache?;
                    let g = cache.lock().ok()?;
                    let entry = g.get(term_key)?;
                    if entry.path == tp
                        && entry.size == sz
                        && entry.mtime_ns == mt
                        && entry.subagents_mtime_ns == subagents_mtime_ns
                        && entry.watch_self_idle == watch.watch_self_idle
                        && entry.ext_busy == watch.ext_busy
                        && entry.watch_armed == watch.watch_armed
                        && prev_bytes == Some(sz)
                    {
                        let mut insp = entry.inspection.clone();
                        // Do NOT reuse cached inspection when time-expiring subagents or bg tasks
                        // are active, so Claude's 10-minute stale subagent / 30-second empty
                        // subagent expirations fire even when transcript files are unchanged.
                        if insp.running_native_subagents > 0
                            || insp.running_bg_commands_from_engine > 0
                            || insp.has_transcript_bg_commands
                        {
                            return None;
                        }
                        let quiet = insp
                            .transcript_mtime_ms
                            .map(|m| (now_ms - m).max(0))
                            .unwrap_or(0);
                        // Recompute if file was still inside the 3s streaming window when cached.
                        if insp.main_turn_busy && quiet >= STREAMING_WRITE_WINDOW_MS {
                            return None;
                        }
                        insp.transcript_quiet_ms = Some(quiet);
                        Some((insp, entry.decision.clone()))
                    } else {
                        None
                    }
                });

                if let Some(hit) = cached {
                    hit
                } else {
                    let insp = match eng {
                        "claude" => inspect_claude(
                            tp,
                            native_id.as_deref(),
                            now_ms,
                            prev_bytes,
                            has_active_subtree_procs,
                        ),
                        "codex" => inspect_codex(tp, native_id.as_deref(), now_ms, prev_bytes),
                        "agy" | "omp" => inspect_agy_or_omp(eng, tp, &watch, now_ms, prev_bytes),
                        _ => EngineInspection::default(),
                    };
                    let dec = evaluate_decision_with_latch(
                        project_root.map(Path::new),
                        seat.as_deref(),
                        position.as_deref(),
                        Some(eng),
                        Some(tp),
                        native_id.as_deref(),
                        now_ms,
                    );
                    if let (Some((sz, mt)), Some(cache)) = (fp, inspection_cache)
                        && !term_key.is_empty()
                        && let Ok(mut g) = cache.lock()
                    {
                        if g.len() >= 1024 {
                            g.clear();
                        }
                        g.insert(
                            term_key.to_string(),
                            CachedInspection {
                                path: tp.to_path_buf(),
                                size: sz,
                                mtime_ns: mt,
                                subagents_mtime_ns,
                                watch_self_idle: watch.watch_self_idle,
                                ext_busy: watch.ext_busy,
                                watch_armed: watch.watch_armed,
                                inspection: insp.clone(),
                                decision: dec.clone(),
                            },
                        );
                    }
                    (insp, dec)
                }
            }
            _ => (
                EngineInspection::default(),
                evaluate_decision_with_latch(
                    project_root.map(Path::new),
                    seat.as_deref(),
                    position.as_deref(),
                    engine.as_deref(),
                    transcript_path.as_deref(),
                    native_id.as_deref(),
                    now_ms,
                ),
            ),
        };

    let running_native_subagents = engine_insp.running_native_subagents;
    let proc_bg_count = proc_info.active_bg_pids.len() as u32;
    let running_bg_commands = engine_insp
        .running_bg_commands_from_engine
        .max(proc_bg_count);
    let watch_armed = watch.watch_armed || proc_info.watch_pid_present;

    // Capability-driven watchIdleCorrection (`probe-core.mjs:479-496` + `agy` Gate #4):
    // Suppress herdr `working` ONLY when ALL gates hold:
    //   1. watch self-reports idle (live PID + fresh heartbeat) AND 0 running native subagents
    //      AND transcript is not streaming (`watch_denoise_candidate` covers Gate #1 & `agy` Gate #4)
    //   2. /proc scan succeeded AND 0 running bg commands AND 0 unattributed PIDs
    //   3. transcript is present & quiet >= DEFAULT_DONE_SETTLE_MS (missing transcript NEVER denoises)
    //   4. (`agy` only) last main record is final `source=MODEL, type=PLANNER_RESPONSE, status=DONE`
    //      without `tool_calls` (checked in `inspect_agy_or_omp` -> `watch_denoise_candidate`).
    let watch_idle_correction_enabled = engine
        .as_deref()
        .map(|e| engine_uses_watch_idle_correction(e, catalog))
        .unwrap_or(false);
    let watch_denoised = watch_idle_correction_enabled
        && herdr_sig.working
        && engine_insp.watch_denoise_candidate
        && proc_info.scan_ok
        && proc_bg_count == 0
        && running_bg_commands == 0
        && running_native_subagents == 0
        && proc_info.unattributed_pids.is_empty()
        && engine_insp.transcript_present
        && engine_insp
            .transcript_quiet_ms
            .is_some_and(|q| q >= DEFAULT_DONE_SETTLE_MS);

    // Preserve `suppressHerdrMainTurn`:
    // When transcript confirms main turn is ended AND background tasks/subagents are running,
    // `herdr working` is NOT foreground busy!
    let has_bg_work = running_native_subagents > 0 || running_bg_commands > 0;
    let suppress_herdr_main_turn = engine_insp.main_turn_idle_confirmed && has_bg_work;

    let mut reasons: Vec<String> = Vec::new();
    let main_turn_active = engine_insp.main_turn_busy
        || (herdr_sig.working && !suppress_herdr_main_turn && !watch_denoised);
    if main_turn_active {
        reasons.push("main_turn".to_string());
    }
    if running_subclis > 0 {
        reasons.push("subcli".to_string());
    }
    if running_native_subagents > 0 {
        reasons.push("native_subagent".to_string());
    }
    if running_bg_commands > 0 {
        reasons.push("bg_command".to_string());
    }

    // State priority: blocked > error > working (any reason) > degraded unknown > H4 transcript_unavailable > done/idle > unknown
    let (state, unknown_reason, last_stopped_at_ms) = if herdr_sig.blocked {
        (
            "blocked".to_string(),
            None,
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    } else if herdr_sig.error {
        (
            "error".to_string(),
            None,
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    } else if !reasons.is_empty() {
        (
            "working".to_string(),
            None,
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    } else if probe_tier == "degraded"
        && !(engine.as_deref() == Some("omp")
            && watch_armed
            && engine_insp.transcript_present
            && engine_insp.positive_idle_evidence)
    {
        (
            "unknown".to_string(),
            Some("engine_probe_degraded".to_string()),
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    } else if watch_idle_correction_enabled
        && watch.watch_armed
        && !engine_insp.transcript_present
    {
        // H4 (`probe-core.mjs:581-588`): missing/unreadable transcript must NEVER be treated as quiet.
        (
            "unknown".to_string(),
            Some("transcript_unavailable".to_string()),
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    } else if engine_insp.positive_idle_evidence || watch_denoised || herdr_sig.idle {
        let was_working = prev_record
            .map(|p| p.state == "working")
            .unwrap_or(false);
        let stopped_at = if was_working {
            Some(now_ms)
        } else {
            prev_record.and_then(|p| p.last_stopped_at_ms)
        };
        let settled = match stopped_at {
            Some(ts) => (now_ms - ts) >= DEFAULT_DONE_SETTLE_MS,
            None => engine_insp
                .transcript_quiet_ms
                .map(|q| q >= DEFAULT_DONE_SETTLE_MS)
                .unwrap_or(true),
        };
        if settled {
            ("idle".to_string(), None, stopped_at)
        } else {
            ("done".to_string(), None, stopped_at)
        }
    } else {
        (
            "unknown".to_string(),
            Some("insufficient_evidence".to_string()),
            prev_record.and_then(|p| p.last_stopped_at_ms),
        )
    };

    let state_since_ms = match prev_record {
        Some(p) if p.state == state => p.state_since_ms,
        _ => now_ms,
    };

    let rec = finalize_seat_record(SeatStateRecord {
        project_root: project_root.map(|s| s.to_string()),
        seat,
        position,
        terminal: terminal.address.clone(),
        terminal_name: terminal.name.clone(),
        engine,
        native_id,
        terminal_live: true,
        state,
        reasons,
        foreground_busy: false,
        mail_deliverable: false,
        blocked_reason: herdr_sig.blocked_reason,
        error_detail: herdr_sig.error_detail,
        unknown_reason,
        herdr_raw_state: herdr_sig.raw_state,
        herdr_record_ids: herdr_sig.record_ids,
        watch_armed,
        running_subclis,
        running_native_subagents,
        running_bg_commands,
        unattributed_pids: proc_info.unattributed_pids,
        state_since_ms,
        last_stopped_at_ms,
        updated_at_ms: now_ms,
        probe_tier,
        needs_decision: decision.needs_decision,
        decision_question: decision.decision_question,
        decision_count: decision.decision_count,
        has_transcript_evidence: engine_insp.transcript_present,
    });

    (rec, engine_insp.transcript_size.or(prev_bytes))
}

fn record_changed(prev: Option<&SeatStateRecord>, curr: &SeatStateRecord) -> bool {
    let Some(p) = prev else {
        return true;
    };
    p.state != curr.state
        || p.foreground_busy != curr.foreground_busy
        || p.mail_deliverable != curr.mail_deliverable
        || p.terminal_live != curr.terminal_live
        || p.reasons != curr.reasons
        || p.needs_decision != curr.needs_decision
        || p.decision_question != curr.decision_question
        || p.decision_count != curr.decision_count
        || p.running_subclis != curr.running_subclis
        || p.running_native_subagents != curr.running_native_subagents
        || p.running_bg_commands != curr.running_bg_commands
}

#[derive(Debug, Clone)]
struct ActiveUnknownEntry {
    entered_at_ms: i64,
    last_unknown_reason: Option<String>,
}

/// Format epoch milliseconds as RFC3339 / ISO-8601 UTC string (`YYYY-MM-DDTHH:MM:SS.sssZ`),
/// matching JS `new Date(tsMs).toISOString()` without external dependencies.
fn format_iso_utc(ts_ms: i64) -> String {
    let secs = ts_ms.div_euclid(1_000);
    let millis = ts_ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3_600;
    let minute = (sec_of_day % 3_600) / 60;
    let second = sec_of_day % 60;

    // Howard Hinnant civil_from_days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub struct SeatStateManager {
    herdr: Arc<HerdrAdapter>,
    env: Arc<HashMap<String, String>>,
    by_terminal: Arc<RwLock<HashMap<String, SeatStateRecord>>>,
    trackers: Arc<RwLock<HashMap<String, PerSeatTracker>>>,
    subcli_meta_cache: Arc<Mutex<HashMap<PathBuf, CachedSubcliMeta>>>,
    subcli_meta_reads: Arc<AtomicUsize>,
    transcript_path_cache: Arc<Mutex<HashMap<String, PathBuf>>>,
    inspection_cache: Arc<Mutex<HashMap<String, CachedInspection>>>,
    active_unknown_by_terminal: Mutex<HashMap<String, ActiveUnknownEntry>>,
    determined_terminals: Mutex<HashSet<String>>,
    unknown_log_path: Option<PathBuf>,
    baseline_ready: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    next_cursor: Arc<AtomicUsize>,
    event_tx: broadcast::Sender<SeatEventFrame>,
}

impl SeatStateManager {
    pub fn new(herdr: Arc<HerdrAdapter>) -> Arc<Self> {
        Self::with_env(herdr, crate::env_map_from_process())
    }

    pub fn with_env(herdr: Arc<HerdrAdapter>, env: HashMap<String, String>) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(512);
        let unknown_log_path = resolve_unknown_log_path(&env);
        Arc::new(Self {
            herdr,
            env: Arc::new(env),
            by_terminal: Arc::new(RwLock::new(HashMap::new())),
            trackers: Arc::new(RwLock::new(HashMap::new())),
            subcli_meta_cache: Arc::new(Mutex::new(HashMap::new())),
            subcli_meta_reads: Arc::new(AtomicUsize::new(0)),
            transcript_path_cache: Arc::new(Mutex::new(HashMap::new())),
            inspection_cache: Arc::new(Mutex::new(HashMap::new())),
            active_unknown_by_terminal: Mutex::new(HashMap::new()),
            determined_terminals: Mutex::new(HashSet::new()),
            unknown_log_path,
            baseline_ready: Arc::new(AtomicBool::new(false)),
            seq: Arc::new(AtomicU64::new(0)),
            next_cursor: Arc::new(AtomicUsize::new(0)),
            event_tx,
        })
    }

    #[cfg(test)]
    pub fn subcli_meta_read_count(&self) -> usize {
        self.subcli_meta_reads.load(Ordering::Relaxed)
    }

    pub fn spawn_background(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut herdr_rx = mgr.herdr.subscribe_events();
            let mut consecutive_more_pending: usize = 0;
            loop {
                let (any_active, more_pending) = mgr.tick_once_detailed().await;
                if more_pending {
                    // C1576: back off progressively (50ms -> 100ms -> 200ms) instead of spinning.
                    let idx = consecutive_more_pending.min(MORE_PENDING_BACKOFF_MS.len() - 1);
                    consecutive_more_pending = consecutive_more_pending.saturating_add(1);
                    tokio::time::sleep(Duration::from_millis(MORE_PENDING_BACKOFF_MS[idx])).await;
                    continue;
                }
                consecutive_more_pending = 0;
                let last_tick_done = Instant::now();
                let interval = Duration::from_millis(if any_active {
                    DEFAULT_ACTIVE_INTERVAL_MS
                } else {
                    DEFAULT_IDLE_INTERVAL_MS
                });

                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    ev = herdr_rx.recv() => {
                        if ev.is_ok() {
                            // C1576: coalesce herdr push storms (150ms) and enforce >= 300ms spacing.
                            let elapsed_ms = last_tick_done.elapsed().as_millis() as u64;
                            let wait_ms = EVENT_COALESCE_MS
                                .max(MIN_EVENT_TICK_INTERVAL_MS.saturating_sub(elapsed_ms));
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                            while herdr_rx.try_recv().is_ok() {}
                        }
                    }
                }
            }
        });
    }

    pub async fn tick_once(&self) -> bool {
        let (any_active, more_pending) = self.tick_once_detailed().await;
        any_active || more_pending
    }

    pub async fn dismiss_decision(&self, project_root: &str, seat: &str) -> bool {
        let root_trim = project_root.trim();
        let seat_trim = seat.trim();
        if root_trim.is_empty() || seat_trim.is_empty() {
            return false;
        }
        let seat_l = seat_trim.to_ascii_lowercase();
        let root_norm = root_trim.trim_end_matches('/');
        let live_match: Option<(Option<String>, Option<String>)> = {
            let guard = self.by_terminal.read().await;
            guard
                .values()
                .find(|rec| {
                    rec.seat.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref()
                        == Some(seat_l.as_str())
                        && rec
                            .project_root
                            .as_deref()
                            .map(|p| p.trim().trim_end_matches('/'))
                            == Some(root_norm)
                })
                .map(|rec| (rec.engine.clone(), rec.native_id.clone()))
        };
        let current_msgs = if let Some((Some(eng), Some(nid))) = live_match
            && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        {
            let tp = find_transcript_path(&eng, &nid, &home, &[]);
            read_transcript_messages(Some(&eng), tp.as_deref(), Some(&nid))
        } else {
            Vec::new()
        };
        let changed = dismiss_decision_latch(Path::new(root_trim), seat_trim, &current_msgs);
        if let Ok(mut g) = self.inspection_cache.lock() {
            g.clear();
        }
        let updates: Vec<(String, SeatStateRecord, String)> = {
            let guard = self.by_terminal.read().await;
            guard
                .iter()
                .filter(|(_, rec)| {
                    rec.seat.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref()
                        == Some(seat_l.as_str())
                        && rec
                            .project_root
                            .as_deref()
                            .map(|p| p.trim().trim_end_matches('/'))
                            == Some(root_norm)
                        && (rec.needs_decision || rec.decision_count > 0 || rec.decision_question.is_some())
                })
                .map(|(addr, rec)| {
                    let prev_state = rec.state.clone();
                    let mut next = rec.clone();
                    next.needs_decision = false;
                    next.decision_question = None;
                    next.decision_count = 0;
                    next.updated_at_ms = now_ms();
                    (addr.clone(), finalize_seat_record(next), prev_state)
                })
                .collect()
        };
        for (addr, next_rec, prev_state) in updates {
            self.upsert_record_with_prev(addr, next_rec, "seat.changed", Some(prev_state))
                .await;
        }
        changed
    }

    /// Execute one bounded tick (monotonic `Instant::now()` budget, B6 + `C1358` #2/#3 + `C1363` #1):
    /// - Skips exited terminals without reading files;
    /// - Scans `work/subcli/jobs/` ONCE per project per tick with finished-job mtime cache;
    /// - Caches transcript paths and unchanged-file inspections;
    /// - Starts the 200ms budget ONLY at the per-seat evaluation loop;
    /// - Returns `(any_active, more_pending)` so `spawn_background` immediately continues when
    ///   budget cut off before finishing all live terminals.
    pub async fn tick_once_detailed(&self) -> (bool, bool) {
        let now = now_ms();
        let was_baseline_ready = self.baseline_ready();
        let terminals = self.herdr.list_live_snapshot().await;
        let has_terminals = !terminals.is_empty();
        let prev_by_terminal = self.by_terminal.read().await.clone();
        let prev_trackers = self.trackers.read().await.clone();

        let env = Arc::clone(&self.env);
        let subcli_meta_cache = Arc::clone(&self.subcli_meta_cache);
        let subcli_meta_reads = Arc::clone(&self.subcli_meta_reads);
        let transcript_path_cache = Arc::clone(&self.transcript_path_cache);
        let inspection_cache = Arc::clone(&self.inspection_cache);
        let next_cursor = Arc::clone(&self.next_cursor);

        // C1576: run synchronous /proc scan, roster/subcli I/O, and per-seat evaluation
        // on the blocking pool so Tokio async worker threads stay responsive.
        let compute = tokio::task::spawn_blocking(move || {
            Self::compute_tick_blocking(
                now,
                terminals,
                prev_by_terminal,
                prev_trackers,
                &env,
                &subcli_meta_cache,
                &subcli_meta_reads,
                &transcript_path_cache,
                &inspection_cache,
                &next_cursor,
            )
        })
        .await;

        let Ok((live_addrs, evaluated, any_active, more_pending)) = compute else {
            return (false, false);
        };

        for (addr, new_rec, new_bytes, prev_rec) in evaluated {
            self.record_unknown_transition(&addr, prev_rec.as_ref(), &new_rec, was_baseline_ready);
            {
                let mut tr_map = self.trackers.write().await;
                let entry = tr_map.entry(addr.clone()).or_default();
                entry.prev_bytes = new_bytes;
            }
            if record_changed(prev_rec.as_ref(), &new_rec) {
                let prev_state = prev_rec.as_ref().map(|p| p.state.clone());
                let kind = if prev_rec.is_none() {
                    "seat.added"
                } else {
                    "seat.changed"
                };
                self.upsert_record_with_prev(addr, new_rec, kind, prev_state)
                    .await;
            } else {
                self.by_terminal.write().await.insert(addr, new_rec);
            }
        }

        // Transition ONLY genuinely disappeared or exited terminals to offline.
        let offline_updates: Vec<(String, SeatStateRecord, String)> = {
            let guard = self.by_terminal.read().await;
            guard
                .iter()
                .filter(|(addr, rec)| !live_addrs.contains(*addr) && rec.state != "offline")
                .map(|(addr, rec)| {
                    let prev_state = rec.state.clone();
                    let mut off = rec.clone();
                    off.terminal_live = false;
                    off.state = "offline".to_string();
                    off.reasons.clear();
                    off.foreground_busy = false;
                    off.mail_deliverable = false;
                    off.blocked_reason = None;
                    off.error_detail = None;
                    off.unknown_reason = None;
                    off.watch_armed = false;
                    off.running_subclis = 0;
                    off.running_native_subagents = 0;
                    off.running_bg_commands = 0;
                    off.unattributed_pids.clear();
                    off.state_since_ms = now;
                    off.updated_at_ms = now;
                    (addr.clone(), finalize_seat_record(off), prev_state)
                })
                .collect()
        };

        for (addr, off_rec, prev_state) in offline_updates {
            self.upsert_record_with_prev(addr, off_rec, "seat.offline", Some(prev_state))
                .await;
        }

        // Prune disappeared terminals from unknown-log tracking (`core/l2/seat-state.mjs:2121-2126`).
        {
            let mut active = self
                .active_unknown_by_terminal
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active.retain(|k, _| live_addrs.contains(k));
        }
        {
            let mut determined = self
                .determined_terminals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            determined.retain(|k| live_addrs.contains(k));
        }

        if self.herdr.is_snapshot_ready() || has_terminals {
            self.baseline_ready.store(true, Ordering::Release);
        }

        (any_active, more_pending)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn compute_tick_blocking(
        now: i64,
        terminals: Vec<NormalizedTerminal>,
        prev_by_terminal: HashMap<String, SeatStateRecord>,
        prev_trackers: HashMap<String, PerSeatTracker>,
        env: &HashMap<String, String>,
        subcli_meta_cache: &Mutex<HashMap<PathBuf, CachedSubcliMeta>>,
        subcli_meta_reads: &AtomicUsize,
        transcript_path_cache: &Mutex<HashMap<String, PathBuf>>,
        inspection_cache: &Mutex<HashMap<String, CachedInspection>>,
        next_cursor: &AtomicUsize,
    ) -> (
        HashSet<String>,
        Vec<(String, SeatStateRecord, Option<u64>, Option<SeatStateRecord>)>,
        bool,
        bool,
    ) {
        let project_roots: Vec<String> = list_registered_project_dirs(env)
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        let home_dir = env
            .get("HOME")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let proc_root = crate::resolver::proc_root_from_env(env);
        let proc_snapshot = scan_proc_snapshot(&proc_root);

        // Parse roster.md (members + seatEnvs) and scan subcli jobs ONCE per registered project.
        let mut rosters: HashMap<String, (Vec<RosterMember>, Vec<SeatEnvRow>)> = HashMap::new();
        let mut subcli_by_project: HashMap<String, Vec<RunningSubcliJob>> = HashMap::new();
        {
            let mut subcli_cache = subcli_meta_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for root in &project_roots {
                let root_path = Path::new(root);
                let roster_path = root_path.join("ledger").join("roster.md");
                if let Ok(text) = std::fs::read_to_string(&roster_path) {
                    let parsed = parse_roster_content(&text, "local", Some(&home_dir));
                    rosters.insert(root.clone(), (parsed.members, parsed.seat_envs));
                }
                let jobs = scan_project_subcli_jobs_cached(
                    root_path,
                    &proc_root,
                    &proc_snapshot,
                    &mut subcli_cache,
                    Some(subcli_meta_reads),
                );
                subcli_by_project.insert(root.clone(), jobs);
            }
        }

        // Partition snapshot upfront: track ALL live addresses so budget break NEVER causes false `offline`.
        let mut live_addrs: HashSet<String> = HashSet::new();
        let mut live_terminals: Vec<&NormalizedTerminal> = Vec::new();
        for term in &terminals {
            let Some(addr) = term.address.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty())
            else {
                continue;
            };
            if is_terminal_exited(term) {
                // Skip exited/finished terminals without reading any files (`C1358` #2/#3, `C1367` #1).
                continue;
            }
            live_addrs.insert(addr.to_string());
            live_terminals.push(term);
        }

        let engines_override = env
            .get("CODINGHUB_ENGINES_JSON")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let catalog = load_engine_capabilities(engines_override.as_deref());

        let mut any_active = false;
        let mut more_pending = false;
        let live_count = live_terminals.len();

        // I-512: pre-scan live terminals to detect >= 2 live terminals mapped to the
        // same `(project_root, seat)`. Force `unknown` + `mail_deliverable=false` +
        // `foreground_busy=false` with sorted terminal list `duplicate_live_terminals:<t1>,<t2>`.
        let mut dup_seat_terminals: HashMap<(String, String), Vec<String>> = HashMap::new();
        for term in &live_terminals {
            let Some(addr) = term.address.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let proj_root = term.cwd.as_deref().and_then(|cwd| {
                project_roots
                    .iter()
                    .filter(|r| path_within(cwd, r))
                    .max_by_key(|r| r.len())
                    .map(|s| s.as_str())
            });
            if let Some(root) = proj_root
                && let Some((members, _)) = rosters.get(root)
                && let MemberMatch::Matched(m) = match_member_d064(term, members)
            {
                let seat_key = m.name.trim();
                if !seat_key.is_empty() {
                    dup_seat_terminals
                        .entry((root.to_string(), seat_key.to_string()))
                        .or_default()
                        .push(addr.to_string());
                }
            }
        }
        let mut duplicate_reason_by_addr: HashMap<String, String> = HashMap::new();
        for addrs in dup_seat_terminals.values_mut() {
            if addrs.len() >= 2 {
                addrs.sort();
                addrs.dedup();
                if addrs.len() >= 2 {
                    let reason = format!("duplicate_live_terminals:{}", addrs.join(","));
                    for addr in addrs.iter() {
                        duplicate_reason_by_addr.insert(addr.clone(), reason.clone());
                    }
                }
            }
        }

        let mut evaluated: Vec<(String, SeatStateRecord, Option<u64>, Option<SeatStateRecord>)> =
            Vec::with_capacity(live_count);
        if live_count > 0 {
            let start_idx = next_cursor.load(Ordering::Relaxed) % live_count;
            // Budget applies strictly to the per-seat evaluation loop (`C1363` #1).
            let eval_start = Instant::now();
            let mut completed_cycle = true;
            for offset in 0..live_count {
                if offset > 0 && eval_start.elapsed() > Duration::from_millis(SINGLE_TICK_BUDGET_MS)
                {
                    next_cursor.store((start_idx + offset) % live_count, Ordering::Relaxed);
                    any_active = true;
                    more_pending = true;
                    completed_cycle = false;
                    break;
                }
                let term = live_terminals[(start_idx + offset) % live_count];
                let Some(addr) = term.address.clone().filter(|s| !s.is_empty()) else {
                    continue;
                };

                // Match project root via terminal cwd (longest matching root wins)
                let proj_root = term.cwd.as_deref().and_then(|cwd| {
                    project_roots
                        .iter()
                        .filter(|r| path_within(cwd, r))
                        .max_by_key(|r| r.len())
                        .map(|s| s.as_str())
                });

                let (member_match, seat_envs_slice): (MemberMatch, &[SeatEnvRow]) =
                    match proj_root.and_then(|r| rosters.get(r)) {
                        Some((members, seat_envs)) => {
                            (match_member_d064(term, members), seat_envs.as_slice())
                        }
                        None => (MemberMatch::None, &[]),
                    };

                // Look up pre-scanned subcli job count for this seat (matching seat name OR position).
                let (seat_hint_for_subcli, pos_hint_for_subcli) = match &member_match {
                    MemberMatch::Matched(m) => (
                        clean_opt(Some(m.name.as_str())),
                        clean_opt(Some(m.position.as_str())),
                    ),
                    _ => (
                        clean_opt(
                            term.labels
                                .get("codinghub.seat")
                                .or_else(|| term.labels.get("seat"))
                                .or_else(|| term.labels.get("agent_panel.seat"))
                                .and_then(|v| v.as_str()),
                        ),
                        clean_opt(
                            term.labels
                                .get("codinghub.position")
                                .or_else(|| term.labels.get("position"))
                                .and_then(|v| v.as_str()),
                        ),
                    ),
                };
                let precomputed_subclis = proj_root
                    .and_then(|r| subcli_by_project.get(r))
                    .map(|jobs| {
                        count_matching_subcli_jobs(
                            jobs,
                            seat_hint_for_subcli.as_deref(),
                            pos_hint_for_subcli.as_deref(),
                        )
                    })
                    .unwrap_or(0);

                let prev_rec = prev_by_terminal.get(&addr).cloned();
                let tracker = prev_trackers.get(&addr).cloned().unwrap_or_default();

                let (mut new_rec, new_bytes) = evaluate_terminal_state_cached(
                    term,
                    proj_root,
                    &member_match,
                    seat_envs_slice,
                    &proc_root,
                    &proc_snapshot,
                    &home_dir,
                    env,
                    &catalog,
                    prev_rec.as_ref(),
                    tracker.prev_bytes,
                    tracker.resident_baseline.as_ref(),
                    Some(precomputed_subclis),
                    Some(transcript_path_cache),
                    Some(inspection_cache),
                    now,
                );

                // I-512: duplicate live terminals for the same seat force unknown + non-deliverable.
                if let Some(dup_reason) = duplicate_reason_by_addr.get(&addr) {
                    new_rec.state = "unknown".to_string();
                    new_rec.foreground_busy = false;
                    new_rec.mail_deliverable = false;
                    new_rec.unknown_reason = Some(dup_reason.clone());
                    new_rec.reasons.clear();
                    new_rec.state_since_ms = prev_rec
                        .as_ref()
                        .filter(|p| p.state == "unknown")
                        .map(|p| p.state_since_ms)
                        .unwrap_or(now);
                    new_rec = finalize_seat_record(new_rec);
                }

                if new_rec.state == "working" || new_rec.state == "done" {
                    any_active = true;
                }
                evaluated.push((addr, new_rec, new_bytes, prev_rec));
            }
            if completed_cycle {
                next_cursor.store(0, Ordering::Relaxed);
            }
        } else {
            next_cursor.store(0, Ordering::Relaxed);
        }
        (live_addrs, evaluated, any_active, more_pending)
    }

    fn record_unknown_transition(
        &self,
        addr: &str,
        prev_rec: Option<&SeatStateRecord>,
        next_rec: &SeatStateRecord,
        was_baseline_ready: bool,
    ) {
        let ts_ms = next_rec.updated_at_ms;
        let ts = format_iso_utc(ts_ms);
        let mut active = self
            .active_unknown_by_terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut determined = self
            .determined_terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if next_rec.state != "unknown" {
            if let Some(entry) = active.remove(addr)
                && let Some(ref log_path) = self.unknown_log_path
            {
                let duration_ms = (ts_ms - entry.entered_at_ms).max(0);
                let payload = json!({
                    "event": "exit_unknown",
                    "ts": ts,
                    "projectRoot": next_rec.project_root,
                    "terminal": next_rec.terminal,
                    "seat": next_rec.seat,
                    "engine": next_rec.engine,
                    "durationMs": duration_ms,
                    "nextState": next_rec.state,
                    "lastUnknownReason": entry.last_unknown_reason,
                });
                append_unknown_log_entry(log_path, &payload);
            }
            determined.insert(addr.to_string());
        } else if was_baseline_ready && determined.contains(addr) {
            if let Some(prev) = prev_rec
                && prev.state != "unknown"
            {
                active.insert(
                    addr.to_string(),
                    ActiveUnknownEntry {
                        entered_at_ms: ts_ms,
                        last_unknown_reason: next_rec.unknown_reason.clone(),
                    },
                );
                if let Some(ref log_path) = self.unknown_log_path {
                    let payload = json!({
                        "event": "enter_unknown",
                        "ts": ts,
                        "projectRoot": next_rec.project_root,
                        "terminal": next_rec.terminal,
                        "seat": next_rec.seat,
                        "engine": next_rec.engine,
                        "prevState": prev.state,
                        "unknownReason": next_rec.unknown_reason,
                        "herdrRawState": next_rec.herdr_raw_state,
                    });
                    append_unknown_log_entry(log_path, &payload);
                }
            } else if let Some(entry) = active.get_mut(addr)
                && next_rec.unknown_reason.is_some()
            {
                entry.last_unknown_reason = next_rec.unknown_reason.clone();
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SeatEventFrame> {
        self.event_tx.subscribe()
    }

    pub fn baseline_ready(&self) -> bool {
        self.baseline_ready.load(Ordering::Acquire)
    }

    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub async fn snapshot_map(&self) -> HashMap<String, SeatStateRecord> {
        self.by_terminal.read().await.clone()
    }

    pub async fn list_states(&self, project_root_filter: Option<&str>) -> Value {
        let guard = self.by_terminal.read().await;
        let mut records: Vec<&SeatStateRecord> = guard
            .values()
            .filter(|r| match project_root_filter {
                Some(filter) if !filter.is_empty() => r.project_root.as_deref() == Some(filter),
                _ => true,
            })
            .collect();
        records.sort_by(|a, b| a.terminal.cmp(&b.terminal));
        let mut by_terminal = serde_json::Map::new();
        for r in &records {
            if let Some(term) = r.terminal.as_deref() {
                by_terminal.insert(
                    term.to_string(),
                    serde_json::to_value(r).unwrap_or(Value::Null),
                );
            }
        }
        json!({
            "baselineReady": self.baseline_ready(),
            "seq": self.current_seq(),
            "seats": records,
            "records": records,
            "byTerminal": by_terminal,
            "updatedAtMs": now_ms(),
        })
    }

    pub async fn get_state(
        &self,
        terminal: Option<&str>,
        seat: Option<&str>,
        project_root: Option<&str>,
    ) -> Option<SeatStateRecord> {
        let trimmed_term = terminal.map(str::trim).filter(|s| !s.is_empty());
        if let Some(t) = trimmed_term {
            if let Some(rec) = self.by_terminal.read().await.get(t) {
                return Some(rec.clone());
            }
            let canon = self
                .herdr
                .get_snapshot(t)
                .await
                .and_then(|term| term.address)
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty() && a != "—");
            let guard = self.by_terminal.read().await;
            if let Some(c) = canon.as_deref()
                && let Some(rec) = guard.get(c)
            {
                return Some(rec.clone());
            }
            let best = guard
                .values()
                .filter(|r| {
                    r.terminal.as_deref() == Some(t)
                        || r.terminal_name.as_deref() == Some(t)
                        || canon.as_deref().is_some_and(|c| r.terminal.as_deref() == Some(c))
                })
                .max_by_key(|r| (r.terminal_live && r.state != "offline", r.updated_at_ms));
            if let Some(rec) = best {
                return Some(rec.clone());
            }
        }
        let guard = self.by_terminal.read().await;
        if let Some(s) = seat.filter(|x| !x.is_empty()) {
            return guard
                .values()
                .find(|r| {
                    r.seat.as_deref() == Some(s)
                        && project_root
                            .filter(|p| !p.is_empty())
                            .map(|p| r.project_root.as_deref() == Some(p))
                            .unwrap_or(true)
                })
                .cloned();
        }
        None
    }

    pub async fn upsert_record(&self, key: String, record: SeatStateRecord, kind: &str) {
        let prev = self
            .by_terminal
            .read()
            .await
            .get(&key)
            .map(|r| r.state.clone());
        self.upsert_record_with_prev(key, record, kind, prev).await;
    }

    async fn upsert_record_with_prev(
        &self,
        key: String,
        record: SeatStateRecord,
        kind: &str,
        prev_state: Option<String>,
    ) {
        let record = finalize_seat_record(record);
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let curr_state = record.state.clone();
        self.by_terminal.write().await.insert(key, record.clone());
        let _ = self.event_tx.send(SeatEventFrame {
            seq,
            kind: kind.to_string(),
            prev_state,
            curr_state,
            record,
            emitted_at_ms: now_ms(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_term(addr: &str, name: &str, app: &str, status_state: &str, cwd: &str) -> NormalizedTerminal {
        NormalizedTerminal {
            address: Some(addr.to_string()),
            name: Some(name.to_string()),
            state: Some("live".to_string()),
            pid: Some(3999000),
            fg_pid: Some(3999001),
            cwd: Some(cwd.to_string()),
            status: Some(json!({ "app": app, "state": status_state })),
            status_ms: None,
            created_ms: None,
            turn: None,
            labels: serde_json::Map::new(),
            title: None,
            keep: false,
            argv: Vec::new(),
            fg_argv: Vec::new(),
            raw: json!({ "agent": app }),
        }
    }

    fn mk_member(name: &str, position: &str, engine: &str, hc_term: &str, native_id: &str) -> RosterMember {
        RosterMember {
            role: position.to_string(),
            name: name.to_string(),
            position: position.to_string(),
            engine: Some(engine.to_string()),
            hc_term: Some(hc_term.to_string()),
            native_id: Some(native_id.to_string()),
            home: None,
            space: None,
            runtime: "local".to_string(),
            status: None,
            note: String::new(),
        }
    }

    #[test]
    fn group_a_bg_sleep90_suppresses_herdr_working_and_allows_mail() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let claude_dir = tmp.path().join(".claude/projects/p");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let tr = claude_dir.join("sess-bg.jsonl");
        let lines = [
            json!({"type": "user", "message": {"role": "user", "content": "run sleep 90 in bg"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "sleep 90", "run_in_background": true}}]}}),
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}]}, "toolUseResult": {"backgroundTaskId": "bg-90"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "running in bg"}], "stop_reason": "end_turn"}}),
        ];
        std::fs::write(
            &tr,
            lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        let term = mk_term("t1", "worker", "claude-code", "working", proj.to_str().unwrap());
        let mem = mk_member("worker", "supervisor", "claude", "t1", "sess-bg");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert_eq!(rec.state, "working");
        assert!(!rec.foreground_busy, "suppressHerdrMainTurn must keep foregroundBusy=false");
        assert!(rec.mail_deliverable, "background-only work must remain mailDeliverable=true");
        assert_eq!(rec.reasons, vec!["bg_command"]);
    }

    #[test]
    fn errata12_unknown_live_terminal_keeps_mail_deliverable_true() {
        let tmp = tempfile::tempdir().unwrap();
        let term = mk_term("t2", "piseat", "pi", "idle", tmp.path().to_str().unwrap());
        let mem = mk_member("piseat", "supervisor", "pi", "t2", "sess-pi");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            tmp.path().to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert_eq!(rec.state, "unknown");
        assert_eq!(rec.unknown_reason.as_deref(), Some("engine_probe_degraded"));
        assert!(rec.mail_deliverable, "Errata 12: live unknown seat MUST be mailDeliverable=true");
    }

    #[test]
    fn d133_sets_needs_decision_on_leader_only_and_ignores_mail_notification() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude/projects/p");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let tr = claude_dir.join("sess-lead.jsonl");
        let lines = [
            json!({"type": "user", "message": {"role": "user", "content": "规划方案"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "已完成。\n【需要决策】采用 A 还是 B？"}], "stop_reason": "end_turn"}}),
            json!({"type": "user", "message": {"role": "user", "content": "[邮局] 新邮件通知"}}),
        ];
        std::fs::write(
            &tr,
            lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        std::fs::create_dir_all(tmp.path().join("work/runtime")).unwrap();
        std::fs::write(
            tmp.path().join("work/runtime/decision-latch.json"),
            r#"{"v":1,"seats":{"leader":{"seeded":true,"open":[],"processedKeys":[]}}}"#,
        )
        .unwrap();
        let term = mk_term("t3", "leader", "claude-code", "idle", tmp.path().to_str().unwrap());
        let mem = mk_member("leader", "leader", "claude", "t3", "sess-lead");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            tmp.path().to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert!(rec.needs_decision);
        assert_eq!(rec.decision_question.as_deref(), Some("采用 A 还是 B？"));
    }

    #[tokio::test]
    async fn scale_320_terminals_skips_exited_and_never_false_offlines_live_seats() {
        let tmp = tempfile::tempdir().unwrap();
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        let mut snap = Vec::with_capacity(320);
        for i in 0..300 {
            let dead_state = if i % 2 == 0 { "finished" } else { "exited" };
            snap.push(json!({
                "address": format!("t-dead-{i}"),
                "name": format!("dead-{i}"),
                "state": dead_state,
                "status": { "state": dead_state, "app": "claude" }
            }));
        }
        for i in 0..20 {
            snap.push(json!({
                "address": format!("t-live-{i}"),
                "name": format!("seat-{i}"),
                "state": "live",
                "status": { "state": "idle", "app": "claude" }
            }));
        }
        herdr.set_snapshot_for_test(snap).await;

        let mut env = HashMap::new();
        env.insert("HOME".to_string(), tmp.path().to_string_lossy().into_owned());
        env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            "/nonexistent-proc".to_string(),
        );
        let mgr = SeatStateManager::with_env(Arc::clone(&herdr), env);
        mgr.tick_once().await;

        let list = mgr.list_states(None).await;
        let seats = list["seats"].as_array().unwrap();
        assert_eq!(seats.len(), 20, "all 20 live seats must appear; 300 exited must be skipped");
        for s in seats {
            assert_ne!(s["state"], json!("offline"), "live seat must never be marked offline");
            assert_eq!(s["terminalLive"], json!(true));
        }
    }

    #[test]
    fn secondary_account_and_agy_cli_brain_transcript_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let sec_home = tmp.path().join("secondary-claude");
        let claude_proj = sec_home.join("projects/p1");
        std::fs::create_dir_all(&claude_proj).unwrap();
        let tr = claude_proj.join("sid-sec.jsonl");
        std::fs::write(
            &tr,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"stop_reason\":\"end_turn\"}}\n",
        )
        .unwrap();

        let mut term = mk_term("t-sec", "sup2", "claude-code", "idle", tmp.path().to_str().unwrap());
        term.labels.insert(
            "agent_panel.account_home".to_string(),
            json!(sec_home.to_string_lossy()),
        );
        let mem = mk_member("supervisor2", "supervisor", "claude", "t-sec", "sid-sec");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            tmp.path().to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert_eq!(rec.state, "idle", "secondary account transcript must resolve to idle");
        assert!(rec.mail_deliverable);

        // agy `.gemini/antigravity-cli/brain/<nid>/.system_generated/logs/transcript_full.jsonl`
        let agy_home = tmp.path().join("agy-acct");
        let agy_log_dir = agy_home.join(".gemini/antigravity-cli/brain/agy-sid/.system_generated/logs");
        std::fs::create_dir_all(&agy_log_dir).unwrap();
        let agy_tr = agy_log_dir.join("transcript_full.jsonl");
        std::fs::write(&agy_tr, "{\"type\":\"assistant\",\"text\":\"ok\"}\n").unwrap();
        let found = find_transcript_path("agy", "agy-sid", tmp.path(), &[agy_home]);
        assert_eq!(found.as_deref(), Some(agy_tr.as_path()));
    }

    #[test]
    fn match_member_d064_does_not_guess_by_terminal_name() {
        let term = mk_term("t99", "leader", "claude-code", "idle", "/tmp");
        let members = vec![mk_member("leader", "leader", "claude", "t1", "sid-1")];
        // Priority 4 was removed per Errata 12 / C1358 #6: terminal.name alone must NOT match.
        assert!(matches!(match_member_d064(&term, &members), MemberMatch::None));
        // Priority 1 hcTerm == terminal.name still matches when roster records terminal name as hcTerm.
        let members_by_name = vec![mk_member("leader", "leader", "claude", "leader", "sid-1")];
        assert!(matches!(
            match_member_d064(&term, &members_by_name),
            MemberMatch::Matched(_)
        ));
    }

    #[tokio::test]
    async fn perf_310_terminals_12_live_300_subcli_jobs_reads_meta_once_per_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        let jobs_dir = proj.join("work/subcli/jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        // Write roster with 12 seats
        let mut roster = String::from(
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n",
        );
        for i in 0..12 {
            roster.push_str(&format!(
                "| seat{i} | dev | claude | live-{i} | — | local | 在线 | — |\n"
            ));
        }
        std::fs::write(proj.join("ledger/roster.md"), roster).unwrap();

        // Create 300 subcli job dirs: 298 finished, 2 running (for seat0 and seat1 using real `parentName`)
        for j in 0..300 {
            let jd = jobs_dir.join(format!("job-{j:03}"));
            std::fs::create_dir_all(&jd).unwrap();
            let (status, parent_name) = if j == 0 {
                ("running", "seat0")
            } else if j == 1 {
                ("running", "seat1")
            } else {
                ("completed", "seat2")
            };
            std::fs::write(
                jd.join("meta.json"),
                format!("{{\"status\":\"{status}\",\"parentName\":\"{parent_name}\"}}\n"),
            )
            .unwrap();
        }

        let reg_file = tmp.path().join("projects.json");
        std::fs::write(
            &reg_file,
            json!({"version": 2, "projects": [{"dir": proj.to_string_lossy()}]}).to_string(),
        )
        .unwrap();

        // Build 310 terminals: 298 finished (real herdr-core subcli state) + 12 live
        let mut raw_terms = Vec::with_capacity(310);
        for i in 0..298 {
            raw_terms.push(json!({
                "address": format!("dead-{i}"),
                "name": format!("dead-{i}"),
                "state": "finished",
                "cwd": proj.to_string_lossy(),
                "status": {"state": "finished"}
            }));
        }
        for i in 0..12 {
            raw_terms.push(json!({
                "address": format!("live-{i}"),
                "name": format!("live-{i}"),
                "state": "live",
                "cwd": proj.to_string_lossy(),
                "status": {"state": "idle", "app": "claude-code"}
            }));
        }

        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        herdr.set_snapshot_for_test(raw_terms).await;
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            reg_file.to_string_lossy().into_owned(),
        );
        env.insert("CODINGHUB_PROC_ROOT".to_string(), "/nonexistent-proc".to_string());
        env.insert("HOME".to_string(), tmp.path().to_string_lossy().into_owned());

        let mgr = SeatStateManager::with_env(herdr, env);

        // Tick 1: all 12 live terminals updated in a single tick, and each of the 300 meta.json read ONCE (not 12 * 300 = 3600).
        let (_, more_pending) = mgr.tick_once_detailed().await;
        assert!(!more_pending, "all 12 live terminals should finish in 1 tick");
        assert_eq!(
            mgr.subcli_meta_read_count(),
            300,
            "each meta.json must be read exactly once per project per tick"
        );
        for i in 0..12 {
            let rec = mgr
                .get_state(Some(&format!("live-{i}")), None, None)
                .await
                .expect("live seat must be updated");
            assert!(rec.terminal_live);
            if i < 2 {
                assert_eq!(rec.running_subclis, 1);
                assert_eq!(rec.state, "working");
            } else {
                assert_eq!(rec.running_subclis, 0);
                assert_eq!(rec.state, "idle");
            }
        }

        // Tick 2: finished 298 jobs are cached by (mtime, size), only the 2 running jobs are re-read!
        mgr.tick_once_detailed().await;
        assert_eq!(
            mgr.subcli_meta_read_count(),
            302,
            "finished jobs must not be re-read on tick 2"
        );
    }

    #[test]
    fn sanitize_redacts_fake_tokens_in_error_blocked_unknown_decision_and_events() {
        let mut err_rec = SeatStateRecord {
            project_root: Some("/tmp/proj".to_string()),
            seat: Some("leader".to_string()),
            position: Some("leader".to_string()),
            terminal: Some("t1".to_string()),
            terminal_name: Some("leader".to_string()),
            engine: Some("claude".to_string()),
            native_id: Some("nid-1".to_string()),
            terminal_live: true,
            state: "error".to_string(),
            reasons: Vec::new(),
            foreground_busy: false,
            mail_deliverable: true,
            blocked_reason: None,
            error_detail: Some(
                "HTTP 401 Bearer eyJhbGciOi.fake.token api_key=FAKEKEY123456 sk-fake0000001111 https://user:secretpass@example.com/api"
                    .to_string(),
            ),
            unknown_reason: None,
            herdr_raw_state: Some("error".to_string()),
            herdr_record_ids: Vec::new(),
            watch_armed: false,
            running_subclis: 0,
            running_native_subagents: 0,
            running_bg_commands: 0,
            unattributed_pids: Vec::new(),
            state_since_ms: 1,
            last_stopped_at_ms: None,
            updated_at_ms: 1,
            probe_tier: "certified".to_string(),
            needs_decision: true,
            decision_count: 1,
            decision_question: Some("Use ghp_FakeToken1234567890 or alice@example.com?".to_string()),
            has_transcript_evidence: false,
        };
        err_rec = finalize_seat_record(err_rec);
        let detail = err_rec.error_detail.unwrap();
        assert!(!detail.contains("eyJhbGciOi"));
        assert!(!detail.contains("FAKEKEY123456"));
        assert!(!detail.contains("sk-fake0000001111"));
        assert!(!detail.contains("secretpass"));
        assert!(detail.contains("[REDACTED]"));
        let dq = err_rec.decision_question.unwrap();
        assert!(!dq.contains("ghp_FakeToken1234567890"));
        assert!(!dq.contains("alice@example.com"));
        assert!(dq.contains("[REDACTED]"));
    }

    #[test]
    fn unknown_log_writes_with_rotation_and_never_touches_real_dir_in_test_mode() {
        let mut test_env = HashMap::new();
        test_env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        assert!(
            resolve_unknown_log_path(&test_env).is_none(),
            "test mode without explicit state dir must NOT resolve to real home dir"
        );

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        test_env.insert(
            "CODINGHUB_STATE_DIR".to_string(),
            state_dir.to_string_lossy().into_owned(),
        );
        let log_path = resolve_unknown_log_path(&test_env).expect("explicit state dir resolves");
        append_unknown_log_entry(&log_path, &json!({"terminal": "t1", "unknownReason": "test"}));
        assert!(log_path.is_file());
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("\"unknownReason\":\"test\""));
    }

    #[tokio::test]
    async fn finished_terminal_is_offline_skipped_and_never_logged_as_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");

        // 1) Direct evaluation of a `finished` terminal -> offline & mailDeliverable=false
        let mut fin_term = mk_term("t-fin", "subcli-1", "claude-code", "finished", tmp.path().to_str().unwrap());
        fin_term.state = Some("finished".to_string());
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &fin_term,
            tmp.path().to_str(),
            &MemberMatch::None,
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert_eq!(rec.state, "offline");
        assert!(!rec.terminal_live);
        assert!(!rec.mail_deliverable);

        // 2) SeatStateManager skips `finished` terminals cleanly and writes 0 lines to seat-unknown.log
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        let mut snap = Vec::new();
        for i in 0..50 {
            snap.push(json!({
                "address": format!("subcli-fin-{i}"),
                "name": format!("subcli-fin-{i}"),
                "state": "finished",
                "cwd": tmp.path().to_string_lossy(),
            }));
        }
        herdr.set_snapshot_for_test(snap).await;

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_STATE_DIR".to_string(),
            state_dir.to_string_lossy().into_owned(),
        );
        env.insert("CODINGHUB_PROC_ROOT".to_string(), "/nonexistent-proc".to_string());
        env.insert("HOME".to_string(), tmp.path().to_string_lossy().into_owned());

        let mgr = SeatStateManager::with_env(herdr, env);
        mgr.tick_once_detailed().await;

        let list = mgr.list_states(None).await;
        assert_eq!(list["seats"].as_array().unwrap().len(), 0);
        assert!(
            !state_dir.join("seat-unknown.log").exists(),
            "finished terminals must NEVER write to seat-unknown.log"
        );
    }

    #[test]
    fn subcli_matches_parent_name_position_only_running_and_checks_pid_liveness() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let jobs_dir = proj.join("work/subcli/jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        // Build a ProcSnapshot containing only PID 424242 as alive
        let mut proc_snap = proc_scan::ProcSnapshot::default();
        proc_snap.procs.insert(
            424242,
            proc_scan::ProcEntry {
                pid: 424242,
                ppid: 1,
                comm: "node".to_string(),
                state: 'S',
                start_time_ticks: Some(100),
                age_ms: Some(5000),
            },
        );

        let write_job = |name: &str, body: Value| {
            let d = jobs_dir.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("meta.json"), body.to_string()).unwrap();
        };

        // 1) Real `parentName` + alive `pid` -> counted for supervisor2
        write_job("j1", json!({"status": "running", "parentName": "supervisor2", "pid": 424242}));
        // 2) `parentRole` matching position + alive `runnerPid` -> counted for supervisor2 (pos=supervisor)
        write_job("j2", json!({"status": "running", "parentRole": "supervisor", "runnerPid": 424242}));
        // 3) Dead `pid` -> NOT counted even though status is "running"
        write_job("j3", json!({"status": "running", "parentName": "supervisor2", "pid": 999999}));
        // 4) Non-"running" status (`in_progress` / `active`) -> NOT counted
        write_job("j4", json!({"status": "in_progress", "parentName": "supervisor2", "pid": 424242}));
        write_job("j5", json!({"status": "active", "parentName": "supervisor2", "pid": 424242}));
        // 5) Job with BOTH parentName and parentRole matching same seat -> counted ONCE (no double-count)
        write_job(
            "j6",
            json!({"status": "running", "parentName": "supervisor2", "parentRole": "supervisor", "pid": 424242}),
        );

        let count = count_running_subcli_jobs(
            &proj,
            Some("supervisor2"),
            Some("supervisor"),
            Path::new("/nonexistent-proc"),
            &proc_snap,
        );
        assert_eq!(count, 3, "must count j1, j2, j6 only (not dead j3 or non-running j4/j5)");
    }

    #[test]
    fn inspection_cache_invalidates_for_time_expiring_claude_subagent() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let claude_dir = tmp.path().join(".claude/projects/p");
        let sub_dir = claude_dir.join("sess-sub/subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();

        // Main transcript is idle (`end_turn`), while subagent file has an unclosed user turn
        let tr = claude_dir.join("sess-sub.jsonl");
        std::fs::write(
            &tr,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "spawn sub"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "spawned"}], "stop_reason": "end_turn"}}),
            ),
        )
        .unwrap();
        let sub_file = sub_dir.join("agent-sub1.jsonl");
        std::fs::write(
            &sub_file,
            format!(
                "{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "subagent working"}}),
            ),
        )
        .unwrap();

        let sub_mtime_ms = std::fs::metadata(&sub_file)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;

        let term = mk_term("t-sub", "worker", "claude-code", "idle", proj.to_str().unwrap());
        let mem = mk_member("worker", "supervisor", "claude", "t-sub", "sess-sub");
        let catalog = load_engine_capabilities(None);
        let insp_cache: Mutex<HashMap<String, CachedInspection>> = Mutex::new(HashMap::new());
        let path_cache: Mutex<HashMap<String, PathBuf>> = Mutex::new(HashMap::new());

        // T0: 5 seconds after subagent file write -> subagent is active (`running_native_subagents == 1`)
        let t0 = sub_mtime_ms + 5_000;
        let (rec1, bytes1) = evaluate_terminal_state_cached(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mem.clone()),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            Some(0),
            Some(&path_cache),
            Some(&insp_cache),
            t0,
        );
        assert_eq!(rec1.running_native_subagents, 1);
        assert_eq!(rec1.state, "working");

        // T1: >10 minutes later with ZERO file changes (`prev_bytes == bytes1`) -> cache must NOT
        // reuse stale `running_native_subagents=1`; expiration drops it to 0 and state to `idle`.
        let t1 = sub_mtime_ms + inspectors::CLAUDE_SUBAGENT_STALE_IDLE_MS + 5_000;
        let (rec2, _) = evaluate_terminal_state_cached(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            tmp.path(),
            &HashMap::new(),
            &catalog,
            Some(&rec1),
            bytes1,
            None,
            Some(0),
            Some(&path_cache),
            Some(&insp_cache),
            t1,
        );
        assert_eq!(
            rec2.running_native_subagents, 0,
            "stale subagent must expire after >10 minutes even when transcript file is unchanged"
        );
        assert_eq!(
            rec2.state, "done",
            "transitioning out of working enters done settle window first"
        );
    }

    #[tokio::test]
    async fn i457_unknown_log_paired_enter_exit_and_cold_start_suppression() {
        assert_eq!(format_iso_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_utc(1_700_000_000_123), "2023-11-14T22:13:20.123Z");

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_STATE_DIR".to_string(),
            state_dir.to_string_lossy().into_owned(),
        );
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        let mgr = SeatStateManager::with_env(Arc::clone(&herdr), env);
        let log_path = state_dir.join("seat-unknown.log");

        let make_rec = |state: &str, reason: Option<&str>, ts: i64| SeatStateRecord {
            project_root: Some("/proj".to_string()),
            seat: Some("leader".to_string()),
            position: Some("leader".to_string()),
            terminal: Some("t-b1".to_string()),
            terminal_name: Some("t-b1".to_string()),
            engine: Some("claude".to_string()),
            native_id: None,
            terminal_live: true,
            state: state.to_string(),
            reasons: Vec::new(),
            foreground_busy: false,
            mail_deliverable: state == "idle",
            blocked_reason: None,
            error_detail: None,
            unknown_reason: reason.map(ToString::to_string),
            herdr_raw_state: Some("unknown".to_string()),
            herdr_record_ids: Vec::new(),
            watch_armed: false,
            running_subclis: 0,
            running_native_subagents: 0,
            running_bg_commands: 0,
            unattributed_pids: Vec::new(),
            state_since_ms: ts,
            last_stopped_at_ms: None,
            updated_at_ms: ts,
            probe_tier: "certified".to_string(),
            needs_decision: false,
            decision_question: None,
            decision_count: 0,
            has_transcript_evidence: false,
        };

        // 1) Cold-start unknown (baseline not ready) must NOT write seat-unknown.log
        let r0 = make_rec("unknown", Some("cold_start"), 1_700_000_000_000);
        mgr.record_unknown_transition("t-b1", None, &r0, false);
        assert!(!log_path.exists(), "cold-start unknown must not create log");

        // 2) First determined state (idle) establishes determined status; still no log
        let r1 = make_rec("idle", None, 1_700_000_005_000);
        mgr.record_unknown_transition("t-b1", Some(&r0), &r1, true);
        assert!(!log_path.exists(), "first transition to idle must not log");

        // 3) Runtime transition idle -> unknown writes enter_unknown (0600)
        let r2 = make_rec("unknown", Some("unattributed_terminal_pids"), 1_700_000_015_000);
        mgr.record_unknown_transition("t-b1", Some(&r1), &r2, true);
        assert!(log_path.exists(), "runtime enter_unknown must create log");
        let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "seat-unknown.log must have 0600 permissions");

        // 4) Staying in unknown updates lastUnknownReason without writing a duplicate line
        let r3 = make_rec("unknown", Some("transcript_stale_updated"), 1_700_000_018_000);
        mgr.record_unknown_transition("t-b1", Some(&r2), &r3, true);

        // 5) Runtime recovery unknown -> idle writes exit_unknown with exact durationMs = 7000
        let r4 = make_rec("idle", None, 1_700_000_022_000);
        mgr.record_unknown_transition("t-b1", Some(&r3), &r4, true);

        let lines: Vec<Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "must have exactly 1 enter_unknown and 1 exit_unknown");

        assert_eq!(lines[0]["event"], json!("enter_unknown"));
        assert_eq!(lines[0]["ts"], json!(format_iso_utc(1_700_000_015_000)));
        assert_eq!(lines[0]["projectRoot"], json!("/proj"));
        assert_eq!(lines[0]["terminal"], json!("t-b1"));
        assert_eq!(lines[0]["seat"], json!("leader"));
        assert_eq!(lines[0]["engine"], json!("claude"));
        assert_eq!(lines[0]["prevState"], json!("idle"));
        assert_eq!(lines[0]["unknownReason"], json!("unattributed_terminal_pids"));
        assert_eq!(lines[0]["herdrRawState"], json!("unknown"));

        assert_eq!(lines[1]["event"], json!("exit_unknown"));
        assert_eq!(lines[1]["ts"], json!(format_iso_utc(1_700_000_022_000)));
        assert_eq!(lines[1]["projectRoot"], json!("/proj"));
        assert_eq!(lines[1]["terminal"], json!("t-b1"));
        assert_eq!(lines[1]["seat"], json!("leader"));
        assert_eq!(lines[1]["engine"], json!("claude"));
        assert_eq!(lines[1]["durationMs"], json!(7_000));
        assert_eq!(lines[1]["nextState"], json!("idle"));
        assert_eq!(lines[1]["lastUnknownReason"], json!("transcript_stale_updated"));

        // 6) Terminal disappears on tick -> clears determined/active state
        herdr.set_snapshot_for_test(Vec::new()).await;
        let _ = mgr.tick_once().await;
        assert!(
            !mgr.determined_terminals
                .lock()
                .unwrap()
                .contains("t-b1"),
            "disappeared terminal must be cleared from determined_terminals"
        );
        assert!(
            !mgr.active_unknown_by_terminal
                .lock()
                .unwrap()
                .contains_key("t-b1"),
            "disappeared terminal must be cleared from active_unknown_by_terminal"
        );
    }

    #[test]
    fn c1382_p1_2_agy_watch_denoise_gates_and_h4_transcript_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        let watch_dir = proj.join("work/runtime/mail-watch/agy1");
        let brain_dir = home.join(".gemini/antigravity-cli/brain/conv-agy-1/.system_generated/logs");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&brain_dir).unwrap();

        let my_pid = 42000u32;
        let fake_proc = tmp.path().join("proc");
        let pid_dir = fake_proc.join(my_pid.to_string());
        std::fs::create_dir_all(&pid_dir).unwrap();
        std::fs::write(pid_dir.join("stat"), format!("{my_pid} (agy) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 0 0 0\n")).unwrap();
        std::fs::write(pid_dir.join("cmdline"), b"agy\0--watch\0").unwrap();

        let now = now_ms();
        let hb_iso = format_iso_utc(now - 2_000);
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!(
                r#"{{"pid":{my_pid},"ppid":1,"armedAt":"{hb_iso}","heartbeatAt":"{hb_iso}","cursor":709,"state":"armed"}}"#
            ),
        )
        .unwrap();

        let catalog = load_engine_capabilities(None);
        let env = HashMap::new();
        let proc_root = fake_proc.as_path();
        let proc_snap = scan_proc_snapshot(proc_root);
        let member = MemberMatch::Matched(RosterMember {
            role: "supervisor".to_string(),
            name: "agy1".to_string(),
            position: "supervisor".to_string(),
            engine: Some("agy".to_string()),
            hc_term: Some("t-agy".to_string()),
            native_id: Some("conv-agy-1".to_string()),
            home: None,
            space: None,
            runtime: "local".to_string(),
            status: None,
            note: String::new(),
        });
        let term_working = crate::herdr_adapter::normalize_terminal(&json!({
            "address": "t-agy",
            "name": "t-agy",
            "state": "live",
            "pid": my_pid,
            "cwd": proj.to_string_lossy(),
            "status": { "state": "working", "app": "agy" },
            "labels": { "codinghub.seat": "agy1" }
        }));
        let term_idle = crate::herdr_adapter::normalize_terminal(&json!({
            "address": "t-agy",
            "name": "t-agy",
            "state": "live",
            "pid": my_pid,
            "cwd": proj.to_string_lossy(),
            "status": { "state": "idle", "app": "agy" },
            "labels": { "codinghub.seat": "agy1" }
        }));

        // 1) Missing transcript + armed watch + herdr working -> NEVER denoises (stays working)
        let (r_no_tr_work, _) = evaluate_terminal_state(
            &term_working,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now,
        );
        assert_eq!(r_no_tr_work.state, "working");
        assert!(r_no_tr_work.watch_armed);

        // 2) H4: Missing transcript + armed watch + herdr idle -> unknown (transcript_unavailable)
        let (r_h4, _) = evaluate_terminal_state(
            &term_idle,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now,
        );
        assert_eq!(r_h4.state, "unknown");
        assert_eq!(r_h4.unknown_reason.as_deref(), Some("transcript_unavailable"));

        // 3) Finished agy transcript + quiet >= 10s -> denoised to idle!
        let tr_path = brain_dir.join("transcript_full.jsonl");
        std::fs::write(
            &tr_path,
            "{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}\n",
        )
        .unwrap();
        let quiet_now = now + 20_000;
        let hb_iso_quiet = format_iso_utc(quiet_now - 2_000);
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!(
                r#"{{"pid":{my_pid},"ppid":1,"armedAt":"{hb_iso_quiet}","heartbeatAt":"{hb_iso_quiet}","cursor":709,"state":"armed"}}"#
            ),
        )
        .unwrap();
        let (r_denoised, _) = evaluate_terminal_state(
            &term_working,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            quiet_now,
        );
        assert_eq!(r_denoised.state, "idle", "all 3 legacy gates + Gate #4 must denoise agy to idle");
        assert!(!r_denoised.foreground_busy);
        assert!(r_denoised.mail_deliverable);

        // 4) Transcript quiet only 5s (< 10s settle) -> stays working
        let (r_5s, _) = evaluate_terminal_state(
            &term_working,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now + 5_000,
        );
        assert_eq!(r_5s.state, "working", "quiet < DEFAULT_DONE_SETTLE_MS must not denoise");

        // 5) 30s thinking pause (last record is USER, not final MODEL) -> stays working under herdr working
        std::fs::write(
            &tr_path,
            "{\"source\":\"USER\",\"type\":\"USER_INPUT\",\"content\":\"think deeply\"}\n",
        )
        .unwrap();
        let now_30s = now + 30_000;
        let hb_30s = format_iso_utc(now_30s - 2_000);
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!(
                r#"{{"pid":{my_pid},"ppid":1,"armedAt":"{hb_30s}","heartbeatAt":"{hb_30s}","cursor":709,"state":"armed"}}"#
            ),
        )
        .unwrap();
        let (r_30s, _) = evaluate_terminal_state(
            &term_working,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now_30s,
        );
        assert_eq!(r_30s.state, "working", "Gate #4 must block false idle during 30s thinking pause");

        // 6) Same non-final record but herdr says idle -> Gate #4 MUST NOT force busy!
        let (r_herdr_idle, _) = evaluate_terminal_state(
            &term_idle,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now_30s,
        );
        assert_eq!(r_herdr_idle.state, "idle", "Gate #4 must never force busy when herdr is idle");

        // 7) Tool running (MODEL PLANNER_RESPONSE with tool_calls) -> stays working
        std::fs::write(
            &tr_path,
            "{\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"bash\"}]}\n",
        )
        .unwrap();
        let (r_tool, _) = evaluate_terminal_state(
            &term_working,
            Some(&proj.to_string_lossy()),
            &member,
            &[],
            proc_root,
            &proc_snap,
            &home,
            &env,
            &catalog,
            None,
            None,
            None,
            now_30s,
        );
        assert_eq!(r_tool.state, "working", "Gate #4 must block denoise when tool_calls present");
    }

    #[tokio::test]
    async fn c1382_p1_3_redacts_quoted_json_provider_jwt_chid_across_snapshot_event_and_unknown_log() {
        let ch_tag = format!("[{}-ID:deadbeef01234567]", "CH");
        let samples = [
            "API_KEY=\"my secret with spaces\"",
            "TOKEN='single quoted secret val'",
            "{\"api_key\": \"json secret with spaces\"}",
            "Authorization: \"Bearer tok with space\"",
            "github_pat_11AAABBBCCC222333444",
            "ghs_abc123456789xyz",
            "ghu_abc123456789xyz",
            "ghr_abc123456789xyz",
            "glpat-abc123456789xyz",
            "AIzaSyDummyKey1234567890abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-1234567890-abcdef123456",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "user_2abc123456789xyz",
            "user_secret_token_xyz",
            ch_tag.as_str(),
        ];
        for s in samples {
            let red = redact_secrets(s);
            assert!(
                red.contains("[REDACTED]"),
                "expected redaction for sample: {s} -> {red}"
            );
            assert!(!red.contains("secret"), "leaked secret in: {red}");
            assert!(!red.contains("user_2abc123456789xyz"), "leaked user_ token in: {red}");
            assert!(!red.contains("deadbeef01234567"), "leaked ch_id in: {red}");
            assert!(!red.contains("AKIAIOSFODNN7EXAMPLE"), "leaked AWS key in: {red}");
            assert!(!red.contains("eyJhbGciOiJIUzI1NiJ9"), "leaked JWT in: {red}");
        }

        // Must NOT false-positive on Chinese text, file paths, or git commit hashes
        let benign = "正在检查 /home/user/project/codinghub/crates/codinghub-core/src/seat_state/mod.rs 提交 96b35952e940417b0361361c87b117b2ecb5b57a";
        assert_eq!(redact_secrets(benign), benign);
        assert_eq!(redact_secrets("Trust this folder?"), "Trust this folder?");
        assert_eq!(redact_secrets("请确认是否信任该目录？"), "请确认是否信任该目录？");

        // Verify across snapshot, seat.event push, AND seat-unknown.log
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_STATE_DIR".to_string(),
            state_dir.to_string_lossy().into_owned(),
        );
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        let mgr = SeatStateManager::with_env(Arc::clone(&herdr), env);
        let mut rx = mgr.subscribe();

        let leaky_reason = format!(
            "failed {ch_tag} github_pat_11AAABBBCCC222333444 {{\"api_key\": \"top secret\"}}"
        );
        let rec = SeatStateRecord {
            project_root: Some("/proj".to_string()),
            seat: Some("leader".to_string()),
            position: Some("leader".to_string()),
            terminal: Some("t-sec".to_string()),
            terminal_name: Some("t-sec".to_string()),
            engine: Some("claude".to_string()),
            native_id: None,
            terminal_live: true,
            state: "unknown".to_string(),
            reasons: Vec::new(),
            foreground_busy: false,
            mail_deliverable: true,
            blocked_reason: None,
            error_detail: None,
            unknown_reason: Some(leaky_reason.clone()),
            herdr_raw_state: Some("glpat-abc123456789xyz".to_string()),
            herdr_record_ids: Vec::new(),
            watch_armed: false,
            running_subclis: 0,
            running_native_subagents: 0,
            running_bg_commands: 0,
            unattributed_pids: Vec::new(),
            state_since_ms: 1_700_000_000_000,
            last_stopped_at_ms: None,
            updated_at_ms: 1_700_000_000_000,
            probe_tier: "certified".to_string(),
            needs_decision: false,
            decision_question: None,
            decision_count: 0,
            has_transcript_evidence: false,
        };
        mgr.upsert_record("t-sec".to_string(), rec, "seat.changed").await;

        // 1) Snapshot
        let snap = mgr.get_state(Some("t-sec"), None, None).await.unwrap();
        let snap_json = serde_json::to_string(&snap).unwrap();
        assert!(!snap_json.contains("deadbeef01234567"));
        assert!(!snap_json.contains("github_pat_"));
        assert!(!snap_json.contains("top secret"));
        assert!(!snap_json.contains("glpat-"));

        // 2) seat.event push
        let frame = rx.recv().await.unwrap();
        let frame_json = serde_json::to_string(&frame).unwrap();
        assert!(!frame_json.contains("deadbeef01234567"));
        assert!(!frame_json.contains("github_pat_"));
        assert!(!frame_json.contains("top secret"));

        // 3) seat-unknown.log
        let log_path = state_dir.join("seat-unknown.log");
        append_unknown_log_entry(
            &log_path,
            &json!({
                "event": "enter_unknown",
                "unknownReason": leaky_reason,
                "herdrRawState": "AKIAIOSFODNN7EXAMPLE"
            }),
        );
        let log_text = std::fs::read_to_string(&log_path).unwrap();
        assert!(!log_text.contains("deadbeef01234567"));
        assert!(!log_text.contains("github_pat_"));
        assert!(!log_text.contains("top secret"));
        assert!(!log_text.contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[tokio::test]
    async fn i512_duplicate_live_terminals_force_unknown_non_deliverable() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# roster\n\n| 名字 | 职位 | 引擎 | hc 终端 |\n|---|---|---|---|\n| boss | leader | claude | t-dup-b |\n",
        )
        .unwrap();
        let projects_file = dir.path().join("projects.json");
        std::fs::write(
            &projects_file,
            serde_json::to_string(&json!({
                "version": 2,
                "projects": [{ "dir": proj.to_string_lossy(), "mode": "M" }]
            }))
            .unwrap(),
        )
        .unwrap();

        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({
                    "address": "t-dup-b",
                    "name": "boss",
                    "state": "live",
                    "cwd": proj.to_string_lossy(),
                    "labels": { "codinghub.seat": "boss" }
                }),
                json!({
                    "address": "t-dup-a",
                    "name": "boss",
                    "state": "live",
                    "cwd": proj.to_string_lossy(),
                    "labels": { "codinghub.seat": "boss" }
                }),
            ])
            .await;

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("CODINGHUB_PROJECTS_FILE".to_string(), projects_file.to_string_lossy().into_owned());
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());

        let mgr = SeatStateManager::with_env(herdr, env);
        mgr.tick_once().await;

        for addr in ["t-dup-a", "t-dup-b"] {
            let rec = mgr.get_state(Some(addr), None, None).await.expect("rec");
            assert_eq!(rec.state, "unknown", "{rec:?}");
            assert!(!rec.mail_deliverable, "{rec:?}");
            assert!(!rec.foreground_busy, "{rec:?}");
            assert_eq!(
                rec.unknown_reason.as_deref(),
                Some("duplicate_live_terminals:t-dup-a,t-dup-b"),
                "{rec:?}"
            );
        }
    }

    #[tokio::test]
    async fn c1587_get_state_by_name_prefers_live_over_offline_100_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |a: &str, live: bool, ts: i64| SeatStateRecord {
            terminal: Some(a.into()), terminal_name: Some("leader".into()), terminal_live: live,
            state: if live { "idle".into() } else { "offline".into() }, updated_at_ms: ts, ..Default::default()
        };
        for i in 0..100 {
            let (dead, live) = (format!("t-dead-{i}"), format!("t-live-{i}"));
            let herdr = HerdrAdapter::new(dir.path().join("h.sock"));
            herdr.set_snapshot_for_test(vec![
                json!({"address": dead, "name": "leader", "state": "finished"}),
                json!({"address": live, "name": "leader", "state": "live"}),
            ]).await;
            let mgr = SeatStateManager::with_env(herdr, HashMap::new());
            mgr.upsert_record(dead.clone(), mk(&dead, false, 100), "tick").await;
            mgr.upsert_record(live.clone(), mk(&live, true, 200), "tick").await;
            let got = mgr.get_state(Some("leader"), None, None).await.expect("live rec");
            assert_eq!((got.terminal.as_deref(), got.terminal_live), (Some(live.as_str()), true), "run {i}");
        }
        let mgr = SeatStateManager::with_env(HerdrAdapter::new(dir.path().join("h2.sock")), HashMap::new());
        mgr.upsert_record("t-old".into(), mk("t-old", false, 100), "tick").await;
        mgr.upsert_record("t-new".into(), mk("t-new", false, 300), "tick").await;
        assert_eq!(mgr.get_state(Some("leader"), None, None).await.unwrap().terminal.as_deref(), Some("t-new"));
    }

    #[test]
    fn i537_omp_watch_idle_with_stop_reason_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let watch_dir = proj.join("work/runtime/mail-watch/ompseat");
        let sessions_dir = dir.path().join(".omp/agent/sessions/proj");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let now_ms = 2_000_000_000_000i64;
        std::fs::write(watch_dir.join("watch.pid"), std::process::id().to_string()).unwrap();
        let session = sessions_dir.join("sess-omp-1.jsonl");
        std::fs::write(
            &session,
            concat!(
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let term = mk_term("t-omp-1", "ompseat", "omp", "idle", proj.to_str().unwrap());
        let mem = mk_member("ompseat", "supervisor", "omp", "t-omp-1", "sess-omp-1");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/proc"),
            &proc_scan::ProcSnapshot::default(),
            dir.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            now_ms,
        );
        // Without watch self-report idle, inspect_agy_or_omp leaves positive_idle_evidence=false;
        // with armed watch.state.json + idle.json and stopReason="stop", it must resolve to idle.
        let status_json = serde_json::json!({
            "pid": std::process::id(),
            "heartbeatAt": now_ms,
            "state": "armed",
        });
        std::fs::write(watch_dir.join("watch.state.json"), status_json.to_string()).unwrap();
        std::fs::write(watch_dir.join("idle.json"), r#"{"idle":true}"#).unwrap();
        let (rec_armed, _) = evaluate_terminal_state(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mk_member("ompseat", "supervisor", "omp", "t-omp-1", "sess-omp-1")),
            &[],
            Path::new("/proc"),
            &proc_scan::ProcSnapshot::default(),
            dir.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            now_ms,
        );
        assert_eq!(rec.state, "unknown", "without watch self-report idle, stays unknown: {rec:?}");
        assert_eq!(rec_armed.state, "idle", "expected omp watch-armed stopReason=stop to be idle: {rec_armed:?}");
        assert_eq!(rec_armed.unknown_reason, None);
    }

    #[test]
    fn i537_omp_busy_or_unarmed_never_misclassified_as_idle() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let sessions_dir = dir.path().join(".omp/agent/sessions/proj");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let session = sessions_dir.join("sess-omp-2.jsonl");
        std::fs::write(
            &session,
            r#"{"type":"message","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"text","text":"working"}]}}"#,
        )
        .unwrap();
        let term = mk_term("t-omp-2", "ompseat", "omp", "working", proj.to_str().unwrap());
        let mem = mk_member("ompseat", "supervisor", "omp", "t-omp-2", "sess-omp-2");
        let catalog = load_engine_capabilities(None);
        let (rec, _) = evaluate_terminal_state(
            &term,
            proj.to_str(),
            &MemberMatch::Matched(mem),
            &[],
            Path::new("/nonexistent-proc"),
            &proc_scan::ProcSnapshot::default(),
            dir.path(),
            &HashMap::new(),
            &catalog,
            None,
            None,
            None,
            2_000_000_000_000,
        );
        assert_ne!(rec.state, "idle", "busy/unarmed omp must never be idle: {rec:?}");
    }

    #[test]
    fn i546_bare_shell_offline_grace_and_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let (proj, pr) = (dir.path().join("proj"), dir.path().join("proc"));
        let _ = (std::fs::create_dir_all(&proj), std::fs::create_dir_all(&pr));
        std::fs::write(pr.join("uptime"), "1000.00 1000.00\n").unwrap();
        for (pid, ppid, comm, ticks, cmd) in [(4001u32, 1u32, "bash", 95500u64, "bash\0"), (4002, 1, "bash", 99000, "bash\0"), (4003, 1, "bash", 95500, "bash\0"), (4004, 4003, "sleep", 99500, "sleep\060\0")] {
            let d = pr.join(pid.to_string()); std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {ticks}\n")).unwrap();
            std::fs::write(d.join("cmdline"), cmd).unwrap();
        }
        let (snap, cat) = (proc_scan::scan_proc_snapshot(&pr), load_engine_capabilities(None));
        let eval = |pid: u32, m: MemberMatch| {
            let mut t = mk_term("t1", "sup", "claude", "idle", proj.to_str().unwrap());
            (t.pid, t.fg_pid, t.fg_argv) = (Some(pid), Some(pid), vec!["bash".into()]);
            evaluate_terminal_state(&t, proj.to_str(), &m, &[], &pr, &snap, dir.path(), &HashMap::new(), &cat, None, None, None, 1_700_000_000_000).0
        };
        let mem = mk_member("sup", "supervisor", "claude", "t1", "s1");
        let off = eval(4001, MemberMatch::Matched(mem.clone()));
        assert_eq!((off.state.as_str(), off.terminal_live, off.mail_deliverable, off.unknown_reason.as_deref()), ("offline", true, false, None));
        assert!(eval(4002, MemberMatch::Matched(mem.clone())).state != "offline" && eval(4003, MemberMatch::Matched(mem)).state != "offline" && eval(4001, MemberMatch::None).state != "offline");
    }
}
