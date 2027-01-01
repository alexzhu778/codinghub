//! Stage 232 (I-701): Watchdog stuck-seat reminder (read-only alert to `leader`).
//! Never sends keys, interrupts, kills processes, or restarts terminals.

use crate::fg_agent::resolve_effective_fg;
use crate::plugin_watchdog_hook::is_local_seat_in_roster;
use crate::rotate::redact_secrets;
use crate::rotate_config::default_rotate_settings;
use crate::traits::{MailSender, OutboundMailRequest, SeatStateSource, TerminalIo};
use crate::watchdog::{
    LIFECYCLE_LABEL, is_role_rotating, ledger_path_for, load_ledger, member_state_mut,
    read_rotate_lock, record_ledger_event, save_ledger, sha1_hex, strip_ansi,
};
use codinghub_project::roster as roster_mod;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

pub const DEFAULT_STUCK_REMIND_MINUTES: u64 = 30;
const STUCK_CONFIG_REL: &str = "config/watchdog-stuck.toml";
const MIN_MS: i64 = 60_000;
const STUCK_KEYS: [&str; 4] = ["stuckRemindHash", "stuckRemindSinceMs", "stuckRemindAlerted", "stuckRemindAlertedAtMs"];

pub struct StuckReminderCtx<'a> {
    pub project_root: &'a Path, pub repo_root: Option<&'a Path>, pub env: &'a HashMap<String, String>,
    pub now_ms: i64, pub threshold_minutes: u64, pub terminal_io: &'a dyn TerminalIo,
    pub mail_sender: &'a dyn MailSender, pub seat_state_source: Option<&'a dyn SeatStateSource>,
    pub proc_root: &'a Path,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StuckReminderReport { pub alerted: Vec<String>, pub skipped_disabled: bool }

#[derive(Clone, Copy, PartialEq, Eq)]
enum SeatWorkState { Working, Idle, Unknown }
enum LedgerMutation { Clear, SetHash(String), MarkAlerted(String, String) }

fn parse_threshold_toml(raw: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let (k, v) = line.split('#').next()?.trim().split_once('=')?;
        (k.trim() == "stuck_remind_minutes").then(|| v.trim().parse::<u64>().ok()).flatten()
    })
}

/// Resolve threshold from env var or install dir's `config/watchdog-stuck.toml` (never project dir).
pub fn resolve_stuck_remind_minutes(env: &HashMap<String, String>, repo_root: Option<&Path>) -> u64 {
    if let Some(n) = env.get("CODINGHUB_STUCK_REMIND_MINUTES").and_then(|s| s.trim().parse::<u64>().ok()) { return n; }
    if let Some(base) = repo_root && let Ok(raw) = std::fs::read_to_string(base.join(STUCK_CONFIG_REL))
        && let Some(n) = parse_threshold_toml(&raw) { return n; }
    DEFAULT_STUCK_REMIND_MINUTES
}

fn is_rule_or_blank(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.chars().all(|c| "─━═╭╮╰╯│┃┌┐└┘├┤┬┴┼ -_~=".contains(c))
}

fn is_status_bar_line(line: &str) -> bool {
    let t = line.trim();
    if is_rule_or_blank(t) || matches!(t, "❯" | "›" | ">" | "$") || t.contains('◫')
        || t.chars().any(|c| ('\u{e0b0}'..='\u{e0d4}').contains(&c)) { return true; }
    let lower = t.to_ascii_lowercase();
    t.contains("% · ") || lower.contains("weekly limit") || ["esc to interrupt", "shift+tab", "ctrl+", "bypass permissions", "accept edits", "plan mode", "context left", "% left", "tokens)"]
        .iter().any(|kw| lower.contains(kw))
}

fn is_spinner_or_cursor(c: char) -> bool {
    ('\u{2800}'..='\u{28ff}').contains(&c)
        || matches!(c, '·' | '∗' | '*' | '✦' | '✧' | '✴' | '✵' | '✹' | '✺' | '✢' | '✳' | '✶' | '✻' | '✽' | '◐' | '◓' | '◑' | '◒' | '█' | '▌' | '▍' | '▎' | '▏' | '▉' | '▊' | '▋' | '░' | '▒' | '▓' | '▔' | '▕' | '▬' | '▮' | '▯' | '⏵' | '●' | '○' | '◉' | '◎' | '◦' | '•')
}

/// Normalize terminal screen: strip ANSI, bottom status bars, spinners, cursors, digits, and digit-bound h/m/s/k units.
pub fn normalize_screen_for_stuck_check(raw: &str) -> String {
    let clean = strip_ansi(raw);
    let mut lines: Vec<&str> = clean.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) { lines.pop(); }
    for _ in 0..5 { if lines.last().is_some_and(|l| is_status_bar_line(l)) { lines.pop(); } else { break; } }
    lines.into_iter().filter_map(|line| {
        let (mut s, mut prev_digit) = (String::with_capacity(line.len()), false);
        for c in line.chars() {
            if c.is_ascii_digit() { prev_digit = true; continue; }
            if prev_digit && matches!(c.to_ascii_lowercase(), 'h' | 'm' | 's' | 'k') { prev_digit = false; continue; }
            prev_digit = false;
            if !is_spinner_or_cursor(c) { s.push(c); }
        }
        let c = s.split_whitespace().collect::<Vec<_>>().join(" ").replace("( ", "(").replace(" )", ")");
        c.chars().any(|ch| ch.is_alphanumeric()).then_some(c)
    }).collect::<Vec<_>>().join("\n")
}

