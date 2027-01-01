//! `m1e`: 1:1 port of `scripts/mail/constants.mjs`.
//!
//! Mail subsystem constants, timing resolvers, notification ID/marker helpers,
//! and delivery audit helpers (`record_notify_trail`, `mark_letters_notified`,
//! `append_verify_log`, `append_watchdog_event`).

use crate::steps::unread_ladder::{is_letter_remind_saturated, is_letter_unread_escalated, remind_stage_plan, NotifyMarkMode};
use crate::mail::{
    append_fallback_log, append_hold_log_once as mail_append_hold_log_once, append_mail_log,
    list_queue, read_mail, transition_mail, with_channel_attempt, LogFields, TrailEntry,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/constants.mjs";

// ---------- Constants (contract 079 D2/D3/D5) ----------

pub const MAIL_PHASE_LABEL: &str = "codinghub.mail_phase";
pub const MAIL_UNTIL_LABEL: &str = "codinghub.mail_until";
pub const DELIVER_LOCK_FILENAME: &str = ".deliver.lock";
pub const DELIVER_LOCK_TTL_MS: u64 = 120_000;
pub const LOCK_RENEW_MS: u64 = 30_000;
pub const PREVIEW_MS: u64 = 10_000;
pub const STABLE_QUIET_MS: u64 = 800;
pub const STABILITY_MAX_WAIT_MS: u64 = 60_000;
pub const SEND_TIMEOUT_MS: u64 = 75_000;
pub const BATCH_MAX_LETTERS: usize = 8;
pub const BATCH_MAX_BYTES: usize = 16 * 1024;
pub const STUCK_SENDING_MS: u64 = 120_000;
pub const CLEAR_READBACK_MS: u64 = 300;
pub const CLEAR_FIRST_READBACK_MS: u64 = 80;
pub const CLEAR_ROUNDS_MAX: usize = 3;
pub const BACKSPACE_EXTRA: usize = 16;
pub const BACKSPACE_BATCH_MAX: usize = 64;
pub const BACKDOOR_STASH_MAX: usize = 2;
pub const RESTORE_READBACK_MS: u64 = 300;
pub const RESTORE_FIRST_READBACK_MS: u64 = 80;
pub const RESTORE_READBACK_INTERVAL_MS: u64 = 200;
pub const RESTORE_READBACK_WINDOW_MS: u64 = 2_000;
pub const RESTORE_IDLE_SETTLE_MS: u64 = 100;
pub const RESTORE_VERIFY_WINDOW_MS: u64 = 10 * 60_000;
pub const STASH_STATE_PENDING_VERIFY: &str = "pending_verify";
pub const STASH_DELETE_COPIED_MS: u64 = 10 * 60_000;
pub const STASH_DELETE_AGE_MS: u64 = 24 * 60 * 60_000;
pub const CLAUDE_SOCKET_ENV: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
pub const CLAUDE_SOCKET_TIMEOUT_MS: u64 = 5_000;
pub const CLAUDE_SOCKET_DISABLE_ENV: &str = "CODINGHUB_DISABLE_CLAUDE_SOCKET";
pub const CLAUDE_SOCKET_MIN_PID_ROOT: u32 = 3;
pub const HC_CIRCUIT_FAILURE_THRESHOLD: usize = 2;
pub const HC_CIRCUIT_COOLDOWN_MS: u64 = 5 * 60_000;
pub const SERVER_MAIL_HC_TIMEOUT_MS: u64 = 2_000;
pub const SERVER_MAIL_HC_WRITE_TIMEOUT_MS: u64 = 15_000;

pub const NOTIFY_REPEAT_ENV: &str = "MAIL_NOTIFY_REPEAT_MS";
pub const NOTIFY_REPEAT_MS: u64 = 10 * 60_000;
pub const IDLE_PROBE_TIMEOUT_ENV: &str = "MAIL_IDLE_PROBE_TIMEOUT_MS";
pub const IDLE_PROBE_TIMEOUT_MS: u64 = 3_000;

pub const RETRY_INTERVAL_ENV: &str = "MAIL_RETRY_INTERVAL_MS";
pub const RETRY_INTERVAL_MS: u64 = 30_000;
pub const AGENT_ABSENT_NOTIFY_ENV: &str = "MAIL_AGENT_ABSENT_NOTIFY_MS";
pub const AGENT_ABSENT_NOTIFY_MS: u64 = 5 * 60_000;
pub const STUCK_ESCALATE_ENV: &str = "MAIL_ESCALATE_MS";
pub const STUCK_ESCALATE_MS: u64 = 30 * 60_000;
pub const STUCK_UNHANDLED_ENV: &str = "MAIL_STUCK_DEAD_MS";
pub const STUCK_UNHANDLED_MS: u64 = 60 * 60_000;

pub const MAIL_STUCK_LEDGER: &str = "mail-stuck.json";
pub const MAIL_STUCK_OSC_ID: &str = "codinghub/mail-stuck";
pub const MAIL_STUCK_PID_MIN: u32 = 3;

static NOTIFY_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Returns the roster's leader role (mirrors `constants.mjs::leaderRoleFor`).
pub fn leader_role_for(root: &Path) -> Option<String> {
    let roster = codinghub_project::roster::parse_roster(root).ok()?;
    roster
        .members
        .into_iter()
        .find(|m| m.role == "leader")
        .map(|m| m.role)
}

pub fn letter_marker(id: &str) -> String {
    format!("〔信件 {id}〕")
}

pub fn notification_marker(id: &str) -> String {
    format!("〔通知 {id}〕")
}

fn parse_pos_u64(raw: Option<&str>) -> Option<u64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let n: f64 = s.parse().ok()?;
    if n.is_finite() && n > 0.0 {
        Some(n as u64)
    } else {
        None
    }
}

