//! Stage 205-S3: unread reminder ladder (`10m/30m/90m`) + quota-screen guard.
//! `is_quota_exhausted_screen` is exported cross-crate for watchdog (`205-S2`).

use crate::constants::{append_watchdog_event, leader_role_for, transition_queued};
use crate::mail::{append_mail_log, list_mail_roles, list_queue, LogFields};
use crate::steps::confirm::{mail_stuck_human_term, read_stuck_ledger, save_mail_stuck_ledger, OscWriteResult, ReminderOutcome, ReminderRequest, StuckReminderEntry};
use crate::steps::screen::ScreenPair;
use codinghub_project::roster::parse_roster;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

pub const UNREAD_REMIND_ENV: &str = "MAIL_NOTIFY_REMIND_MS";
pub const UNREAD_REMIND_STEP2_ENV: &str = "MAIL_UNREAD_REMIND_STEP2_MS";
pub const UNREAD_ESCALATE_ENV: &str = "MAIL_UNREAD_ESCALATE_MS";
pub const NEW_ARRIVAL_COALESCE_ENV: &str = "MAIL_NEW_ARRIVAL_COALESCE_MS";
pub const UNREAD_REMIND_STEP1_MS: u64 = 10 * 60_000;
pub const UNREAD_REMIND_STEP2_MS: u64 = 30 * 60_000;
pub const UNREAD_ESCALATE_LEADER_MS: u64 = 90 * 60_000;
pub const NEW_ARRIVAL_COALESCE_MS: u64 = 2 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LadderTimings { pub step1_ms: u64, pub step2_ms: u64, pub escalate_ms: u64, pub coalesce_ms: u64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyMarkMode { Default, NewOnly, LadderRemind(LadderTimings) }
impl Default for NotifyMarkMode { fn default() -> Self { Self::Default } }

fn env_ms(env: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    let n: f64 = env.get(key)?.trim().parse().ok()?;
    (n.is_finite() && n > 0.0).then_some(n as u64)
}

pub fn ladder_timings(env: &BTreeMap<String, String>) -> LadderTimings {
    let s1 = env_ms(env, UNREAD_REMIND_ENV);
    let step1_ms = s1.unwrap_or(UNREAD_REMIND_STEP1_MS);
    let step2_ms = env_ms(env, UNREAD_REMIND_STEP2_ENV).unwrap_or(if s1.is_some() { step1_ms.saturating_mul(3) } else { UNREAD_REMIND_STEP2_MS });
    LadderTimings { step1_ms, step2_ms, escalate_ms: env_ms(env, UNREAD_ESCALATE_ENV).unwrap_or(UNREAD_ESCALATE_LEADER_MS), coalesce_ms: env_ms(env, NEW_ARRIVAL_COALESCE_ENV).unwrap_or(NEW_ARRIVAL_COALESCE_MS) }
}

fn notified_at(l: &Value) -> i64 { l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) }
fn letter_first(l: &Value) -> i64 { let nt = notified_at(l); l.get("firstNotifiedAt").and_then(Value::as_i64).filter(|&v| v > 0).unwrap_or(nt) }
fn letter_count(l: &Value) -> u64 { l.get("notificationCount").and_then(Value::as_u64).filter(|&v| v > 0).unwrap_or(1) }
fn letter_stage(l: &Value) -> u64 { l.get("unreadRemindStage").and_then(Value::as_u64).unwrap_or(0) }

pub fn is_letter_unread_escalated(l: &Value) -> bool { l.get("unreadEscalatedAt").and_then(Value::as_i64).unwrap_or(0) > 0 }

pub fn is_letter_remind_saturated(l: &Value, now_ms: i64, t: LadderTimings) -> bool {
    letter_stage(l) >= 30 || letter_count(l) >= 3 || now_ms - letter_first(l) >= t.escalate_ms as i64
}