pub fn normalized_screen_hash(raw: &str) -> String {
    sha1_hex(normalize_screen_for_stuck_check(raw).as_bytes()).chars().take(16).collect()
}

fn redacted_tail_lines(raw: &str, max_lines: usize) -> String {
    let clean = strip_ansi(raw);
    let lines: Vec<&str> = clean.lines().map(str::trim_end).filter(|l| !is_rule_or_blank(l)).collect();
    redact_secrets(&lines[lines.len().saturating_sub(max_lines)..].join("\n"))
}

fn seat_work_state(ctx: &StuckReminderCtx<'_>, role: &str, hc_term: &str) -> SeatWorkState {
    let Some(src) = ctx.seat_state_source else { return SeatWorkState::Unknown };
    let rec = match src.get_seat_state(ctx.project_root, role) {
        Ok(Some(v)) => Some(v),
        Ok(None) => src.get_seat_state(ctx.project_root, hc_term).ok().flatten(),
        Err(_) => return SeatWorkState::Unknown,
    };
    let Some(st) = rec.as_ref().and_then(|v| v.get("effectiveState").or_else(|| v.get("state"))).and_then(Value::as_str) else {
        return SeatWorkState::Unknown;
    };
    match st.trim().to_ascii_lowercase().as_str() {
        "working" => SeatWorkState::Working,
        "idle" | "done" | "offline" => SeatWorkState::Idle,
        _ => SeatWorkState::Unknown,
    }
}

fn job_belongs_to_role(meta: &Value, role: &str) -> bool {
    if let Some(pn) = meta.get("parentName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return pn.eq_ignore_ascii_case(role);
    }
    ["parent", "owner", "parentRole", "seat"].iter().any(|k| {
        meta.get(*k).and_then(Value::as_str).map(str::trim).is_some_and(|s| s.eq_ignore_ascii_case(role))
    })
}

fn latest_subtask_write_ms(root: &Path, role: &str) -> i64 {
    let Ok(entries) = std::fs::read_dir(root.join("work/subcli/jobs")) else { return 0 };
    let mut best = 0i64;
    for ent in entries.flatten() {
        let dir = ent.path();
        let Ok(raw) = std::fs::read_to_string(dir.join("meta.json")) else { continue };
        let Ok(meta) = serde_json::from_str::<Value>(&raw) else { continue };
        if !meta.get("status").and_then(Value::as_str).is_some_and(|s| s.trim().eq_ignore_ascii_case("running"))
            || !job_belongs_to_role(&meta, role) { continue; }
        for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let s = f.file_name().to_string_lossy().into_owned();
            if s == "events.jsonl" || (s.starts_with("events-") && s.ends_with(".jsonl")) {
                let ms = std::fs::metadata(f.path()).and_then(|m| m.modified()).ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64);
                best = best.max(ms);
            }
        }
    }
    best
}

