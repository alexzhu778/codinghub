//! D-133 Decision Detection (`needsDecision` / `decisionQuestion` / `decisionCount`)
//! with persistent latch (`work/runtime/decision-latch.json`).
//!
//! Revised contract (`I-588` / `C1735`):
//! - ONLY evaluates seats whose `position` (lowercase) is `"leader"` or `"architect"`.
//! - `human` replies NO LONGER clear `needsDecision`.
//! - Cleared ONLY by `【决策已定】<结论>` (all), `【决策已定 #k】<结论>` (1-based index),
//!   or manual web dismiss (`decision.dismiss`), persisted in `decision-latch.json`
//!   (open <= 5, processedKeys <= 64 ring) so 256 KiB scroll-out and `rotate` preserve state.
//! - First-time seeding skips historical `【需要决策】` already followed by a real human reply.

use crate::seat_state::inspectors::read_tail_text;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const D133_TAIL_BYTES: usize = 256 * 1024;
const MAX_QUESTION_CHARS: usize = 160;
const MAX_OPEN_DECISIONS: usize = 5;
const DECISION_MARKER: &str = "【需要决策】";
const RESOLVED_PREFIX: &str = "【决策已定";

const NON_HUMAN_PREFIXES: &[&str] = &[
    "[邮局]",
    "[CH-MAIL",
    "[CodingHub]",
    "[from:",
    "[WATCHDOG",
    "[SUBCLI_DONE",
    "[SYSTEM",
    "NEWMAIL ",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecisionResult {
    pub needs_decision: bool,
    pub decision_question: Option<String>,
    pub decision_count: u32,
}

#[derive(Debug, Clone)]
pub struct TranscriptMessage {
    pub is_user: bool,
    pub text: String,
    pub completed: bool,
    pub msg_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DecisionSignal {
    Open(String),
    ResolveAll,
    ResolveIndex(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatchedDecision {
    pub key: String,
    pub question: String,
    #[serde(rename = "openedAtMs")]
    pub opened_at_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SeatDecisionLatch {
    #[serde(default)]
    pub seeded: bool,
    #[serde(default)]
    pub open: Vec<LatchedDecision>,
    #[serde(default, rename = "processedKeys")]
    pub processed_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionLatchStore {
    #[serde(default = "default_latch_version")]
    pub v: u32,
    #[serde(default)]
    pub seats: BTreeMap<String, SeatDecisionLatch>,
}

fn default_latch_version() -> u32 {
    1
}

impl Default for DecisionLatchStore {
    fn default() -> Self {
        Self {
            v: default_latch_version(),
            seats: BTreeMap::new(),
        }
    }
}

fn latch_mutex() -> &'static Mutex<()> {
    static LATCH_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
    LATCH_MUTEX.get_or_init(|| Mutex::new(()))
}

pub fn is_decision_eligible_position(position: Option<&str>) -> bool {
    matches!(
        position.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("leader") | Some("architect")
    )
}

pub fn is_real_human_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if NON_HUMAN_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return false;
    }
    if trimmed.contains("<task-notification>")
        || trimmed.contains("<local-command-caveat>")
        || trimmed.contains("<local-command-stdout>")
        || trimmed.contains("<bash-stdout>")
        || trimmed.contains("<bash-stderr>")
    {
        return false;
    }
    true
}

fn strip_code_fences(text: &str) -> String {
    let mut out = String::new();
    let mut in_fence: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(fence) = in_fence {
            if trimmed.starts_with(fence) {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some("~~~");
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn clean_question(raw: &str) -> Option<String> {
    let collapsed: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let redacted = crate::seat_state::redact_secrets(trimmed);
    let truncated: String = redacted.trim().chars().take(MAX_QUESTION_CHARS).collect();
    (!truncated.is_empty()).then_some(truncated)
}

fn is_quoted_or_code_line(line: &str) -> bool {
    line.chars()
        .next()
        .is_some_and(|c| matches!(c, '>' | '`' | '"' | '\'' | '“' | '‘' | '「' | '『'))
}

fn extract_decision_signals(text: &str) -> Vec<DecisionSignal> {
    let stripped = strip_code_fences(text);
    let lines: Vec<&str> = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(last_idx) = lines.len().checked_sub(1) else {
        return Vec::new();
    };
    let mut signals = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if is_quoted_or_code_line(line) {
            continue;
        }
        if let Some(rest) = line.strip_prefix(RESOLVED_PREFIX) {
            let trimmed = rest.trim_start();
            if trimmed.starts_with('】') {
                signals.push(DecisionSignal::ResolveAll);
                continue;
            }
            if let Some(after_hash) = trimmed.strip_prefix('#')
                && let Some((digits, _)) = after_hash.split_once('】')
                && let Ok(k) = digits.trim().parse::<usize>()
                && k >= 1
            {
                signals.push(DecisionSignal::ResolveIndex(k));
                continue;
            }
        }
        if idx == last_idx
            && let Some(rest) = line.strip_prefix(DECISION_MARKER)
            && let Some(q) = clean_question(rest)
        {
            signals.push(DecisionSignal::Open(q));
        }
    }
    signals
}

fn fnv1a_64(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &b in part.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn make_event_key(msg: &TranscriptMessage, sig_idx: usize, signal: &DecisionSignal) -> String {
    let kind = match signal {
        DecisionSignal::Open(_) => "open",
        DecisionSignal::ResolveAll => "res_all",
        DecisionSignal::ResolveIndex(_) => "res_idx",
    };
    let idx_s = sig_idx.to_string();
    let hash = fnv1a_64(&[
        msg.msg_id.as_deref().unwrap_or(""),
        kind,
        &idx_s,
        msg.text.as_str(),
    ]);
    format!("{kind}:{hash:016x}")
}

/// Core D-133 evaluator over a list of chronological messages (`human` reply no longer clears).
pub fn evaluate_decision_messages(
    position: Option<&str>,
    messages: &[TranscriptMessage],
) -> DecisionResult {
    if !is_decision_eligible_position(position) {
        return DecisionResult::default();
    }

    let mut open: Vec<String> = Vec::new();
    for msg in messages {
        if msg.is_user || !msg.completed {
            continue;
        }
        for sig in extract_decision_signals(&msg.text) {
            match sig {
                DecisionSignal::Open(q) => {
                    if open.len() >= MAX_OPEN_DECISIONS {
                        open.remove(0);
                    }
                    open.push(q);
                }
                DecisionSignal::ResolveAll => open.clear(),
                DecisionSignal::ResolveIndex(k) => {
                    if k >= 1 && k <= open.len() {
                        open.remove(k - 1);
                    }
                }
            }
        }
    }

    if open.is_empty() {
        DecisionResult::default()
    } else {
        DecisionResult {
            needs_decision: true,
            decision_count: open.len() as u32,
            decision_question: open.pop(),
        }
    }
}

fn parse_claude_messages(text: &str) -> Vec<TranscriptMessage> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ty = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let msg_id = rec
            .get("uuid")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if ty == "user" {
            if rec.get("isMeta").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let Some(content) = rec.get("message").and_then(|m| m.get("content")) else {
                continue;
            };
            let msg_text = if let Some(s) = content.as_str() {
                s.to_string()
            } else if let Some(arr) = content.as_array() {
                // Skip pure tool_result user records
                if !arr.is_empty()
                    && arr
                        .iter()
                        .all(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
                {
                    continue;
                }
                arr.iter()
                    .filter_map(|b| {
                        b.as_str().or_else(|| {
                            if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                                b.get("text").and_then(|v| v.as_str())
                            } else {
                                None
                            }
                        })
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                continue;
            };
            if !msg_text.trim().is_empty() {
                out.push(TranscriptMessage {
                    is_user: true,
                    text: msg_text,
                    completed: true,
                    msg_id: msg_id.clone(),
                });
            }
        } else if ty == "assistant" {
            let stop = rec
                .get("message")
                .and_then(|m| m.get("stop_reason"))
                .or_else(|| rec.get("stop_reason"))
                .and_then(|v| v.as_str());
            let completed = stop == Some("end_turn");
            let Some(content) = rec.get("message").and_then(|m| m.get("content")) else {
                continue;
            };
            let msg_text = if let Some(s) = content.as_str() {
                s.to_string()
            } else if let Some(arr) = content.as_array() {
                arr.iter()
                    .filter_map(|b| {
                        if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                            b.get("text").and_then(|v| v.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                continue;
            };
            if !msg_text.trim().is_empty() {
                out.push(TranscriptMessage {
                    is_user: false,
                    text: msg_text,
                    completed,
                    msg_id,
                });
            }
        }
    }
    out
}

fn parse_codex_messages(text: &str) -> Vec<TranscriptMessage> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ty = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let msg_id = rec
            .get("timestamp")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        match ty {
            "response_item" => {
                let Some(payload) = rec.get("payload") else {
                    continue;
                };
                if payload.get("type").and_then(|v| v.as_str()) != Some("message") {
                    continue;
                }
                let role = payload.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let msg_text = payload
                    .get("content")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .or_else(|| {
                        payload
                            .get("content")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                if msg_text.trim().is_empty() {
                    continue;
                }
                if role == "user" {
                    out.push(TranscriptMessage {
                        is_user: true,
                        text: msg_text,
                        completed: true,
                        msg_id: msg_id.clone(),
                    });
                } else if role == "assistant" {
                    out.push(TranscriptMessage {
                        is_user: false,
                        text: msg_text,
                        completed: true,
                        msg_id: msg_id.clone(),
                    });
                }
            }
            "event_msg" => {
                let Some(payload) = rec.get("payload") else {
                    continue;
                };
                let pty = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if pty == "user_message"
                    && let Some(msg) = payload.get("message").and_then(|v| v.as_str())
                    && !msg.trim().is_empty()
                {
                    out.push(TranscriptMessage {
                        is_user: true,
                        text: msg.to_string(),
                        completed: true,
                        msg_id: msg_id.clone(),
                    });
                } else if pty == "agent_message"
                    && let Some(msg) = payload.get("message").and_then(|v| v.as_str())
                    && !msg.trim().is_empty()
                {
                    out.push(TranscriptMessage {
                        is_user: false,
                        text: msg.to_string(),
                        completed: true,
                        msg_id,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_agy_messages(text: &str) -> Vec<TranscriptMessage> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let source = rec.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let ty = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let msg_id = rec
            .get("created_at")
            .and_then(|v| v.as_str())
            .map(|ts| {
                let step = rec.get("step_index").and_then(|v| v.as_i64()).unwrap_or(-1);
                format!("{ts}:{step}")
            });
        let content = rec
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if content.trim().is_empty() {
            continue;
        }
        if source == "USER" || ty == "USER_INPUT" {
            out.push(TranscriptMessage {
                is_user: true,
                text: content,
                completed: true,
                msg_id,
            });
        } else if source == "MODEL" && ty == "PLANNER_RESPONSE" {
            let status = rec.get("status").and_then(|v| v.as_str());
            let has_tool_calls = rec
                .get("tool_calls")
                .or_else(|| rec.get("toolCalls"))
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty());
            out.push(TranscriptMessage {
                is_user: false,
                text: content,
                completed: status == Some("DONE") && !has_tool_calls,
                msg_id,
            });
        }
    }
    out
}

fn parse_pi_omp_messages(text: &str) -> Vec<TranscriptMessage> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if rec.get("type").and_then(|v| v.as_str()) != Some("message") {
            continue;
        }
        let msg_id = rec
            .get("id")
            .or_else(|| rec.get("timestamp"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let Some(msg) = rec.get("message") else {
            continue;
        };
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                        b.get("text").and_then(|v| v.as_str())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        if content.trim().is_empty() {
            continue;
        }
        if role == "user" {
            out.push(TranscriptMessage {
                is_user: true,
                text: content,
                completed: true,
                msg_id,
            });
        } else if role == "assistant" {
            let stop = msg
                .get("stopReason")
                .or_else(|| msg.get("stop_reason"))
                .and_then(|v| v.as_str());
            let completed = stop != Some("toolUse") && stop != Some("tool_use");
            out.push(TranscriptMessage {
                is_user: false,
                text: content,
                completed,
                msg_id,
            });
        }
    }
    out
}

/// Read recent opencode messages via the shared read-only SQLite helper
/// (`codinghub_engines::sqlite_ro::open_sqlite_readonly`, never writes DB and
/// never loads the whole DB into memory — `I-513` ② + Erratum 11 + `I-538` + `C1602`).
///
/// Prefers the real `session_message` + `session_part` schema (using composite indexes
/// `session_message_session_seq_idx` and `session_part_session_message_idx`), and falls
/// back to the legacy `message` + `part` tables if `session_message` does not exist.
fn parse_opencode_messages_ro(db_path: &Path, session_id: Option<&str>) -> Vec<TranscriptMessage> {
    let Some(conn) = codinghub_engines::sqlite_ro::open_sqlite_readonly(db_path) else {
        return Vec::new();
    };
    let sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let has_v2 = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_message' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .is_ok();
    let mut rev_msgs = Vec::new();
    if has_v2 {
            let collected: Vec<(String, String, String, Option<String>)> = if let Some(s) = sid {
            let Ok(mut stmt) = conn.prepare(
                "SELECT m.id, m.type, m.data, (SELECT group_concat(json_extract(p.data, '$.text'), char(10)) FROM session_part p WHERE p.session_id = m.session_id AND p.message_id = m.id AND p.type = 'text' ORDER BY p.ordinal) FROM session_message m WHERE m.session_id = ?1 AND m.type IN ('user', 'assistant') ORDER BY m.seq DESC LIMIT 40",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = stmt.query_map([s], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            else {
                return Vec::new();
            };
            rows.flatten().collect()
        } else {
            return Vec::new();
        };
        for (mid, mtype, data, part_text) in collected {
            let Ok(parsed) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            let text = part_text
                .filter(|t| !t.trim().is_empty())
                .or_else(|| parsed.get("text").and_then(Value::as_str).map(String::from))
                .unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            if mtype == "user" {
                rev_msgs.push(TranscriptMessage {
                    is_user: true,
                    text,
                    completed: true,
                    msg_id: Some(mid),
                });
            } else if mtype == "assistant" {
                let finish = parsed.get("finish").and_then(Value::as_str);
                let completed = finish != Some("tool-calls") && finish != Some("tool_calls");
                rev_msgs.push(TranscriptMessage {
                    is_user: false,
                    text,
                    completed,
                    msg_id: Some(mid),
                });
            }
        }
        rev_msgs.reverse();
        return rev_msgs;
    }

    let collected: Vec<(String, String, Option<String>)> = if let Some(s) = sid {
        let Ok(mut stmt) = conn.prepare(
            "SELECT m.id, m.data, (SELECT group_concat(json_extract(p.data, '$.text'), '\n') FROM part p WHERE p.message_id = m.id AND json_extract(p.data, '$.type') = 'text') FROM message m WHERE m.session_id = ?1 ORDER BY m.rowid DESC LIMIT 40",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([s], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))) else {
            return Vec::new();
        };
        rows.flatten().collect()
    } else {
        let Ok(mut stmt) = conn.prepare(
            "SELECT m.id, m.data, (SELECT group_concat(json_extract(p.data, '$.text'), '\n') FROM part p WHERE p.message_id = m.id AND json_extract(p.data, '$.type') = 'text') FROM message m ORDER BY m.rowid DESC LIMIT 40",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))) else {
            return Vec::new();
        };
        rows.flatten().collect()
    };
    let mut out = Vec::new();
    for item in collected {
        let Ok(parsed) = serde_json::from_str::<Value>(&item.1) else {
            continue;
        };
        let role = parsed.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let text = item.2.unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        if role == "user" {
            rev_msgs.push(TranscriptMessage {
                is_user: true,
                text,
                completed: true,
                msg_id: Some(item.0),
            });
        } else if role == "assistant" {
            let finish = parsed.get("finish").and_then(|v| v.as_str());
            let completed = finish != Some("tool-calls") && finish != Some("tool_calls");
            rev_msgs.push(TranscriptMessage {
                is_user: false,
                text,
                completed,
                msg_id: Some(item.0),
            });
        }
    }
    rev_msgs.reverse();
    out.extend(rev_msgs);
    out
}

pub fn read_transcript_messages(
    engine: Option<&str>,
    transcript_path: Option<&Path>,
    session_id: Option<&str>,
) -> Vec<TranscriptMessage> {
    let Some(path) = transcript_path else {
        return Vec::new();
    };
    let engine_key = engine.unwrap_or("claude").trim().to_ascii_lowercase();
    if engine_key == "opencode" {
        return parse_opencode_messages_ro(path, session_id);
    }
    let Some((text, _, _)) = read_tail_text(path, D133_TAIL_BYTES) else {
        return Vec::new();
    };
    match engine_key.as_str() {
        "codex" => parse_codex_messages(&text),
        "agy" => parse_agy_messages(&text),
        "pi" | "omp" => parse_pi_omp_messages(&text),
        _ => parse_claude_messages(&text),
    }
}

/// Evaluate D-133 directly from a transcript file (or read-only `opencode.db`) on disk.
pub fn evaluate_decision_file(
    position: Option<&str>,
    engine: Option<&str>,
    transcript_path: Option<&Path>,
) -> DecisionResult {
    evaluate_decision_file_for_session(position, engine, transcript_path, None)
}

/// Evaluate D-133 with optional `session_id` scoping for multi-session DB engines (`opencode`).
pub fn evaluate_decision_file_for_session(
    position: Option<&str>,
    engine: Option<&str>,
    transcript_path: Option<&Path>,
    session_id: Option<&str>,
) -> DecisionResult {
    if !is_decision_eligible_position(position) {
        return DecisionResult::default();
    }
    let messages = read_transcript_messages(engine, transcript_path, session_id);
    evaluate_decision_messages(position, &messages)
}

fn latch_file_path(project_root: &Path) -> std::path::PathBuf {
    project_root.join("work/runtime/decision-latch.json")
}

fn load_latch_store(path: &Path) -> DecisionLatchStore {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return DecisionLatchStore::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_latch_store_atomic(path: &Path, store: &DecisionLatchStore) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(store) else {
        return;
    };
    let tmp = parent.join(format!(".decision-latch.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, format!("{json}\n")).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn apply_latch_messages(
    latch: &mut SeatDecisionLatch,
    messages: &[TranscriptMessage],
    now_ms: i64,
) -> bool {
    let mut events: Vec<(String, DecisionSignal)> = Vec::new();
    for msg in messages {
        if msg.is_user || !msg.completed {
            continue;
        }
        for (sig_idx, sig) in extract_decision_signals(&msg.text).into_iter().enumerate() {
            let key = make_event_key(msg, sig_idx, &sig);
            events.push((key, sig));
        }
    }

    let window_keys: Vec<String> = {
        let mut dedup = Vec::with_capacity(events.len());
        for (k, _) in &events {
            if !dedup.contains(k) {
                dedup.push(k.clone());
            }
        }
        dedup
    };

    if !latch.seeded {
        // C1738 Rule 3: first-time seeding NEVER lights any badge — mark all current
        // readable-window events as processed and keep open empty.
        latch.seeded = true;
        latch.processed_keys = window_keys;
        return true;
    }

    let mut dirty = false;
    for (key, sig) in events {
        if latch.processed_keys.contains(&key) {
            continue;
        }
        dirty = true;
        match sig {
            DecisionSignal::Open(question) => {
                if latch.open.len() >= MAX_OPEN_DECISIONS {
                    latch.open.remove(0);
                }
                latch.open.push(LatchedDecision {
                    key: key.clone(),
                    question,
                    opened_at_ms: now_ms,
                });
            }
            DecisionSignal::ResolveAll => latch.open.clear(),
            DecisionSignal::ResolveIndex(k) => {
                if k >= 1 && k <= latch.open.len() {
                    latch.open.remove(k - 1);
                }
            }
        }
    }

    // C1738 Rule 6: retain exactly the keys still in the readable window (no 64-entry cap).
    if latch.processed_keys != window_keys {
        latch.processed_keys = window_keys;
        dirty = true;
    }
    dirty
}

/// Evaluate D-133 with persistent per-seat latch (`work/runtime/decision-latch.json`).
pub fn evaluate_decision_with_latch(
    project_root: Option<&Path>,
    seat_name: Option<&str>,
    position: Option<&str>,
    engine: Option<&str>,
    transcript_path: Option<&Path>,
    session_id: Option<&str>,
    now_ms: i64,
) -> DecisionResult {
    if !is_decision_eligible_position(position) {
        return DecisionResult::default();
    }
    let messages = read_transcript_messages(engine, transcript_path, session_id);
    let (Some(root), Some(seat)) = (
        project_root,
        seat_name.map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return evaluate_decision_messages(position, &messages);
    };

    let _guard = latch_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let path = latch_file_path(root);
    let mut store = load_latch_store(&path);
    let seat_key = seat.to_ascii_lowercase();
    let latch = store.seats.entry(seat_key).or_default();
    let dirty = apply_latch_messages(latch, &messages, now_ms);
    let res = if latch.open.is_empty() {
        DecisionResult::default()
    } else {
        DecisionResult {
            needs_decision: true,
            decision_count: latch.open.len() as u32,
            decision_question: latch.open.last().map(|d| d.question.clone()),
        }
    };
    if dirty {
        save_latch_store_atomic(&path, &store);
    }
    res
}

/// Manually dismiss all open latched decisions for `seat_name`.
/// If the seat has not yet been seeded, seed all `current_messages` first so old items never re-light.
pub fn dismiss_decision_latch(
    project_root: &Path,
    seat_name: &str,
    current_messages: &[TranscriptMessage],
) -> bool {
    let seat_key = seat_name.trim().to_ascii_lowercase();
    if seat_key.is_empty() {
        return false;
    }
    let _guard = latch_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let path = latch_file_path(project_root);
    let mut store = load_latch_store(&path);
    let latch = store.seats.entry(seat_key).or_default();
    if !latch.seeded {
        apply_latch_messages(latch, current_messages, 0);
    }
    let changed = !latch.open.is_empty();
    latch.open.clear();
    save_latch_store_atomic(&path, &store);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(text: &str) -> TranscriptMessage {
        TranscriptMessage {
            is_user: true,
            text: text.to_string(),
            completed: true,
            msg_id: None,
        }
    }
    fn a(text: &str, completed: bool) -> TranscriptMessage {
        TranscriptMessage {
            is_user: false,
            text: text.to_string(),
            completed,
            msg_id: None,
        }
    }

    #[test]
    fn leader_and_architect_trigger_while_supervisor_and_verifier_do_not() {
        let msgs = vec![u("做这个功能"), a("方案如下。\n【需要决策】用方案A还是方案B？", true)];
        let r_leader = evaluate_decision_messages(Some("leader"), &msgs);
        assert!(r_leader.needs_decision);
        assert_eq!(r_leader.decision_question.as_deref(), Some("用方案A还是方案B？"));

        let r_arch = evaluate_decision_messages(Some("architect"), &msgs);
        assert!(r_arch.needs_decision);

        assert!(!evaluate_decision_messages(Some("supervisor"), &msgs).needs_decision);
        assert!(!evaluate_decision_messages(Some("verifier"), &msgs).needs_decision);
    }

    #[test]
    fn mail_and_human_reply_do_not_clear_decision_but_resolved_marker_does() {
        let msgs = vec![
            u("收敛需求"),
            a("已收敛。\n【需要决策】走哪条路线？", true),
            u("[邮局] 你有新邮件"),
            a("收到邮局通知，继续等主人拍板。", true),
            u("走方案A"),
        ];
        let r = evaluate_decision_messages(Some("architect"), &msgs);
        assert!(r.needs_decision, "human reply must NOT clear needs_decision");
        assert_eq!(r.decision_question.as_deref(), Some("走哪条路线？"));
        assert_eq!(r.decision_count, 1);

        let mut msgs2 = msgs;
        msgs2.push(a("已按方案A执行。\n【决策已定】走方案A", true));
        let r2 = evaluate_decision_messages(Some("architect"), &msgs2);
        assert!(!r2.needs_decision);
        assert_eq!(r2.decision_question, None);
        assert_eq!(r2.decision_count, 0);
    }

    #[test]
    fn same_reply_last_line_wins_for_decision_and_resolved() {
        let msgs_resolved_last = vec![
            u("q"),
            a("【需要决策】选A还是B？\n【决策已定】选A", true),
        ];
        let r1 = evaluate_decision_messages(Some("leader"), &msgs_resolved_last);
        assert!(!r1.needs_decision);

        let msgs_decision_last = vec![
            u("q"),
            a("【决策已定】A已定\n【需要决策】又出现新问题C？", true),
        ];
        let r2 = evaluate_decision_messages(Some("leader"), &msgs_decision_last);
        assert!(r2.needs_decision);
        assert_eq!(r2.decision_question.as_deref(), Some("又出现新问题C？"));
    }

    #[test]
    fn i588_latch_survives_256k_scrollout_rotate_dismiss_and_skips_old_history_on_first_seed() {
        let dir = tempfile::tempdir().unwrap();
        let tp = dir.path().join("leader-1.jsonl");
        // First deploy: old transcript has an old 【需要决策】 followed by human reply,
        // and NO active unanswered decision at the end.
        std::fs::write(
            &tp,
            concat!(
                r#"{"type":"user","uuid":"u1","message":{"content":"start"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a1","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【需要决策】旧问题1？"}]}}"#, "\n",
                r#"{"type":"user","uuid":"u2","message":{"content":"旧回答"}}"#, "\n",
                r#"{"type":"assistant","uuid":"a2","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"好的已执行"}]}}"#, "\n",
            ),
        ).unwrap();

        let r0 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            1000,
        );
        assert!(!r0.needs_decision, "first deploy must NOT backfill old human-answered decision");

        // Now leader asks two new decisions; human replies, still stays lit with count 2.
        let mut content = std::fs::read_to_string(&tp).unwrap();
        content.push_str(
            r#"{"type":"assistant","uuid":"a3","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【需要决策】问题一？"}]}}"#,
        );
        content.push('\n');
        content.push_str(
            r#"{"type":"assistant","uuid":"a4","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【需要决策】问题二？"}]}}"#,
        );
        content.push('\n');
        content.push_str(r#"{"type":"user","uuid":"u3","message":{"content":"知道了"}}"#);
        content.push('\n');
        std::fs::write(&tp, &content).unwrap();

        let r1 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            2000,
        );
        assert!(r1.needs_decision);
        assert_eq!(r1.decision_count, 2);
        assert_eq!(r1.decision_question.as_deref(), Some("问题二？"));

        // Scroll out of 256 KiB tail by appending >260 KiB of normal messages
        let pad = "x".repeat(4000);
        let mut padded = content;
        for i in 0..70 {
            padded.push_str(&format!(
                r#"{{"type":"assistant","uuid":"pad-{i}","message":{{"stop_reason":"end_turn","content":[{{"type":"text","text":"{pad}"}}]}}}}"#
            ));
            padded.push('\n');
        }
        std::fs::write(&tp, &padded).unwrap();
        let r2 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            3000,
        );
        assert!(r2.needs_decision, "must survive 256 KiB scroll-out");
        assert_eq!(r2.decision_count, 2);

        // Rotate to a brand new empty transcript
        let tp2 = dir.path().join("leader-2.jsonl");
        std::fs::write(&tp2, "").unwrap();
        let r3 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp2),
            None,
            4000,
        );
        assert!(r3.needs_decision, "must survive rotate");
        assert_eq!(r3.decision_count, 2);

        // Resolve #1 in new transcript -> count becomes 1, question stays 问题二？
        std::fs::write(
            &tp2,
            concat!(
                r#"{"type":"assistant","uuid":"b1","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【决策已定 #1】方案A"}]}}"#,
                "\n"
            ),
        ).unwrap();
        let r4 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp2),
            None,
            5000,
        );
        assert!(r4.needs_decision);
        assert_eq!(r4.decision_count, 1);
        assert_eq!(r4.decision_question.as_deref(), Some("问题二？"));

        // Manual dismiss -> clears and does NOT re-light on subsequent ticks
        assert!(dismiss_decision_latch(dir.path(), "leader", &[]));
        let r5 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp2),
            None,
            6000,
        );
        assert!(!r5.needs_decision);
        assert_eq!(r5.decision_count, 0);
    }

    #[test]
    fn ignores_fenced_code_and_quoted_lines() {
        let msgs1 = vec![
            u("文档"),
            a("示例：\n```\n【需要决策】代码块里的不算\n```", true),
        ];
        assert!(!evaluate_decision_messages(Some("leader"), &msgs1).needs_decision);

        let msgs2 = vec![u("文档"), a("> 【需要决策】引用行不算", true)];
        assert!(!evaluate_decision_messages(Some("leader"), &msgs2).needs_decision);
    }

    #[test]
    fn i513_supports_codex_agy_pi_omp_and_opencode_ro() {
        let dir = tempfile::tempdir().unwrap();

        let codex = dir.path().join("codex.jsonl");
        std::fs::write(
            &codex,
            concat!(
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"plan"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"【需要决策】选 A 还是 B？"}}"#, "\n",
            ),
        ).unwrap();
        let rc = evaluate_decision_file(Some("leader"), Some("codex"), Some(&codex));
        assert!(rc.needs_decision);
        assert_eq!(rc.decision_question.as_deref(), Some("选 A 还是 B？"));

        let agy = dir.path().join("agy.jsonl");
        std::fs::write(
            &agy,
            concat!(
                r#"{"source":"USER","type":"USER_INPUT","content":"go"}"#, "\n",
                r#"{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"【需要决策】继续吗？"}"#, "\n",
            ),
        ).unwrap();
        let ra = evaluate_decision_file(Some("architect"), Some("agy"), Some(&agy));
        assert!(ra.needs_decision);
        assert_eq!(ra.decision_question.as_deref(), Some("继续吗？"));

        let omp = dir.path().join("omp.jsonl");
        std::fs::write(
            &omp,
            concat!(
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"review"}]}}"#, "\n",
                r#"{"type":"message","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"【需要决策】放行否？"}]}}"#, "\n",
            ),
        ).unwrap();
        assert!(evaluate_decision_file(Some("leader"), Some("omp"), Some(&omp)).needs_decision);
        assert!(evaluate_decision_file(Some("leader"), Some("pi"), Some(&omp)).needs_decision);

        // Missing/non-sqlite opencode db degrades cleanly via sqlite_ro
        let bad_db = dir.path().join("opencode.db");
        std::fs::write(&bad_db, b"not a db").unwrap();
        assert!(!evaluate_decision_file(Some("leader"), Some("opencode"), Some(&bad_db)).needs_decision);
    }

    #[test]
    fn i538_opencode_finds_db_and_scopes_needs_decision_by_session() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("opencode.db");
        let sql = "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT);
CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT);
INSERT INTO message VALUES ('m1', 'sess-a', '{\"role\":\"assistant\",\"finish\":\"stop\"}');
INSERT INTO part VALUES ('p1', 'm1', '{\"type\":\"text\",\"text\":\"【需要决策】是否切库？\"}');
INSERT INTO message VALUES ('m2', 'sess-b', '{\"role\":\"assistant\",\"finish\":\"stop\"}');
INSERT INTO part VALUES ('p2', 'm2', '{\"type\":\"text\",\"text\":\"已处理完毕。\"}');";
        let status = std::process::Command::new("python3")
            .args([
                "-c",
                "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.commit(); c.close()",
                db_path.to_str().unwrap(),
                sql,
            ])
            .status()
            .expect("create sqlite fixture");
        assert!(status.success());

        let found = crate::seat_state::inspectors::find_transcript_path(
            "opencode",
            "sess-a",
            dir.path(),
            &[],
        );
        assert_eq!(found.as_deref(), Some(db_path.as_path()));

        let own = evaluate_decision_file_for_session(
            Some("leader"),
            Some("opencode"),
            found.as_deref(),
            Some("sess-a"),
        );
        assert!(own.needs_decision, "own session should light yellow badge: {own:?}");
        assert_eq!(own.decision_question.as_deref(), Some("是否切库？"));

        let other = evaluate_decision_file_for_session(
            Some("leader"),
            Some("opencode"),
            found.as_deref(),
            Some("sess-b"),
        );
        assert!(!other.needs_decision, "other session must NOT inherit decision marker: {other:?}");
    }

    #[test]
    fn c1602_i538_opencode_real_session_message_schema_and_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join(".local/share/opencode");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("opencode.db");
        let sql = "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message (session_id, seq);
CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));
CREATE INDEX session_part_session_message_idx ON session_part (session_id, message_id, ordinal);
INSERT INTO session_message VALUES ('m1', 'ses-real-1', 'user', 1, 100, 100, '{\"text\":\"请决策\",\"time\":100}');
INSERT INTO session_message VALUES ('m2', 'ses-real-1', 'assistant', 2, 101, 101, '{\"finish\":\"stop\",\"content\":[],\"time\":101}');
INSERT INTO session_part VALUES ('m2', 'ses-real-1', 0, 'text', NULL, 101, 101, '{\"type\":\"text\",\"text\":\"【需要决策】方案A还是B？\"}');
INSERT INTO session_message VALUES ('m3', 'ses-real-2', 'assistant', 1, 102, 102, '{\"finish\":\"stop\",\"content\":[],\"time\":102}');
INSERT INTO session_part VALUES ('m3', 'ses-real-2', 0, 'text', NULL, 102, 102, '{\"type\":\"text\",\"text\":\"已完成，无需决策。\"}');";
        let status = std::process::Command::new("python3")
            .args([
                "-c",
                "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.commit(); c.close()",
                db_path.to_str().unwrap(),
                sql,
            ])
            .status()
            .expect("create v2 sqlite fixture");
        assert!(status.success());

        let hit = evaluate_decision_file_for_session(
            Some("leader"),
            Some("opencode"),
            Some(&db_path),
            Some("ses-real-1"),
        );
        assert!(hit.needs_decision, "real v2 schema must light yellow badge: {hit:?}");
        assert_eq!(hit.decision_question.as_deref(), Some("方案A还是B？"));

        let miss = evaluate_decision_file_for_session(
            Some("leader"),
            Some("opencode"),
            Some(&db_path),
            Some("ses-real-2"),
        );
        assert!(!miss.needs_decision, "other v2 session must stay false: {miss:?}");
    }

    #[test]
    fn c1738_rule1_resolve_standalone_any_line_open_only_last_line_and_ignore_inline() {
        // Standalone 【决策已定】 followed by next-step text MUST clear open decision
        let msgs1 = vec![
            a("【需要决策】选方案？", true),
            a("【决策已定】选方案A\n下一步看这里：https://example.com", true),
        ];
        assert!(!evaluate_decision_messages(Some("leader"), &msgs1).needs_decision);

        // 【决策已定】 followed by 【需要决策】 on last line -> resolves old, opens new
        let msgs2 = vec![
            a("【需要决策】旧问题", true),
            a("【决策已定】旧结论\n【需要决策】新问题", true),
        ];
        let r2 = evaluate_decision_messages(Some("leader"), &msgs2);
        assert!(r2.needs_decision);
        assert_eq!(r2.decision_count, 1);
        assert_eq!(r2.decision_question.as_deref(), Some("新问题"));

        // Non-last-line 【需要决策】 does NOT open; inline/quoted 【决策已定】 does NOT clear
        let msgs3 = vec![
            a("【需要决策】真实问题", true),
            a("【需要决策】中间行不算\n正常结尾", true),
            a("说明：不要写 【决策已定】 在行内\n> 【决策已定】引用也不算", true),
        ];
        let r3 = evaluate_decision_messages(Some("leader"), &msgs3);
        assert!(r3.needs_decision);
        assert_eq!(r3.decision_count, 1);
        assert_eq!(r3.decision_question.as_deref(), Some("真实问题"));
    }

    #[test]
    fn c1738_rule2_and_rule3_first_seed_never_lights_and_dismiss_before_seed_never_backfills() {
        let dir = tempfile::tempdir().unwrap();
        let tp = dir.path().join("leader.jsonl");
        // Old transcript with 【需要决策】 and NO human reply at all
        std::fs::write(
            &tp,
            concat!(
                r#"{"type":"assistant","uuid":"a1","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【需要决策】陈年旧问？"}]}}"#,
                "\n"
            ),
        ).unwrap();

        // Rule 3: first-time seed without human reply still stays unlit
        let dir3 = tempfile::tempdir().unwrap();
        let r_seed = evaluate_decision_with_latch(
            Some(dir3.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            1000,
        );
        assert!(!r_seed.needs_decision, "Rule 3: first-time seed must never light");

        // Rule 2: dismiss BEFORE first seed must seed existing history first
        let msgs = read_transcript_messages(Some("claude"), Some(&tp), None);
        dismiss_decision_latch(dir.path(), "leader", &msgs);
        let r_after = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            2000,
        );
        assert!(!r_after.needs_decision, "Rule 2: dismissed unseeded seat must not re-light old history");
    }

    #[test]
    fn c1738_rule5_redacts_secrets_in_decision_question_and_latch_file() {
        let dir = tempfile::tempdir().unwrap();
        let tp = dir.path().join("leader.jsonl");
        std::fs::write(&tp, "").unwrap();
        let _ = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            1000,
        );
        std::fs::write(
            &tp,
            r#"{"type":"assistant","uuid":"a1","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"【需要决策】用 sk-fake000000111122223333 还是 Bearer eyJhbGciOi.fake.token ？"}]}}"#,
        ).unwrap();
        let r = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            2000,
        );
        assert!(r.needs_decision);
        let q = r.decision_question.as_deref().unwrap_or("");
        assert!(!q.contains("sk-fake000000111122223333"), "result must redact secret: {q}");
        assert!(!q.contains("eyJhbGciOi.fake.token"), "result must redact bearer: {q}");
        let disk = std::fs::read_to_string(dir.path().join("work/runtime/decision-latch.json")).unwrap();
        assert!(!disk.contains("sk-fake000000111122223333"), "disk latch must redact secret");
        assert!(!disk.contains("eyJhbGciOi.fake.token"), "disk latch must redact bearer");
    }

    #[test]
    fn c1738_rule6_dedup_survives_more_than_64_events_in_window() {
        let dir = tempfile::tempdir().unwrap();
        let tp = dir.path().join("leader.jsonl");
        std::fs::write(&tp, "").unwrap();
        let _ = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            1000,
        );
        let mut lines = String::new();
        for i in 0..75 {
            lines.push_str(&format!(
                r#"{{"type":"assistant","uuid":"d-{i}","message":{{"stop_reason":"end_turn","content":[{{"type":"text","text":"【需要决策】第{i}问？"}}]}}}}"#
            ));
            lines.push('\n');
            lines.push_str(&format!(
                r#"{{"type":"assistant","uuid":"r-{i}","message":{{"stop_reason":"end_turn","content":[{{"type":"text","text":"【决策已定】第{i}答"}}]}}}}"#
            ));
            lines.push('\n');
        }
        std::fs::write(&tp, &lines).unwrap();
        let r1 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            2000,
        );
        assert!(!r1.needs_decision);
        // Second poll with all 150 events still in window must NOT re-light earliest items
        let r2 = evaluate_decision_with_latch(
            Some(dir.path()),
            Some("leader"),
            Some("leader"),
            Some("claude"),
            Some(&tp),
            None,
            3000,
        );
        assert!(!r2.needs_decision, "Rule 6: >64 events in window must not re-light");
    }
}