pub fn notify_repeat_ms(env: &BTreeMap<String, String>) -> u64 {
    parse_pos_u64(env.get(NOTIFY_REPEAT_ENV).map(String::as_str)).unwrap_or(NOTIFY_REPEAT_MS)
}

pub fn idle_probe_timeout_ms(
    env: &BTreeMap<String, String>,
    mail_spec_timeout_ms: Option<u64>,
) -> u64 {
    if let Some(n) = parse_pos_u64(env.get(IDLE_PROBE_TIMEOUT_ENV).map(String::as_str)) {
        return n;
    }
    match mail_spec_timeout_ms {
        Some(n) if n > 0 => n,
        _ => IDLE_PROBE_TIMEOUT_MS,
    }
}

pub fn retry_interval_ms(env: &BTreeMap<String, String>) -> u64 {
    parse_pos_u64(env.get(RETRY_INTERVAL_ENV).map(String::as_str)).unwrap_or(RETRY_INTERVAL_MS)
}

pub fn agent_absent_notify_ms(env: &BTreeMap<String, String>) -> u64 {
    parse_pos_u64(env.get(AGENT_ABSENT_NOTIFY_ENV).map(String::as_str)).unwrap_or(AGENT_ABSENT_NOTIFY_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StuckTimings {
    pub retry_ms: u64,
    pub escalate_ms: u64,
    pub unhandled_ms: u64,
}

pub fn stuck_timings(env: &BTreeMap<String, String>) -> StuckTimings {
    let unhandled_ms = parse_pos_u64(env.get(STUCK_UNHANDLED_ENV).map(String::as_str))
        .unwrap_or(STUCK_UNHANDLED_MS);
    let escalate_raw = parse_pos_u64(env.get(STUCK_ESCALATE_ENV).map(String::as_str))
        .unwrap_or(STUCK_ESCALATE_MS);
    StuckTimings {
        retry_ms: retry_interval_ms(env),
        escalate_ms: escalate_raw.min(unhandled_ms),
        unhandled_ms,
    }
}

pub fn pane_term(address: Option<&str>, name: Option<&str>, fallback: &str) -> String {
    for candidate in [address, name, Some(fallback)] {
        if let Some(s) = candidate
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    String::new()
}

pub fn queued_letter(root: &Path, role: &str, id: &str) -> bool {
    list_queue(root, role).into_iter().any(|l| {
        let lid = l.get("id").and_then(Value::as_str).unwrap_or("");
        let state = l.get("state").and_then(Value::as_str).unwrap_or("");
        lid == id && state != "delivered" && state != "dead"
    })
}

pub fn transition_queued(
    root: &Path,
    role: &str,
    id: &str,
    patch: Map<String, Value>,
    to_dir: Option<&str>,
) -> Option<Value> {
    if !queued_letter(root, role, id) {
        return None;
    }
    transition_mail(root, role, id, patch, to_dir).ok().flatten()
}

pub fn sanitize_reason_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(40));
    let mut prev_underscore = false;
    for ch in raw.chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_alphanumeric() || low == '_' {
            out.push(low);
            prev_underscore = low == '_';
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "error".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn next_notification_id(now_ms: Option<i64>) -> String {
    let ts = now_ms.filter(|&n| n > 0).unwrap_or_else(now_epoch_ms);
    let mut rand_bytes = [0u8; 3];
    let ok = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut rand_bytes))
        .is_ok();
    if !ok {
        let seq = NOTIFY_SEQ.fetch_add(1, Ordering::Relaxed);
        rand_bytes = [
            ((seq >> 16) & 0xff) as u8,
            ((seq >> 8) & 0xff) as u8,
            (seq & 0xff) as u8,
        ];
    }
    format!(
        "n{ts}-{:02x}{:02x}{:02x}",
        rand_bytes[0], rand_bytes[1], rand_bytes[2]
    )
}

pub fn append_watchdog_event(root: &Path, event: &str, detail: &str) -> bool {
    let file = root.join("work").join("status").join("watchdog.md");
    if let Some(parent) = file.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let cell = detail
        .replace(['\r', '\n'], " ")
        .replace('|', "｜")
        .trim()
        .to_string();
    let ts = format_utc_minute(now_epoch_ms());
    let row = format!("| {ts} | {event} | {cell} |");
    let text = fs::read_to_string(&file).unwrap_or_default();
    let header = "|---|---|---|";
    let next = if let Some(idx) = text.find(header) {
        let at = text[idx..]
            .find('\n')
            .map(|off| idx + off + 1)
            .unwrap_or(text.len());
        format!("{}{row}\n{}", &text[..at], &text[at..])
    } else {
        format!(
            "# watchdog 账本（程序独占写——agent 勿手编；human 可读）\n\n## 事件（新在上）\n| 时间 | 事件 | 明细 |\n|---|---|---|\n{row}\n"
        )
    };
    fs::write(&file, next).is_ok()
}

fn format_utc_minute(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hh = sod / 3_600;
    let mm = (sod % 3_600) / 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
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
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

#[derive(Debug, Clone, Default)]
pub struct VerifyLogEntry<'a> {
    pub term: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub path: Option<&'a str>,
    pub action: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub via: Option<&'a str>,
    pub prompt_row: Option<i64>,
    pub selected_line: Option<&'a str>,
    pub expected: Option<&'a str>,
    pub actual: Option<&'a str>,
    pub detail: Option<&'a str>,
}

pub fn append_verify_log(root: &Path, role: &str, entry: &VerifyLogEntry<'_>) -> bool {
    let safe_role: String = role
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_role = if safe_role.is_empty() {
        "unknown".to_string()
    } else {
        safe_role
    };
    let dir = root.join("work").join("runtime").join("mail-verify");
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let clip = |v: Option<&str>, n: usize| -> Value {
        match v {
            Some(s) => Value::String(s.chars().take(n).collect()),
            None => Value::Null,
        }
    };
    let record = json!({
        "t": now_epoch_ms(),
        "role": safe_role,
        "term": clip(entry.term, 80),
        "engine": clip(entry.engine, 40),
        "path": clip(entry.path, 40),
        "action": clip(entry.action, 20),
        "reason": clip(entry.reason, 120),
        "via": clip(entry.via, 40),
        "promptRow": entry.prompt_row,
        "selectedLine": clip(entry.selected_line, 240),
        "expected": clip(entry.expected, 300),
        "actual": clip(entry.actual, 300),
        "detail": clip(entry.detail, 160),
    });
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(dir.join(format!("{safe_role}.log"))) {
        Ok(mut fh) => writeln!(fh, "{record}").is_ok(),
        Err(_) => false,
    }
}

pub fn trail_for(
    root: &Path,
    role: &str,
    letter: &Value,
    channel: &str,
    ok: bool,
    reason: &str,
) -> Vec<TrailEntry> {
    let id = letter.get("id").and_then(Value::as_str).unwrap_or("");
    let cur = read_mail(root, role, id).unwrap_or_else(|| letter.clone());
    with_channel_attempt(&cur, channel, ok, reason)
}

pub fn append_hold_log_once(root: &Path, role: &str, id: &str, reason: &str, from: &str) {
    let _ = mail_append_hold_log_once(root, role, id, reason, from, None);
}

pub fn record_notify_trail(root: &Path, role: &str, letters: &[Value], channel: &str) {
    record_notify_trail_with_attempts(root, role, letters, channel, &[]);
}

/// Records any prior failed channel attempts from the same delivery round
/// followed by the winning channel into `fallbackTrail`, and appends a row to
/// `work/mail/fallback.log` when a fallback occurred (`S1-110` / `C1509` #2).
pub fn record_notify_trail_with_attempts(
    root: &Path,
    role: &str,
    letters: &[Value],
    channel: &str,
    prior_failures: &[(&str, &str)],
) {
    for l in letters {
        let Some(id) = l.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !queued_letter(root, role, id) {
            continue;
        }
        let mut cur = read_mail(root, role, id).unwrap_or_else(|| l.clone());
        let mut trail: Vec<TrailEntry> = cur
            .get("fallbackTrail")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        for &(fail_ch, fail_reason) in prior_failures {
            if fail_ch.is_empty() {
                continue;
            }
            if let Some(obj) = cur.as_object_mut() {
                obj.insert(
                    "fallbackTrail".into(),
                    serde_json::to_value(&trail).unwrap_or(Value::Array(vec![])),
                );
            }
            trail = with_channel_attempt(&cur, fail_ch, false, fail_reason);
        }
        if let Some(obj) = cur.as_object_mut() {
            obj.insert(
                "fallbackTrail".into(),
                serde_json::to_value(&trail).unwrap_or(Value::Array(vec![])),
            );
        }
        trail = with_channel_attempt(&cur, channel, true, "");
        let mut patch = Map::new();
        patch.insert(
            "fallbackTrail".into(),
            serde_json::to_value(&trail).unwrap_or(Value::Array(vec![])),
        );
        let Some(merged) = transition_queued(root, role, id, patch, None) else {
            continue;
        };
        if merged
            .get("fallbackLoggedAt")
            .and_then(Value::as_i64)
            .is_some()
        {
            continue;
        }
        let merged_trail: Vec<TrailEntry> = merged
            .get("fallbackTrail")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if merged_trail.is_empty() {
            continue;
        }
        let from = merged.get("from").and_then(Value::as_str).unwrap_or("");
        let to = merged.get("to").and_then(Value::as_str).unwrap_or(role);
        if matches!(
            append_fallback_log(root, from, to, id, &merged_trail, false),
            Ok(true)
        ) {
            let mut p2 = Map::new();
            p2.insert("fallbackLoggedAt".into(), Value::from(now_epoch_ms()));
            let _ = transition_queued(root, role, id, p2, None);
        }
    }
}

#[derive(Debug, Clone)]
pub struct MarkNotifiedOpts<'a> {
    pub notification_id: &'a str,
    pub now_ms: i64,
    pub via: &'a str,
    pub term: &'a str,
    pub engine: &'a str,
    pub queued: bool,
    pub log_reason: Option<&'a str>,
}

