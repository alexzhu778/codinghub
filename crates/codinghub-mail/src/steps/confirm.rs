//! `m1e`: 1:1 port of `scripts/mail/steps/confirm.mjs`.
//!
//! Notification text composition, C1029/C1032 three-state unread notification
//! window, OSC 7501 child record formatting/writing, and the C107/C108 stuck
//! letter state machine (`escalated` -> `dead/unhandled`) with idempotent ledger.

use crate::constants::{
    append_watchdog_event, leader_role_for, notification_marker, now_epoch_ms, retry_interval_ms,
    stuck_timings, transition_queued, StuckTimings, MAIL_STUCK_LEDGER, MAIL_STUCK_OSC_ID,
    MAIL_STUCK_PID_MIN, STUCK_SENDING_MS,
};
use crate::steps::unread_ladder::{evaluate_ladder, LadderDecision};
use crate::mail::{
    append_mail_log, enqueue_mail, kick_mail, list_mail_roles, list_queue, settle_mail,
    EnqueueMailRequest, LogFields,
};
use codinghub_project::roster::{parse_roster, parse_roster_with_options, ParseRosterOptions};
use codinghub_project::rotate_overlimit::is_seat_hold_active_for_rotate_with_env;
use codinghub_project::system_prompts::{render_system_prompt, PromptLoadOptions, RenderOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/confirm.mjs";

/// C261/C266: structured urgency flag (`letter.urgent === true`).
pub fn is_urgent_letter(letter: &Value) -> bool {
    letter.get("urgent").and_then(Value::as_bool) == Some(true)
}

/// POSIX shell single-quote escaping (`'` -> `'\''`).
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// C109 / I-208 single-line notification text (no letter count, no signed body),
/// rendered through `codinghub_project::system_prompts` (`mail_notify`) so project
/// or env prompt overrides take effect. Returns `None` if `unread_count == 0`.
pub fn compose_notify_text_with_env(
    unread_count: usize,
    notification_id: &str,
    _mail_path: Option<&Path>,
    root: Option<&Path>,
    env: Option<&HashMap<String, String>>,
) -> Option<String> {
    if unread_count == 0 {
        return None;
    }
    let read_cmd = "codinghub mail read";
    let marker = notification_marker(notification_id);
    let mut vars = BTreeMap::new();
    vars.insert("read_cmd".to_string(), read_cmd.to_string());
    vars.insert("marker".to_string(), marker.clone());
    let file_path = root
        .map(|r| r.join("work").join("system-prompts.md"))
        .filter(|p| p.is_file());
    let opts = RenderOptions {
        load: PromptLoadOptions {
            env: env.cloned(),
            file_path,
        },
        ..Default::default()
    };
    let rendered = render_system_prompt("mail_notify", &vars, &opts)
        .unwrap_or_else(|_| format!("[邮局] 你有新信：{read_cmd} 读取 {marker}"));
    Some(rendered)
}

/// C109 / I-208 single-line notification text using process environment overrides.
pub fn compose_notify_text(
    unread_count: usize,
    notification_id: &str,
    mail_path: Option<&Path>,
    root: Option<&Path>,
) -> Option<String> {
    compose_notify_text_with_env(unread_count, notification_id, mail_path, root, None)
}

fn queue_mtime_ms(root: &Path, role: &str, id: &str) -> i64 {
    let path = root
        .join("work")
        .join("mail")
        .join(role)
        .join("queue")
        .join(format!("{id}.json"));
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// C111: stale `sending` + `holdReason == "send_uncertain"` past `STUCK_SENDING_MS`
/// no longer blocks the mailbox notification window.
pub fn is_stale_send_uncertain(root: &Path, role: &str, letter: &Value, now_ms: i64) -> bool {
    if letter.get("state").and_then(Value::as_str) != Some("sending") {
        return false;
    }
    if letter.get("holdReason").and_then(Value::as_str) != Some("send_uncertain") {
        return false;
    }
    let Some(id) = letter.get("id").and_then(Value::as_str) else {
        return false;
    };
    let m = queue_mtime_ms(root, role, id);
    m > 0 && now_ms - m > STUCK_SENDING_MS as i64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationLane {
    Untargeted,
    Targeted { term: String, engine: String },
}

fn matches_notification_lane(letter: &Value, lane: Option<&NotificationLane>) -> bool {
    let Some(lane) = lane else {
        return true;
    };
    let term = letter
        .get("targetTerm")
        .and_then(Value::as_str)
        .unwrap_or("");
    let engine = letter
        .get("targetEngine")
        .and_then(Value::as_str)
        .unwrap_or("");
    match lane {
        NotificationLane::Untargeted => term.is_empty() && engine.is_empty(),
        NotificationLane::Targeted {
            term: want_term,
            engine: want_engine,
        } => term == want_term && engine == want_engine,
    }
}

#[derive(Debug, Clone, Default)]
pub struct NotificationWindowOpts {
    pub idle: Option<bool>,
    pub mail_spec_remind_ms: Option<u64>,
    pub mail_spec_remind_max: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationWindowResult {
    pub open: bool,
    pub reason: Option<String>,
    pub notified_at: Option<i64>,
}

fn window_letters(
    root: &Path,
    role: &str,
    now_ms: i64,
    lane: Option<&NotificationLane>,
) -> (Vec<Value>, HashSet<String>) {
    let letters: Vec<Value> = list_queue(root, role)
        .into_iter()
        .filter(|l| matches_notification_lane(l, lane))
        .collect();
    let stale: HashSet<String> = letters
        .iter()
        .filter(|l| is_stale_send_uncertain(root, role, l, now_ms))
        .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    (letters, stale)
}

/// C1943 unread ladder window (`10m/30m/90m`), delegated to `unread_ladder`.
pub fn notification_window(
    root: &Path,
    role: &str,
    now_ms: i64,
    env: &BTreeMap<String, String>,
    lane: Option<&NotificationLane>,
    opts: &NotificationWindowOpts,
) -> NotificationWindowResult {
    let (letters, stale) = window_letters(root, role, now_ms, lane);
    match evaluate_ladder(&letters, now_ms, env, opts.idle, &stale) {
        LadderDecision::Sending => NotificationWindowResult { open: false, reason: Some("sending".into()), notified_at: None },
        LadderDecision::Open => NotificationWindowResult { open: true, reason: None, notified_at: None },
        LadderDecision::Closed { reason, notified_at } => NotificationWindowResult { open: false, reason: Some(reason.to_string()), notified_at },
    }
}

/// `true` iff probing channel `idle()` could turn a closed window into an open one.
pub fn notification_window_needs_idle(
    root: &Path,
    role: &str,
    now_ms: i64,
    env: &BTreeMap<String, String>,
    lane: Option<&NotificationLane>,
    _opts: &NotificationWindowOpts,
) -> bool {
    let (letters, stale) = window_letters(root, role, now_ms, lane);
    if matches!(evaluate_ladder(&letters, now_ms, env, None, &stale), LadderDecision::Open | LadderDecision::Sending) {
        return false;
    }
    matches!(evaluate_ladder(&letters, now_ms, env, Some(true), &stale), LadderDecision::Open)
}

// ---------- Stuck ledger & OSC 7501 child record (C107/C108) ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StuckReminderEntry {
    pub key: String,
    pub event: String,
    pub role: String,
    pub reason: String,
    pub ids: Vec<String>,
    pub at: i64,
    pub via: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_osc_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osc_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StuckLedger {
    pub v: u32,
    pub reminders: Vec<StuckReminderEntry>,
}

pub fn stuck_ledger_path(root: &Path) -> PathBuf {
    root.join("work").join("status").join(MAIL_STUCK_LEDGER)
}

pub fn read_stuck_ledger(root: &Path) -> StuckLedger {
    let Ok(text) = fs::read_to_string(stuck_ledger_path(root)) else {
        return StuckLedger {
            v: 1,
            reminders: Vec::new(),
        };
    };
    let mut parsed: StuckLedger = serde_json::from_str(&text).unwrap_or(StuckLedger {
        v: 1,
        reminders: Vec::new(),
    });
    if parsed.reminders.len() > 200 {
        let drop_n = parsed.reminders.len() - 200;
        parsed.reminders.drain(..drop_n);
    }
    parsed.v = 1;
    parsed
}

/// Atomically saves `work/status/mail-stuck.json` with mode 0600 (last 200 reminders).
pub fn save_mail_stuck_ledger(root: &Path, ledger: &StuckLedger) -> bool {
    let file = stuck_ledger_path(root);
    let Some(parent) = file.parent() else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tail_start = ledger.reminders.len().saturating_sub(200);
    let payload = json!({
        "v": 1,
        "reminders": &ledger.reminders[tail_start..],
    });
    let Ok(serialized) = serde_json::to_string_pretty(&payload) else {
        return false;
    };
    let tmp = parent.join(format!(
        "{MAIL_STUCK_LEDGER}.tmp-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_ok = opts
        .open(&tmp)
        .and_then(|mut f| f.write_all(format!("{serialized}\n").as_bytes()))
        .is_ok();
    if !write_ok {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, &file).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let t = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((t >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((t >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((t >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(t & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Builds an OSC 7501 **child** record (`id=...`) so it never overwrites root state.
pub fn build_mail_stuck_osc_payload(id: &str, msg: &str, kind: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let safe_id = if cleaned.is_empty() {
        MAIL_STUCK_OSC_ID
    } else {
        cleaned.as_str()
    };
    let safe_kind = match kind {
        "permission" | "question" | "auth" => kind,
        _ => "question",
    };
    let encoded = b64_encode(msg.as_bytes());
    if encoded.is_empty() {
        format!("\x1b]7501;state=blocked:id={safe_id}:kind={safe_kind}\x1b\\")
    } else {
        format!("\x1b]7501;state=blocked:id={safe_id}:kind={safe_kind}:msg={encoded}\x1b\\")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OscWriteResult {
    pub ok: bool,
    pub pid: Option<u32>,
    pub via: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OscWriteRequest<'a> {
    pub state: Option<&'a str>,
    pub fg_pid: Option<u32>,
    pub has_error: bool,
    pub id: &'a str,
    pub msg: &'a str,
    pub kind: &'a str,
    pub proc_root: &'a Path,
}

/// Validates live terminal + `fg_pid >= MAIL_STUCK_PID_MIN` and writes OSC 7501 child payload.
pub fn finalize_mail_stuck_osc_write<F>(
    req: &OscWriteRequest<'_>,
    mut write_fd: Option<F>,
) -> OscWriteResult
where
    F: FnMut(u32, &str) -> Result<(), String>,
{
    if req.has_error || req.state.is_none() {
        return OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("terminal_absent".into()),
        };
    }
    if req.state != Some("live") {
        return OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("terminal_not_live".into()),
        };
    }
    let Some(pid) = req.fg_pid.filter(|&p| p >= MAIL_STUCK_PID_MIN) else {
        return OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("invalid_pid".into()),
        };
    };
    let payload = build_mail_stuck_osc_payload(req.id, req.msg, req.kind);
    let res = if let Some(ref mut f) = write_fd {
        f(pid, &payload)
    } else {
        let fd1 = req.proc_root.join(pid.to_string()).join("fd").join("1");
        OpenOptions::new()
            .append(true)
            .open(fd1)
            .and_then(|mut fh| fh.write_all(payload.as_bytes()))
            .map_err(|e| e.to_string())
    };
    match res {
        Ok(()) => OscWriteResult {
            ok: true,
            pid: Some(pid),
            via: Some("osc7501".into()),
            reason: None,
        },
        Err(_) => OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("write_failed".into()),
        },
    }
}

/// Delivery attempt throttle: immediate on first attempt, then every `retry_ms`.
pub fn attempt_due(letter: &Value, now_ms: i64, retry_ms: u64) -> bool {
    let last = letter
        .get("lastNotifyAttemptAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    last == 0 || (now_ms - last) >= retry_ms as i64
}

#[derive(Debug, Clone)]
pub struct ReminderRequest {
    pub event: String,
    pub role: String,
    pub reason: String,
    pub ids: Vec<String>,
    pub now_ms: i64,
    pub wait_ms: Option<i64>,
}

fn letter_wait_since_ms(letter: &Value, hold_since: i64) -> i64 {
    let hs = letter.get("holdSince").and_then(Value::as_i64).filter(|&v| v > 0).unwrap_or(hold_since);
    let reset = letter.get("stuckResetAt").and_then(Value::as_i64).unwrap_or(0);
    if reset > 0 { return if hs > 0 { hs } else { reset }; }
    ["enqueuedAt", "createdAt", "ts", "holdSince"].iter()
        .filter_map(|k| letter.get(*k).and_then(Value::as_i64)).find(|&v| v > 0).unwrap_or(hs)
}

pub fn format_stuck_when(event: &str, wait_ms: Option<i64>) -> String {
    let Some(ms) = wait_ms else {
        return match event {
            "escalated" => "已超时，暂停自动重传",
            "temporarily_busy" => "对方终端停在打分条，要人按一下",
            e if e.starts_with("unread_") => "未读超时，信仍在收件箱",
            _ => "已超时未处置，已转入死信盒",
        }
        .into();
    };
    let s = (ms.max(0) / 1000) as u64;
    let dur = if s < 60 { format!("{s} 秒") }
        else if s < 3600 { if s % 60 == 0 { format!("{} 分钟", s / 60) } else { format!("{} 分 {} 秒", s / 60, s % 60) } }
        else if (s % 3600) / 60 == 0 { format!("{} 小时", s / 3600) } else { format!("{} 小时 {} 分钟", s / 3600, (s % 3600) / 60) };
    match event {
        "escalated" => format!("已等待 {dur}，暂停自动重传"),
        "temporarily_busy" => format!("已等待 {dur}，对方终端停在打分条，要人按一下"),
        e if e.starts_with("unread_") => format!("已等待 {dur} 未读，信仍在收件箱"),
        _ => format!("已等待 {dur} 未处置，已转入死信盒"),
    }
}

#[derive(Debug, Clone)]
pub struct ReminderOutcome {
    pub ok: bool,
    pub via: String,
    pub term: Option<String>,
    pub osc: Option<bool>,
    pub osc_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OscRetriedEntry {
    pub role: String,
    pub event: String,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvanceStuckOutcome {
    pub escalated: Vec<(String, String)>,
    pub dead: Vec<(String, String)>,
    pub reminded: Vec<StuckReminderEntry>,
    #[serde(default)]
    pub osc_retried: Vec<OscRetriedEntry>,
    pub errors: Vec<String>,
    pub reminder_persist_failed: bool,
}

/// Resolves the target terminal for human stuck-letter OSC notification:
/// `M` mode -> `leader` terminal; `S` mode -> the stuck seat's own terminal.
pub fn mail_stuck_human_term(root: &Path, role: &str) -> Option<String> {
    let roster = parse_roster(root).ok()?;
    let want = if roster.mode.as_deref() == Some("S") {
        role
    } else {
        "leader"
    };
    let member = roster.members.into_iter().find(|m| m.role == want)?;
    member
        .hc_term
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && t != "—")
}

/// C107/C108 stuck letter state machine with 30s OSC retry loop and rotating-hold
/// skip (`holdReason == "awaiting_rotate"` or `"rotating"` while rotate hold is active).
pub fn advance_stuck_letters_with_osc<R, O>(
    root: &Path,
    now_ms: i64,
    timings: StuckTimings,
    env: &BTreeMap<String, String>,
    mut send_reminder: R,
    mut send_osc: Option<O>,
) -> AdvanceStuckOutcome
where
    R: FnMut(&ReminderRequest) -> ReminderOutcome,
    O: FnMut(&str, &str) -> OscWriteResult,
{
    let mut out = AdvanceStuckOutcome::default();
    let mut ledger = read_stuck_ledger(root);
    let mut known: HashSet<String> = ledger.reminders.iter().map(|r| r.key.clone()).collect();
    let env_hm: HashMap<String, String> = env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let roster = parse_roster(root).ok();

    struct GroupItem {
        id: String,
        hold_since: i64,
        stuck_reset_at: i64,
        letter: Value,
    }
    struct Group {
        key: String,
        role: String,
        items: Vec<GroupItem>,
    }

    let mut unhandled_groups: Vec<Group> = Vec::new();
    let mut pending_entries: Vec<StuckReminderEntry> = Vec::new();

    for role in list_mail_roles(root) {
        let mut escalated_map: BTreeMap<String, Vec<GroupItem>> = BTreeMap::new();
        let mut unhandled_map: BTreeMap<String, Vec<GroupItem>> = BTreeMap::new();
        let mut temp_busy_map: BTreeMap<String, Vec<GroupItem>> = BTreeMap::new();
        let cur_native = roster
            .as_ref()
            .and_then(|r| r.members.iter().find(|m| m.role == role))
            .and_then(|m| m.native_id.as_deref());

        for letter in list_queue(root, &role) {
            if letter.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) > 0 {
                continue;
            }
            let hold_since = letter.get("holdSince").and_then(Value::as_i64).unwrap_or(0);
            if hold_since <= 0 {
                continue;
            }
            let reason = letter
                .get("holdReason")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            if reason == "awaiting_rotate" {
                continue;
            }
            if reason == "rotating"
                && is_seat_hold_active_for_rotate_with_env(root, &role, cur_native, &env_hm, true)
            {
                continue;
            }
            let id = letter
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = letter.get("state").and_then(Value::as_str).unwrap_or("");
            let stuck_reset_at = letter
                .get("stuckResetAt")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let elapsed = now_ms - hold_since;
            if reason == "temporarily_busy" {
                if state == "queued" && elapsed >= 600_000 && letter.get("temporarilyBusyNotifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0 {
                    temp_busy_map.entry(reason).or_default().push(GroupItem { id, hold_since, stuck_reset_at, letter });
                }
                continue;
            }

            if state == "escalated" {
                let item = GroupItem {
                    id,
                    hold_since,
                    stuck_reset_at,
                    letter,
                };
                if elapsed >= timings.unhandled_ms as i64 {
                    unhandled_map.entry(reason).or_default().push(item);
                } else {
                    escalated_map.entry(reason).or_default().push(item);
                }
                continue;
            }

            let trackable =
                state == "queued" || (state == "sending" && reason == "send_uncertain");
            if !trackable {
                continue;
            }
            if elapsed >= timings.unhandled_ms as i64 {
                unhandled_map.entry(reason).or_default().push(GroupItem {
                    id,
                    hold_since,
                    stuck_reset_at,
                    letter,
                });
                continue;
            }
            if elapsed >= timings.escalate_ms as i64 {
                let mut patch = Map::new();
                patch.insert("state".into(), Value::String("escalated".into()));
                patch.insert("escalatedAt".into(), Value::from(now_ms));
                if let Some(merged) = transition_queued(root, &role, &id, patch, None)
                    && merged.get("state").and_then(Value::as_str) == Some("escalated")
                {
                    let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
                    let _ = append_mail_log(
                        root,
                        &role,
                        "escalated",
                        LogFields {
                            from,
                            to: &role,
                            id: &id,
                            reason: &reason,
                            now: Some(now_ms),
                            extra: "",
                        },
                        None,
                    );
                    out.escalated.push((role.clone(), id.clone()));
                    escalated_map.entry(reason).or_default().push(GroupItem {
                        id,
                        hold_since,
                        stuck_reset_at,
                        letter,
                    });
                }
            }
        }

        for (event, map) in [("escalated", escalated_map), ("unhandled", unhandled_map), ("temporarily_busy", temp_busy_map)] {
            for (reason, items) in map {
                let group_since = items.iter().map(|i| i.hold_since).min().unwrap_or(0);
                let group_wait_since = items.iter().map(|i| letter_wait_since_ms(&i.letter, i.hold_since)).filter(|&t| t > 0).min().unwrap_or(group_since);
                let group_reset = items.iter().map(|i| i.stuck_reset_at).max().unwrap_or(0);
                let key = format!("{role}|{reason}|{event}|{group_since}|{group_reset}");
                let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
                if event == "unhandled" {
                    unhandled_groups.push(Group {
                        key: key.clone(),
                        role: role.clone(),
                        items,
                    });
                }
                if known.contains(&key) {
                    continue;
                }
                let res = send_reminder(&ReminderRequest {
                    event: event.to_string(),
                    role: role.clone(),
                    reason: reason.clone(),
                    ids: ids.clone(),
                    now_ms,
                    wait_ms: (group_wait_since > 0).then(|| (now_ms - group_wait_since).max(0)),
                });
                if !res.ok {
                    out.errors
                        .push(format!("reminder_failed:{role}:{reason}:{event}"));
                    continue;
                }
                if event == "temporarily_busy" {
                    for id in &ids {
                        let mut p = Map::new();
                        p.insert("temporarilyBusyNotifiedAt".into(), Value::from(now_ms));
                        let _ = transition_queued(root, &role, id, p, None);
                    }
                }
                pending_entries.push(StuckReminderEntry {
                    key,
                    event: event.to_string(),
                    role: role.clone(),
                    reason,
                    ids,
                    at: now_ms,
                    via: res.via.clone(),
                    term: res.term,
                    osc: if res.via == "human" { res.osc } else { None },
                    last_osc_at: if res.via == "human" {
                        Some(now_ms)
                    } else {
                        None
                    },
                    osc_reason: if res.via == "human" && res.osc != Some(true) {
                        res.osc_reason.or_else(|| Some("osc_failed".into()))
                    } else {
                        None
                    },
                });
            }
        }
    }

    if !pending_entries.is_empty() {
        let prev_len = ledger.reminders.len();
        ledger.reminders.extend(pending_entries.iter().cloned());
        if !save_mail_stuck_ledger(root, &ledger) {
            out.reminder_persist_failed = true;
            out.errors.push("stuck_ledger_write_failed".into());
            ledger.reminders.truncate(prev_len);
        } else {
            for entry in pending_entries {
                known.insert(entry.key.clone());
                out.reminded.push(entry);
            }
        }
    }

    // Settle dead ONLY for unhandled groups whose reminder key is persisted in ledger.
    for group in unhandled_groups {
        if !known.contains(&group.key) {
            continue;
        }
        for item in group.items {
            let mut patch = Map::new();
            patch.insert("state".into(), Value::String("dead".into()));
            patch.insert("deadReason".into(), Value::String("unhandled".into()));
            patch.insert("holdReason".into(), Value::Null);
            patch.insert("holdSince".into(), Value::Null);
            patch.insert(
                "escalatedAt".into(),
                item.letter
                    .get("escalatedAt")
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| Value::from(now_ms)),
            );
            patch.insert("readAt".into(), Value::Null);
            if let Ok(Some(dead)) =
                settle_mail(root, &group.role, &item.id, patch, Some("dead"))
                && dead.get("state").and_then(Value::as_str) == Some("dead")
            {
                let from = item.letter.get("from").and_then(Value::as_str).unwrap_or("");
                let _ = append_mail_log(
                    root,
                    &group.role,
                    "dead",
                    LogFields {
                        from,
                        to: &group.role,
                        id: &item.id,
                        reason: "unhandled",
                        now: Some(now_ms),
                        extra: "",
                    },
                    None,
                );
                out.dead.push((group.role.clone(), item.id));
            }
        }
    }

    // 30s OSC retry loop for human reminders whose initial OSC write failed (until unhandled_ms).
    if let Some(ref mut osc_fn) = send_osc {
        let osc_retry_ms = retry_interval_ms(env) as i64;
        let mut osc_changed = false;
        for entry in &mut ledger.reminders {
            if entry.via != "human" || entry.osc == Some(true) || entry.event.starts_with("unread_") {
                continue;
            }
            if entry.at <= 0 || now_ms - entry.at > timings.unhandled_ms as i64 {
                continue;
            }
            let last_osc = entry.last_osc_at.unwrap_or(0);
            if last_osc > 0 && now_ms - last_osc < osc_retry_ms {
                continue;
            }
            let term = entry
                .term
                .clone()
                .filter(|t| !t.trim().is_empty())
                .or_else(|| mail_stuck_human_term(root, &entry.role));
            let Some(term) = term else {
                out.errors.push(format!("osc_failed:{}:no_term", entry.role));
                continue;
            };
            let key_since = entry.key.split('|').nth(3).and_then(|s| s.parse::<i64>().ok()).filter(|&t| t > 0);
            let disk_since = entry.ids.iter().filter_map(|id| crate::mail::read_mail(root, &entry.role, id))
                .map(|l| letter_wait_since_ms(&l, key_since.unwrap_or(0))).filter(|&t| t > 0).min();
            let when = format_stuck_when(&entry.event, disk_since.or(key_since).or((entry.at > 0).then_some(entry.at)).map(|s| (now_ms - s).max(0)));
            let reason_str = if entry.reason.is_empty() {
                "unknown"
            } else {
                &entry.reason
            };
            let msg = format!(
                "卡信 {}（原因 {}）{}：{}；处置 codinghub mail retry|recall <ID>",
                entry.role,
                reason_str,
                when,
                entry.ids.join(",")
            );
            let res = osc_fn(&term, &msg);
            entry.last_osc_at = Some(now_ms);
            osc_changed = true;
            if res.ok {
                entry.osc = Some(true);
                entry.osc_reason = None;
                out.osc_retried.push(OscRetriedEntry {
                    role: entry.role.clone(),
                    event: entry.event.clone(),
                    ids: entry.ids.clone(),
                });
            } else {
                entry.osc = Some(false);
                let r = res.reason.unwrap_or_else(|| "osc_failed".into());
                entry.osc_reason = Some(r.clone());
                out.errors.push(format!("osc_failed:{}:{r}", entry.role));
            }
        }
        if osc_changed && !save_mail_stuck_ledger(root, &ledger) {
            out.errors.push("stuck_ledger_write_failed".into());
        }
    }

    out
}

/// C107/C108 stuck letter state machine (convenience wrapper without OSC retry callback).
pub fn advance_stuck_letters<R>(
    root: &Path,
    now_ms: i64,
    timings: StuckTimings,
    send_reminder: R,
) -> AdvanceStuckOutcome
where
    R: FnMut(&ReminderRequest) -> ReminderOutcome,
{
    let empty_env = BTreeMap::new();
    let no_osc: Option<fn(&str, &str) -> OscWriteResult> = None;
    advance_stuck_letters_with_osc(root, now_ms, timings, &empty_env, send_reminder, no_osc)
}

/// C107/C108 default stuck-letter reminder routing:
/// - Non-leader seat in `M` mode -> enqueues durable `mail_stuck` to `leader` + `kick_mail`;
/// - `leader` mailbox itself or `S` mode (or enqueue failure) -> writes watchdog ledger event
///   and emits OSC 7501 child record via `send_osc` (retried every 30s if OSC fails).
pub fn default_mail_stuck_reminder<O>(
    root: &Path,
    req: &ReminderRequest,
    env: Option<&HashMap<String, String>>,
    mut send_osc: O,
) -> ReminderOutcome
where
    O: FnMut(&str, &str) -> OscWriteResult,
{
    let when = format_stuck_when(&req.event, req.wait_ms);
    let reason_str = if req.reason.is_empty() {
        "unknown"
    } else {
        &req.reason
    };
    let ids_str = req.ids.join(",");
    let mut vars = BTreeMap::new();
    vars.insert("seat".to_string(), req.role.clone());
    vars.insert("reason".to_string(), reason_str.to_string());
    vars.insert("when".to_string(), when.to_string());
    vars.insert("ids".to_string(), ids_str.clone());
    let file_path = root.join("work").join("system-prompts.md");
    let opts = RenderOptions {
        load: PromptLoadOptions {
            env: env.cloned(),
            file_path: if file_path.is_file() {
                Some(file_path)
            } else {
                None
            },
        },
        ..Default::default()
    };
    let rendered = render_system_prompt("mail_stuck", &vars, &opts).unwrap_or_else(|_| {
        format!(
            "[WATCHDOG 卡信] 卡信 {}（原因 {}）{}：{}；处置 codinghub mail retry|recall <ID>",
            req.role, reason_str, when, ids_str
        )
    });
    let detail = rendered
        .strip_prefix("[WATCHDOG 卡信]")
        .map(str::trim)
        .unwrap_or(rendered.as_str())
        .to_string();

    let mode = parse_roster(root)
        .map(|r| if r.mode.as_deref() == Some("S") { "S" } else { "M" })
        .unwrap_or("M");
    let leader = leader_role_for(root).unwrap_or_default();
    if mode == "M" && !leader.is_empty() && req.role != leader {
        let eq = EnqueueMailRequest {
            from: "watchdog".to_string(),
            to: leader.clone(),
            msg_type: Some("mail_stuck".to_string()),
            system: true,
            signed: format!("[from: watchdog] {rendered}"),
            now: Some(req.now_ms),
            ..Default::default()
        };
        if enqueue_mail(root, &eq).is_ok() {
            let _ = kick_mail(root, &leader);
            return ReminderOutcome {
                ok: true,
                via: "leader".into(),
                term: None,
                osc: None,
                osc_reason: None,
            };
        }
    }

    let event_name = if req.event == "unhandled" { "mail_unhandled" } else { "mail_stuck" };
    if !append_watchdog_event(root, event_name, &detail) {
        return ReminderOutcome {
            ok: false,
            via: "human".into(),
            term: None,
            osc: Some(false),
            osc_reason: Some("watchdog_write_failed".into()),
        };
    }
    let term = mail_stuck_human_term(root, &req.role);
    let osc = match term.as_deref() {
        Some(t) => send_osc(t, &detail),
        None => OscWriteResult {
            ok: false,
            pid: None,
            via: None,
            reason: Some("no_term".into()),
        },
    };
    ReminderOutcome {
        ok: true,
        via: "human".into(),
        term,
        osc: Some(osc.ok),
        osc_reason: if osc.ok {
            None
        } else {
            Some(osc.reason.unwrap_or_else(|| "osc_failed".into()))
        },
    }
}

/// Default human fallback reminder helper (writes watchdog ledger event; caller may follow with OSC).
pub fn default_human_watchdog_reminder(root: &Path, req: &ReminderRequest) -> ReminderOutcome {
    default_mail_stuck_reminder(root, req, None, |_term, _msg| OscWriteResult {
        ok: false,
        pid: None,
        via: None,
        reason: Some("no_osc_transport".into()),
    })
}

/// Convenience helper for `stuck_timings` + `retry_interval_ms` from env.
pub fn stuck_timings_from_env(env: &BTreeMap<String, String>) -> (StuckTimings, u64) {
    (stuck_timings(env), retry_interval_ms(env))
}

pub fn notify_agent_absent_holds(root: &Path, now_ms: i64, threshold_ms: u64) -> Vec<(String, String)> {
    let mut notified = Vec::new();
    let mode = parse_roster_with_options(root, &ParseRosterOptions { default_mode: Some("M".into()), ..Default::default() })
        .map(|r| if r.mode.as_deref() == Some("S") { "S" } else { "M" }).unwrap_or("M");
    let leader = leader_role_for(root).unwrap_or_default();
    for role in list_mail_roles(root) {
        let due: Vec<(String, String)> = list_queue(root, &role).into_iter().filter_map(|l| {
            let ok = l.get("state").and_then(Value::as_str) == Some("queued")
                && l.get("holdReason").and_then(Value::as_str) == Some("agent_absent")
                && l.get("agentAbsentNotifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0
                && l.get("holdSince").and_then(Value::as_i64).is_some_and(|hs| hs > 0 && now_ms - hs >= threshold_ms as i64);
            let id = l.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            ok.then(|| (id.to_string(), l.get("from").and_then(Value::as_str).unwrap_or("").to_string()))
        }).collect();
        if due.is_empty() { continue; }
        let ids = due.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(",");
        let detail = format!("席位 {role} 处于裸 shell（agent_absent）已满 {} 分钟，积压信件：{ids}；请执行 codinghub revive {role}", threshold_ms / 60_000);
        let sent = if mode == "M" && !leader.is_empty() && role != leader {
            enqueue_mail(root, &EnqueueMailRequest { from: "courier".into(), to: leader.clone(), msg_type: Some("agent_absent_alert".into()), system: true, signed: format!("[from: courier] {detail}"), now: Some(now_ms), ..Default::default() })
                .is_ok().then(|| { let _ = kick_mail(root, &leader); }).is_some()
        } else { append_watchdog_event(root, "agent_absent_alert", &detail) };
        if !sent { continue; }
        for (id, from) in due {
            let mut p = Map::new(); p.insert("agentAbsentNotifiedAt".into(), Value::from(now_ms));
            if transition_queued(root, &role, &id, p, None).is_some() {
                let _ = append_mail_log(root, &role, "agent_absent_alert", LogFields { from: &from, to: &role, id: &id, reason: "agent_absent", now: Some(now_ms), extra: "" }, None);
                notified.push((role.clone(), id));
            }
        }
    }
    notified
}