pub fn is_letter_remind_due(l: &Value, now_ms: i64, t: LadderTimings) -> bool {
    let nt = notified_at(l);
    if is_letter_unread_escalated(l) || nt <= 0 || is_letter_remind_saturated(l, now_ms, t) { return false; }
    let (stage, count, first) = (letter_stage(l), letter_count(l), letter_first(l));
    (stage < 10 && count <= 1 && now_ms - first >= t.step1_ms as i64)
        || ((stage >= 10 || count >= 2) && stage < 30 && count < 3 && now_ms - first >= t.step2_ms as i64 && now_ms - nt >= t.step1_ms as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LadderDecision { Sending, Open, Closed { reason: &'static str, notified_at: Option<i64> } }

pub fn evaluate_ladder(letters: &[Value], now_ms: i64, env: &BTreeMap<String, String>, idle: Option<bool>, stale: &HashSet<String>) -> LadderDecision {
    let active: Vec<&Value> = letters.iter().filter(|l| !stale.contains(l.get("id").and_then(Value::as_str).unwrap_or(""))).collect();
    if active.iter().any(|l| l.get("state").and_then(Value::as_str) == Some("sending")) { return LadderDecision::Sending; }
    let deliverable: Vec<&Value> = active.into_iter().filter(|l| !matches!(l.get("state").and_then(Value::as_str), Some("escalated" | "dead"))).collect();
    let escalated: Vec<&Value> = deliverable.iter().copied().filter(|l| is_letter_unread_escalated(l)).collect();
    let pool: Vec<&Value> = deliverable.iter().copied().filter(|l| !is_letter_unread_escalated(l)).collect();
    let closed = |reason, ts| LadderDecision::Closed { reason, notified_at: Some(ts) };
    if pool.is_empty() {
        return LadderDecision::Closed { reason: "notified_unread", notified_at: escalated.iter().map(|l| letter_first(l)).min() };
    }
    let t = ladder_timings(env);
    let notified: Vec<&Value> = pool.iter().copied().filter(|l| notified_at(l) > 0).collect();
    if notified.len() < pool.len() {
        if notified.is_empty() { return LadderDecision::Open; }
        let latest = notified.iter().map(|l| notified_at(l)).max().unwrap_or(0);
        return if idle == Some(true) && now_ms - latest >= t.coalesce_ms as i64 { LadderDecision::Open } else { closed("notified_unread", latest) };
    }
    let remindable: Vec<&Value> = pool.iter().copied().filter(|l| !is_letter_remind_saturated(l, now_ms, t)).collect();
    if remindable.is_empty() {
        return LadderDecision::Closed { reason: "notified_unread", notified_at: pool.iter().map(|l| letter_first(l)).min() };
    }
    let latest_any = pool.iter().map(|l| notified_at(l)).max().unwrap_or(0);
    if idle == Some(true) && now_ms - latest_any >= t.step1_ms as i64 && remindable.iter().any(|l| is_letter_remind_due(l, now_ms, t)) { return LadderDecision::Open; }
    closed("notified_recent", remindable.iter().map(|l| notified_at(l)).filter(|&v| v > 0).max().unwrap_or(0))
}

fn strip_ansi(s: &str) -> String {
    let (mut out, mut it) = (String::with_capacity(s.len()), s.chars().peekable());
    while let Some(c) = it.next() {
        if c != '\x1b' { out.push(c); continue; }
        match it.peek() {
            Some('[') => { it.next(); for ch in it.by_ref() { if ('@'..='~').contains(&ch) { break; } } }
            Some(']') => {
                it.next();
                while let Some(ch) = it.next() {
                    if ch == '\x07' { break; }
                    if ch == '\x1b' { if it.peek() == Some(&'\\') { it.next(); } break; }
                    if ch == '\n' || ch == '\r' { out.push(ch); break; }
                    if ch.is_control() { break; }
                }
            }
            Some(_) => { it.next(); }
            None => {}
        }
    }
    out
}

pub fn is_quota_exhausted_screen(screen: &str) -> bool {
    const PATTERNS: [&str; 7] = ["you've hit your usage limit", "you've hit your limit", "you have exhausted your quota", "quota reached", "prepaid balance is insufficient", "insufficient_quota", "usage limit reached"];
    let plain = strip_ansi(screen).replace('\u{2019}', "'");
    let lines: Vec<&str> = plain.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(10)..].join("\n").to_lowercase();
    PATTERNS.iter().any(|p| tail.contains(p))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemindStagePlan { pub tag: &'static str, pub stage: u64, pub count: u64 }

pub fn remind_stage_plan(now_ms: i64, first_notified_at: i64, prev_count: u64, prev_stage: u64, t: LadderTimings) -> RemindStagePlan {
    if now_ms - first_notified_at >= t.step2_ms as i64 || prev_stage >= 10 {
        RemindStagePlan { tag: "unread_30m", stage: 30, count: prev_count.max(3) }
    } else {
        RemindStagePlan { tag: "unread_10m", stage: 10, count: prev_count.max(1) + 1 }
    }
}

pub fn pre_remind_guard(root: &Path, role: &str, term: &str, engine: &str, seat_blocked: bool, read_screen: &dyn Fn(&str, &str) -> ScreenPair, read_full_screen: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let still_unread = list_queue(root, role).iter().any(|l| {
        l.get("state").and_then(Value::as_str) == Some("queued") && notified_at(l) > 0 && !is_letter_unread_escalated(l)
            && l.get("holdReason").and_then(Value::as_str) != Some("awaiting_rotate")
    });
    if !still_unread { return Some("mail_read".into()); }
    if seat_blocked { return Some("blocked".into()); }
    if term.is_empty() || term == "—" { return Some("term_unknown".into()); }
    let scr = read_screen(term, engine);
    if scr.error.is_some() { return Some("screen_error".into()); }
    match scr.rec.state.as_str() {
        "ready" | "placeholder" => {}
        "draft" | "blocked" => return Some(scr.rec.state.clone()),
        other => return Some(format!("screen_{other}")),
    }
    if is_quota_exhausted_screen(&scr.plain) { return Some("quota_exhausted".into()); }
    let Some(full) = read_full_screen(term) else { return Some("full_screen_unavailable".into()); };
    if is_quota_exhausted_screen(&full) { return Some("quota_exhausted".into()); }
    None
}

#[derive(Debug, Clone, Default)]
pub struct EscalationOutcome { pub escalated: Vec<(String, String)>, pub reminders: Vec<StuckReminderEntry>, pub errors: Vec<String> }

#[derive(Clone)]
struct Overdue { id: String, from: String, first: i64, queued: bool }

fn has_exact_token(s: &str, tok: &str) -> bool {
    if tok.is_empty() { return false; }
    let sep = |c: char| if tok.is_ascii() { !c.is_ascii_alphanumeric() } else { !c.is_alphanumeric() } && c != '_' && c != '-';
    s.split(sep).any(|w| w == tok)
}

fn alert_in_leader_mail(root: &Path, leader: &str, role: &str, ids: &[String]) -> bool {
    for dir in ["queue", "delivered"] {
        let Ok(rd) = fs::read_dir(root.join("work/mail").join(leader).join(dir)) else { continue };
        for ent in rd.flatten() {
            let path = ent.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") { continue; }
            let Ok(v) = serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap_or_default()) else { continue };
            if v.get("type").and_then(Value::as_str) == Some("mail_stuck") {
                let body = v.get("signed").and_then(Value::as_str).or_else(|| v.get("body").and_then(Value::as_str)).unwrap_or("");
                if has_exact_token(body, role) && ids.iter().all(|id| has_exact_token(body, id)) { return true; }
            }
        }
    }
    false
}

fn alert_in_watchdog(root: &Path, role: &str, ids: &[String]) -> bool {
    let t = fs::read_to_string(root.join("work/status/watchdog.md")).unwrap_or_default();
    t.lines().any(|line| line.contains("[WATCHDOG 未读超时]") && has_exact_token(line, role) && ids.iter().all(|id| has_exact_token(line, id)))
}

/// I-667 ②: on session rotation (`cancel_session_scoped == true`), drop only `role`'s
/// reset unread IDs from `mail-stuck.json` without touching any other seat's entries.
pub fn clear_seat_unread_stuck_ids(root: &Path, role: &str, ids: &HashSet<String>) {
    if ids.is_empty() { return; }
    let mut ledger = read_stuck_ledger(root);
    let mut changed = false;
    ledger.reminders.retain_mut(|e| {
        if e.role != role || !matches!(e.event.as_str(), "unread_escalated" | "unread_escalated_pending") {
            return true;
        }
        let before = e.ids.len();
        e.ids.retain(|id| !ids.contains(id));
        if e.ids.len() != before { changed = true; }
        !e.ids.is_empty()
    });
    if changed { let _ = save_mail_stuck_ledger(root, &ledger); }
}

#[cfg(test)]
mod i677_token_tests {
    use super::has_exact_token;

    #[test]
    fn i677_has_exact_token_ascii_and_cjk_cases() {
        // ASCII token glued to CJK characters matches; longer ASCII token does not.
        assert!(has_exact_token("卡信supervisor超时", "supervisor"));
        assert!(!has_exact_token("卡信supervisor2超时", "supervisor"));
        assert!(!has_exact_token("supervisor2", "supervisor"));
        assert!(has_exact_token("向C1催办", "C1"));
        assert!(!has_exact_token("C10", "C1"));
        assert!(!has_exact_token("向C10催办", "C1"));
        // Non-ASCII (Chinese seat name) keeps Unicode alphanumeric word boundary.
        assert!(has_exact_token("角色甲", "角色甲"));
        assert!(has_exact_token("[WATCHDOG 未读超时] 角色甲: m-1", "角色甲"));
        assert!(!has_exact_token("角色甲2", "角色甲"));
        assert!(!has_exact_token("角色甲乙", "角色甲"));
    }
}


pub fn escalate_overdue_unread_mail<R, O>(root: &Path, now_ms: i64, env: &BTreeMap<String, String>, mut send_reminder: R, mut send_osc: O) -> EscalationOutcome
where R: FnMut(&ReminderRequest) -> ReminderOutcome, O: FnMut(&str, &str) -> OscWriteResult {
    let (mut out, mut ledger, t) = (EscalationOutcome::default(), read_stuck_ledger(root), ladder_timings(env));
    let mode_s = parse_roster(root).is_ok_and(|r| r.mode.as_deref() == Some("S"));
    let leader = leader_role_for(root).unwrap_or_default();
    for role in list_mail_roles(root) {
        let overdue: Vec<Overdue> = list_queue(root, &role).into_iter().filter_map(|l| {
            let st = l.get("state").and_then(Value::as_str);
            let hr = l.get("holdReason").and_then(Value::as_str);
            let on = hr != Some("awaiting_rotate") && !is_letter_unread_escalated(&l)
                && matches!(st, Some("queued" | "escalated" | "sending"));
            let nt = notified_at(&l);
            let id = l.get("id").and_then(Value::as_str)?;
            (on && nt > 0 && now_ms - letter_first(&l) >= t.escalate_ms as i64).then(|| Overdue {
                id: id.to_string(), from: l.get("from").and_then(Value::as_str).unwrap_or("").to_string(), first: letter_first(&l), queued: st == Some("queued"),
            })
        }).collect();
        if overdue.is_empty() { continue; }
        let multi = !mode_s && !leader.is_empty() && role != leader;
        let covered: HashSet<String> = ledger.reminders.iter().filter(|e| e.event == "unread_escalated" && e.role == role).flat_map(|e| e.ids.iter().cloned()).collect();
        let mut need: Vec<Overdue> = overdue.iter().filter(|o| !covered.contains(&o.id)).cloned().collect();
        if let Some(pi) = ledger.reminders.iter().position(|e| e.event == "unread_escalated_pending" && e.role == role) {
            let pids = ledger.reminders[pi].ids.clone();
            let side = if multi { alert_in_leader_mail(root, &leader, &role, &pids) } else { alert_in_watchdog(root, &role, &pids) };
            let mut e = ledger.reminders.remove(pi);
            if side {
                e.event = "unread_escalated".into();
                e.via = if multi { "leader".into() } else { "human".into() };
                if e.osc.is_none() { e.osc = Some(true); }
                ledger.reminders.push(e.clone());
                if save_mail_stuck_ledger(root, &ledger) {
                    out.reminders.push(e);
                    need.retain(|o| !pids.contains(&o.id));
                } else {
                    out.errors.push("stuck_ledger_write_failed".into());
                    ledger = read_stuck_ledger(root);
                    continue;
                }
            } else if !save_mail_stuck_ledger(root, &ledger) {
                out.errors.push("stuck_ledger_write_failed".into());
                ledger = read_stuck_ledger(root);
                continue;
            }
        }
        if !need.is_empty() {
            let ids: Vec<String> = need.iter().map(|o| o.id.clone()).collect();
            let earliest = need.iter().map(|o| o.first).min().unwrap_or(now_ms);
            let pend = StuckReminderEntry {
                key: format!("{role}|unread_90m|{earliest}"), event: "unread_escalated_pending".into(), role: role.clone(), reason: "unread_90m".into(),
                ids: ids.clone(), at: now_ms, via: if multi { "leader".into() } else { "human".into() }, term: None, osc: None, last_osc_at: None, osc_reason: None,
            };
            ledger.reminders.push(pend);
            if !save_mail_stuck_ledger(root, &ledger) {
                ledger.reminders.pop();
                out.errors.push("stuck_ledger_write_failed".into());
                continue;
            }
            let attempt: Result<(String, Option<String>, Option<bool>, Option<String>), String> = if multi {
                let res = send_reminder(&ReminderRequest { event: "unread_90m".into(), role: role.clone(), reason: "unread_90m".into(), ids: ids.clone(), now_ms, wait_ms: Some(now_ms - earliest) });
                if res.ok { Ok((res.via, res.term, res.osc, res.osc_reason)) } else { Err(format!("unread_reminder_failed:{role}")) }
            } else {
                let detail = format!("[WATCHDOG 未读超时] {role} 有 {} 封未读已超 90 分钟：{}；处置 codinghub mail read", ids.len(), ids.join(","));
                if append_watchdog_event(root, "mail_stuck", &detail) {
                    let term = mail_stuck_human_term(root, &role);
                    let osc = match term.as_deref() { Some(x) => send_osc(x, &detail), None => OscWriteResult { ok: false, pid: None, via: None, reason: Some("no_term".into()) } };
                    let reason = if osc.ok { None } else { Some(osc.reason.clone().unwrap_or_else(|| "osc_failed".into())) };
                    Ok(("human".to_string(), term, Some(osc.ok), reason))
                } else {
                    Err(format!("watchdog_write_failed:{role}"))
                }
            };
            let (via, term, osc, osc_reason) = match attempt {
                Ok(v) => v,
                Err(e) => { ledger.reminders.pop(); let _ = save_mail_stuck_ledger(root, &ledger); out.errors.push(e); continue; }
            };
            if let Some(last) = ledger.reminders.last_mut() {
                last.event = "unread_escalated".into(); last.via = via; last.term = term; last.osc = osc; last.osc_reason = osc_reason; last.last_osc_at = Some(now_ms);
            }
            if save_mail_stuck_ledger(root, &ledger) {
                if let Some(e) = ledger.reminders.last().cloned() { out.reminders.push(e); }
            } else {
                out.errors.push("stuck_ledger_write_failed".into());
            }
        }
        for o in overdue {
            let mut patch = Map::new();
            if o.queued { patch.insert("state".into(), Value::String("queued".into())); }
            patch.insert("unreadEscalatedAt".into(), Value::from(now_ms));
            if transition_queued(root, &role, &o.id, patch, None).is_some() {
                let _ = append_mail_log(root, &role, "unread_escalated", LogFields { from: &o.from, to: &role, id: &o.id, reason: "unread_90m", extra: "", now: Some(now_ms) }, None);
                out.escalated.push((role.clone(), o.id));
            }
        }
    }
    out
}