pub fn mark_letters_notified(
    root: &Path,
    role: &str,
    letters: &[Value],
    opts: &MarkNotifiedOpts<'_>,
) {
    mark_letters_notified_with_ladder(root, role, letters, opts, NotifyMarkMode::Default);
}

pub fn mark_letters_notified_with_ladder(
    root: &Path,
    role: &str,
    letters: &[Value],
    opts: &MarkNotifiedOpts<'_>,
    mode: NotifyMarkMode,
) {
    for l in letters {
        let Some(id) = l.get("id").and_then(Value::as_str) else { continue };
        let Some(cur) = read_mail(root, role, id) else { continue };
        if is_letter_unread_escalated(&cur) { continue; }
        let state = cur.get("state").and_then(Value::as_str).unwrap_or("");
        if !matches!(state, "queued" | "claimed" | "sending") { continue; }
        let prev_notified_at = cur.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0);
        let first_notify = prev_notified_at <= 0;
        match mode {
            NotifyMarkMode::Default => {}
            NotifyMarkMode::NewOnly if !first_notify => continue,
            NotifyMarkMode::LadderRemind(t) if first_notify || is_letter_remind_saturated(&cur, opts.now_ms, t) => continue,
            _ => {}
        }
        let first_notified_at = if first_notify {
            opts.now_ms
        } else {
            let prev_first = cur.get("firstNotifiedAt").and_then(Value::as_i64).unwrap_or(0);
            if prev_first > 0 { prev_first } else { prev_notified_at }
        };
        let prev_count = cur.get("notificationCount").and_then(Value::as_u64).unwrap_or(0);
        let prev_stage = cur.get("unreadRemindStage").and_then(Value::as_u64).unwrap_or(0);
        let remind = match mode {
            NotifyMarkMode::LadderRemind(t) => Some(remind_stage_plan(opts.now_ms, first_notified_at, prev_count.max(1), prev_stage, t)),
            _ => None,
        };
        let mut patch = Map::new();
        patch.insert("state".into(), Value::String("queued".into()));
        patch.insert("notifiedAt".into(), Value::from(opts.now_ms));
        patch.insert("firstNotifiedAt".into(), Value::from(first_notified_at));
        patch.insert("notificationId".into(), Value::String(opts.notification_id.into()));
        patch.insert("notifiedVia".into(), Value::String(opts.via.into()));
        patch.insert("notifiedTerm".into(), Value::String(opts.term.into()));
        patch.insert("notifiedEngine".into(), Value::String(opts.engine.into()));
        patch.insert("notificationCount".into(), Value::from(if first_notify { 1 } else { remind.map_or(prev_count + 1, |p| p.count) }));
        if let Some(p) = remind { patch.insert("unreadRemindStage".into(), Value::from(p.stage)); }
        patch.insert("holdReason".into(), Value::Null);
        patch.insert("holdSince".into(), Value::Null);
        patch.insert("escalatedAt".into(), Value::Null);
        patch.insert("attemptInFlight".into(), Value::Null);
        let Some(merged) = transition_queued(root, role, id, patch, None) else { continue };
        if merged.get("state").and_then(Value::as_str) != Some("queued") { continue; }
        if first_notify {
            let from = l.get("from").and_then(Value::as_str).unwrap_or("");
            let reason = if opts.queued { "queued" } else { opts.log_reason.unwrap_or(opts.notification_id) };
            let _ = append_mail_log(root, role, "notified", LogFields { from, to: role, id, reason, now: Some(opts.now_ms), extra: "" }, None);
        } else if let Some(p) = remind {
            let from = l.get("from").and_then(Value::as_str).unwrap_or("");
            let reason = format!("{}:{}:{}", p.tag, opts.via, opts.notification_id);
            let _ = append_mail_log(root, role, "reminded", LogFields { from, to: role, id, reason: &reason, now: Some(opts.now_ms), extra: "" }, None);
        }
    }
}