pub fn check_stuck_seats(ctx: &StuckReminderCtx<'_>) -> StuckReminderReport {
    if ctx.threshold_minutes == 0 { return StuckReminderReport { alerted: Vec::new(), skipped_disabled: true }; }
    let Ok(roster) = roster_mod::parse_roster(ctx.project_root) else { return StuckReminderReport::default(); };
    let lp = ledger_path_for(ctx.project_root, false);
    let snap_ledger = load_ledger(&lp);
    if snap_ledger.state != "normal" { return StuckReminderReport::default(); }

    let has_leader = roster.members.iter().any(|m| m.role == "leader" || m.position.eq_ignore_ascii_case("leader"));
    let threshold_ms = (ctx.threshold_minutes as i64).saturating_mul(MIN_MS);
    let rot_cfg = default_rotate_settings();
    let no_send = ctx.env.get("WATCHDOG_NO_SEND").is_some_and(|v| !v.is_empty());
    let (mut mutations, mut alerted, mut pending_mails) = (Vec::new(), Vec::new(), Vec::new());

    for member in &roster.members {
        let role = member.role.as_str();
        if role == "leader" || member.position.eq_ignore_ascii_case("leader")
            || !is_local_seat_in_roster(ctx.project_root, Some(member))
            || roster_mod::is_member_paused(Some(ctx.project_root), member) { continue; }
        let Some(hc_term) = member.hc_term.as_deref().map(str::trim).filter(|t| !t.is_empty() && *t != "—") else { continue };
        let st = snap_ledger.machine.get("members").and_then(|m| m.get(role)).cloned().unwrap_or(Value::Null);
        if st.get("reviveLaunching").and_then(Value::as_bool) == Some(true) || read_rotate_lock(ctx.project_root, role).is_some() { continue; }
        match seat_work_state(ctx, role, hc_term) {
            SeatWorkState::Unknown => continue,
            SeatWorkState::Idle => {
                if st.as_object().is_some_and(|o| STUCK_KEYS.iter().any(|k| o.contains_key(*k))) { mutations.push((role.to_string(), LedgerMutation::Clear)); }
                continue;
            }
            SeatWorkState::Working => {}
        }
        let Ok(Some(snap)) = ctx.terminal_io.get_terminal(hc_term) else { continue };
        if !snap.live || is_role_rotating(ctx.project_root, role, &snap.labels, &rot_cfg, ctx.now_ms, ctx.proc_root).is_some()
            || matches!(snap.labels.get(LIFECYCLE_LABEL).map(String::as_str), Some("rotating" | "rotating_blocked" | "launching" | "booting" | "locked")) { continue; }
        let Ok(raw_screen) = ctx.terminal_io.read_terminal(hc_term) else { continue };
        let hash = normalized_screen_hash(&raw_screen);
        if st.get("stuckRemindHash").and_then(Value::as_str) != Some(hash.as_str()) {
            mutations.push((role.to_string(), LedgerMutation::SetHash(hash)));
            continue;
        }
        if st.get("stuckRemindAlerted").and_then(Value::as_bool) == Some(true) { continue; }
        let elapsed_ms = ctx.now_ms.saturating_sub(st.get("stuckRemindSinceMs").and_then(Value::as_i64).unwrap_or(ctx.now_ms));
        if elapsed_ms < threshold_ms { continue; }
        let last_sub_ms = latest_subtask_write_ms(ctx.project_root, role);
        if last_sub_ms > 0 && ctx.now_ms.saturating_sub(last_sub_ms) < threshold_ms { continue; }

        let mins = elapsed_ms / MIN_MS;
        let (_, eff_argv) = resolve_effective_fg(ctx.proc_root, snap.fg_pid, snap.pid, &snap.fg_argv);
        let cmd_raw = if !eff_argv.is_empty() { eff_argv.join(" ") } else { snap.argv.join(" ") };
        let cmd = if cmd_raw.is_empty() { "(unknown)".into() } else { redact_secrets(&cmd_raw) };
        let tail = redacted_tail_lines(&raw_screen, 12);
        mutations.push((role.to_string(), LedgerMutation::MarkAlerted(
            format!("{role} 席位疑似卡死提醒"), format!("连续 {mins} 分钟画面无实质变化且子任务无写入；命令：{cmd}"),
        )));
        alerted.push(role.to_string());
        if has_leader && !no_send {
            pending_mails.push(OutboundMailRequest {
                project_root: ctx.project_root.to_path_buf(), from: "watchdog".into(), to: "leader".into(),
                body: format!("[from: watchdog] [WATCHDOG 席位卡死提醒] 席位 {role} 已连续 {mins} 分钟画面无实质变化且名下子任务无写入。\n后台/当前命令：{cmd}\n画面最后几行（已脱敏）：\n{tail}\n建议先查看该席位画面确认情况后再决定如何处理（看门狗未执行任何按键或中断）。"),
                mail_type: Some("watchdog_alert".into()), idempotency_key: None, urgent: false,
                session_scoped: false, bound_native_id: None, system_code: Some("stuck_remind".into()),
                bypass_rotate_queue: true, system: true,
            });
        }
    }

    if !mutations.is_empty() {
        let mut fresh = load_ledger(&lp);
        for (role, mut_op) in mutations {
            let st = member_state_mut(&mut fresh.machine, &role);
            match mut_op {
                LedgerMutation::Clear => if let Some(o) = st.as_object_mut() { for k in STUCK_KEYS { o.remove(k); } },
                LedgerMutation::SetHash(hash) => if let Some(o) = st.as_object_mut() {
                    o.insert("stuckRemindHash".into(), Value::String(hash));
                    o.insert("stuckRemindSinceMs".into(), Value::from(ctx.now_ms));
                    o.insert("stuckRemindAlerted".into(), Value::Bool(false));
                },
                LedgerMutation::MarkAlerted(title, detail) => {
                    if let Some(o) = st.as_object_mut() {
                        o.insert("stuckRemindAlerted".into(), Value::Bool(true));
                        o.insert("stuckRemindAlertedAtMs".into(), Value::from(ctx.now_ms));
                    }
                    record_ledger_event(&mut fresh, &title, &detail, ctx.now_ms);
                }
            }
        }
        let _ = save_ledger(&fresh, &lp, Some(ctx.env));
    }
    for req in &pending_mails {
        if ctx.mail_sender.send_mail(req).is_ok() { let _ = ctx.mail_sender.kick_mail(ctx.project_root, "leader"); }
    }
    StuckReminderReport { alerted, skipped_disabled: false }
}
