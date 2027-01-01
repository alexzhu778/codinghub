//! Stage 205-S2 tests: 3-prune, exemptions, transient knock, leader ledger-only, CE#1-5 & r2 fixes.

use codinghub_lifecycle::traits::{
    MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest,
    ReadMailResult, TerminalIo, TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    collect_watchdog_alerts, watchdog_tick, HalfDeadHit, TerminalObservation, WatchdogDeps,
    WatchdogTickContext, S_MODE_MAIL_ALERT_CODES,
};
use codinghub_project::roster::{self, RosterMember};
use codinghub_rpc_types::{CoreRpcError, RotateSettings};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const T0: i64 = 1_768_500_000_000;
const MIN: i64 = 60_000;

struct StubSeats;
impl codinghub_lifecycle::SeatStateSource for StubSeats {
    fn list_seat_states(&self, _: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(vec![]) }
    fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<Value>, CoreRpcError> { Ok(None) }
}
#[derive(Default)]
struct RecMail { sent: Arc<Mutex<Vec<OutboundMailRequest>>> }
impl MailSender for RecMail {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut g = self.sent.lock().unwrap(); g.push(req.clone());
        Ok(OutboundMailResult { mail_id: format!("m-{}", g.len()) })
    }
    fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(Default::default()) }
    fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
}
fn live_snap(role: &str, term: &str, engine: &str) -> TerminalSnapshot {
    TerminalSnapshot { role: role.into(), name: Some(term.into()), hc_term: term.into(),
        address: Some(term.into()), engine: engine.into(), live: true, state: Some("idle".into()), pid: Some(42), fg_pid: Some(42), ..Default::default() }
}
#[derive(Default)]
struct RecTerm { screens: Mutex<HashMap<String, String>>, writes: Mutex<Vec<(String, String)>>, keys: Mutex<Vec<(String, String)>>, fail_enter: Mutex<bool>, fail_write_sup: Mutex<bool>, fail_read: Mutex<bool> }
impl TerminalIo for RecTerm {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(vec![live_snap("leader", "t-leader", "claude"), live_snap("supervisor", "t-sup", "codex")])
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self.list_terminals(Path::new(".")).unwrap().into_iter().find(|s| s.hc_term == term))
    }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> {
        if *self.fail_read.lock().unwrap() { return Err(CoreRpcError::core_unavailable("hc read timeout")); }
        Ok(self.screens.lock().unwrap().get(term).cloned().unwrap_or_default())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        if term == "t-sup" && *self.fail_write_sup.lock().unwrap() { return Err(CoreRpcError::core_unavailable("hc send t-sup 失败 (exit=1): pty write timeout")); }
        self.writes.lock().unwrap().push((term.into(), text.into())); Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.keys.lock().unwrap().push((term.into(), key.into()));
        if *self.fail_enter.lock().unwrap() && key == "enter" { return Err(CoreRpcError::internal("enter failed")); }
        Ok(())
    }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Ok(Default::default()) }
    fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
}
fn wf(p: &Path, body: &str) { if let Some(d) = p.parent() { std::fs::create_dir_all(d).unwrap(); } std::fs::write(p, body).unwrap(); }
fn mtime(p: &Path, ms: i64) {
    let st = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64);
    std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(st).unwrap();
}
fn set_st(root: &Path, role: &str, body: &str, ts: i64) { let p = root.join("work/status").join(format!("{role}.md")); wf(&p, body); mtime(&p, ts); }
fn obs(state: &str, status_ms: Option<i64>) -> TerminalObservation {
    TerminalObservation { state: Some("live".into()), status_present: true, status_state: Some(state.into()), status_ms, pid: Some(42), ..Default::default() }
}
fn new_proj(sup_paused: bool, is_s: bool) -> (tempfile::TempDir, PathBuf, Arc<RecTerm>, Arc<RecMail>) {
    let dir = tempfile::tempdir().unwrap(); let root = dir.path().join("proj");
    std::fs::create_dir_all(root.join("proc")).unwrap();
    let st = if sup_paused { "暂停" } else { "在岗" };
    let hdr = "| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t-leader | s-l | — | — | local | 在岗 | |\n";
    let body = if is_s { format!("mode: S\n# roster\n\n## 成员\n\n{hdr}") }
        else { format!("mode: M\n# roster\n\n## 成员\n\n{hdr}| supervisor | supervisor | codex | t-sup | s-s | — | — | local | {st} | |\n") };
    wf(&root.join("ledger/roster.md"), &body);
    if sup_paused { wf(&root.join("work/status/supervisor.hold"), "paused\n"); }
    (dir, root, Arc::new(RecTerm::default()), Arc::new(RecMail::default()))
}
fn mk_ctx(root: &Path, now: i64, is_s: bool) -> WatchdogTickContext {
    let env = HashMap::from([("CODINGHUB_STATE_FOR_WATCHDOG".into(), "legacy".into()), ("WATCHDOG_NOW_MS".into(), now.to_string()), ("HOME".into(), root.join("home").to_string_lossy().into())]);
    WatchdogTickContext {
        root: root.to_path_buf(), roster: roster::parse_roster(root).unwrap(), is_s_mode: is_s, now_ms: now, env, proc_root: root.join("proc"),
        rotate_settings_path: None, rotate_settings_override: Some(RotateSettings::default()),
        health_probe_log_path: Some(root.join("hp.log")), health_probe_port: Some("7320".into()),
    }
}
fn mk_deps(term: Arc<RecTerm>, mail: Arc<RecMail>, sup_obs: TerminalObservation) -> WatchdogDeps {
    WatchdogDeps {
        get_observation: Some(Arc::new(move |m: &RosterMember| if m.role == "supervisor" { sup_obs.clone() } else { obs("idle", None) })),
        needs_heal: Some(Arc::new(|_, _, _| false)),
        ..WatchdogDeps::new(term, mail, Arc::new(StubSeats))
    }
}

/// J2-1, J2-2, J2-3: 3 pruned patrols emit 0 actions/mails, legacy 对账提醒 row inactive.
#[test]
fn s205_j2_1_2_3_pruned_patrols_and_legacy_reconcile_inactive() {
    let (dir, root, term, mail) = new_proj(false, false);
    wf(&root.join("work/stages/205-demo/contract.md"), "# c\n"); mtime(&root.join("work/stages/205-demo/contract.md"), T0 - 20 * MIN);
    wf(&root.join("work/mail/supervisor/queue/l1.json"), &json!({"id":"l1","from":"leader","to":"supervisor","state":"queued","notifiedAt":T0-40*MIN,"firstNotifiedAt":T0-40*MIN}).to_string());
    set_st(&root, "leader", "🟢 idle\n", T0); set_st(&root, "supervisor", "🟢 idle\n", T0);
    term.screens.lock().unwrap().insert("t-sup".into(), "› stuck draft text\n".into());
    let out = watchdog_tick(&mut mk_ctx(&root, T0, false), &mk_deps(term.clone(), mail.clone(), obs("idle", None)));
    assert!(out.unread.is_none() && mail.sent.lock().unwrap().is_empty() && term.writes.lock().unwrap().is_empty());
    wf(&root.join("work/status/watchdog.md"), "state: normal\n| 时间 | 事件 | 详情 |\n|---|---|---|\n| 2026-01-15 10:00 | supervisor 对账提醒 | 旧 |\n");
    let reg = dir.path().join("projects.json"); wf(&reg, &json!({"version":2,"projects":[{"dir":root.to_string_lossy(),"mode":"M","time":"2026-12-28 00:00:00","registeredAt":"2026-12-28T00:00:00Z","updatedAt":"2026-12-28T00:00:00Z"}]}).to_string());
    assert!(collect_watchdog_alerts(&reg, &HashMap::from([("HOME".into(), root.join("home").to_string_lossy().into())]), T0, term.as_ref()).alerts.is_empty());
}

/// J2-4 & J2-5: paused, quota-exhausted screen (deduped ledger log), waiting_until / ⏳ 1h exempt.
#[test]
fn s205_j2_4_5_exemptions_quota_paused_halfdead_wait() {
    for (case, paused, screen, status_body) in [
        ("quota", false, "You've hit your usage limit\n› \n", "🟡 working\n"),
        ("paused", true, "› \n", "🟡 working\n"),
        ("wait_hourglass", false, "› \n", "⏳ 等待后台\n"),
    ] {
        let (_dir, root, term, mail) = new_proj(paused, false);
        set_st(&root, "leader", "🟢 idle\n", T0); set_st(&root, "supervisor", status_body, T0 - 45 * MIN);
        term.screens.lock().unwrap().insert("t-sup".into(), screen.into());
        let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
        let out = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
        assert!(term.writes.lock().unwrap().is_empty() && mail.sent.lock().unwrap().is_empty() && out.ledger.machine["members"]["supervisor"]["idlePokeAt"].is_null(), "{case}");
        if case == "quota" {
            let _ = watchdog_tick(&mut mk_ctx(&root, T0 + 5 * MIN, false), &deps);
            let md = std::fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
            assert_eq!(md.matches("假闲置豁免（限额耗尽）").count(), 1, "quota exempt must log once:\n{md}");
        }
    }
}

/// J2-6, J2-7, J2-8 & CE#1 (enter fail -> retry enter ONLY -> +10m escalate) & CE#3 (working bounce).
#[test]
fn s205_j2_6_7_8_transient_knock_enter_and_working_bounce() {
    let (_d, root, term, mail) = new_proj(false, false);
    set_st(&root, "leader", "🟢 idle\n", T0); set_st(&root, "supervisor", "🟡 working\n", T0 - 40 * MIN);
    term.screens.lock().unwrap().insert("t-sup".into(), "› \n".into()); *term.fail_enter.lock().unwrap() = true;
    let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
    let o0 = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
    assert!(o0.ledger.machine["members"]["supervisor"]["idlePokeAt"].is_null() && mail.sent.lock().unwrap().is_empty());
    let written = term.writes.lock().unwrap()[0].1.clone();
    term.screens.lock().unwrap().insert("t-sup".into(), format!("› {written}\n"));
    term.writes.lock().unwrap().clear(); term.keys.lock().unwrap().clear();
    let _ = watchdog_tick(&mut mk_ctx(&root, T0 + 2 * MIN, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty() && term.keys.lock().unwrap().as_slice() == &[("t-sup".into(), "enter".into())] && mail.sent.lock().unwrap().is_empty());
    *term.fail_enter.lock().unwrap() = false; term.keys.lock().unwrap().clear();
    let o1 = watchdog_tick(&mut mk_ctx(&root, T0 + 4 * MIN, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty() && term.keys.lock().unwrap().as_slice() == &[("t-sup".into(), "enter".into())] && o1.ledger.machine["members"]["supervisor"]["idlePokeAt"] == json!(T0 + 4 * MIN));
    let o2 = watchdog_tick(&mut mk_ctx(&root, T0 + 6 * MIN, false), &mk_deps(term.clone(), mail.clone(), obs("working", Some(T0 + 5 * MIN))));
    assert_eq!(o2.ledger.machine["members"]["supervisor"]["idlePokeAt"], json!(T0 + 4 * MIN));
    let o3 = watchdog_tick(&mut mk_ctx(&root, T0 + 15 * MIN, false), &deps);
    assert!(mail.sent.lock().unwrap().len() == 1 && mail.sent.lock().unwrap()[0].system_code.as_deref() == Some("false_idle") && o3.ledger.machine["members"]["supervisor"]["idlePokeAlerted"] == json!(true));
    let _ = watchdog_tick(&mut mk_ctx(&root, T0 + 20 * MIN, false), &deps);
    assert_eq!(mail.sent.lock().unwrap().len(), 1);

    // Part B: enter fails across entire 10m window -> escalates once without rewriting text.
    let (_d2, r2, t2, m2) = new_proj(false, false);
    set_st(&r2, "leader", "🟢 idle\n", T0); set_st(&r2, "supervisor", "🟡 working\n", T0 - 40 * MIN);
    t2.screens.lock().unwrap().insert("t-sup".into(), "› \n".into()); *t2.fail_enter.lock().unwrap() = true;
    let deps2 = mk_deps(t2.clone(), m2.clone(), obs("idle", None));
    let _ = watchdog_tick(&mut mk_ctx(&r2, T0, false), &deps2);
    let w2 = t2.writes.lock().unwrap()[0].1.clone();
    t2.screens.lock().unwrap().insert("t-sup".into(), format!("› {w2}\n")); t2.writes.lock().unwrap().clear();
    let _ = watchdog_tick(&mut mk_ctx(&r2, T0 + 11 * MIN, false), &deps2);
    assert!(t2.writes.lock().unwrap().is_empty() && m2.sent.lock().unwrap().len() == 1 && m2.sent.lock().unwrap()[0].to == "leader");
}

/// CE#2 (draft skip -> +10m escalate), Fix#4 (recovery clears idlePokeSkipAt; days later no instant alert), Fix#5 (NO_SEND).
#[test]
fn s205_ce2_draft_recovery_and_no_send() {
    let (_d, root, term, mail) = new_proj(false, false);
    set_st(&root, "leader", "🟢 idle\n", T0); set_st(&root, "supervisor", "🟡 working\n", T0 - 40 * MIN);
    term.screens.lock().unwrap().insert("t-sup".into(), "› user unfinished draft\n".into());
    let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
    let o1 = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty() && o1.ledger.machine["members"]["supervisor"]["idlePokeSkipAt"] == json!(T0));
    set_st(&root, "supervisor", "🟢 idle\n", T0 + 5 * MIN);
    let o_rec = watchdog_tick(&mut mk_ctx(&root, T0 + 6 * MIN, false), &deps);
    assert!(o_rec.ledger.machine["members"]["supervisor"]["idlePokeSkipAt"].is_null());
    let t_later = T0 + 3 * 86_400_000;
    set_st(&root, "leader", "🟢 idle\n", t_later); set_st(&root, "supervisor", "🟡 working\n", t_later - 40 * MIN);
    let _ = watchdog_tick(&mut mk_ctx(&root, t_later, false), &deps);
    assert!(mail.sent.lock().unwrap().is_empty(), "stale skip_at must not cause instant alert days later");
    let _ = watchdog_tick(&mut mk_ctx(&root, t_later + 11 * MIN, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty() && mail.sent.lock().unwrap().len() == 1);

    let (_d2, r2, t2, m2) = new_proj(false, false);
    set_st(&r2, "leader", "🟢 idle\n", T0); set_st(&r2, "supervisor", "🟡 working\n", T0 - 40 * MIN);
    t2.screens.lock().unwrap().insert("t-sup".into(), "› \n".into());
    let mut c2 = mk_ctx(&r2, T0, false); c2.env.insert("WATCHDOG_NO_SEND".into(), "1".into());
    let _ = watchdog_tick(&mut c2, &mk_deps(t2.clone(), m2.clone(), obs("idle", None)));
    let md = std::fs::read_to_string(r2.join("work/status/watchdog.md")).unwrap();
    assert!(!md.contains("已敲"), "WATCHDOG_NO_SEND=1 must not claim knocked:\n{md}");
}

/// B1 (working>120m + draft -> +10m stuck), B2 (working>120m + quota text NOT exempt), J2-11 (leader), CE#5 (S mode).
#[test]
fn s205_j2_9_11_b1_b2_working_leader_and_s_mode() {
    let (_d0, r0, t0, m0) = new_proj(false, false);
    set_st(&r0, "leader", "🟢 idle\n", T0); set_st(&r0, "supervisor", "🟡 working\n", T0 - 130 * MIN);
    t0.screens.lock().unwrap().insert("t-sup".into(), "› user draft while working\n".into());
    let d_w0 = mk_deps(t0.clone(), m0.clone(), obs("working", Some(T0 - 130 * MIN)));
    let _ = watchdog_tick(&mut mk_ctx(&r0, T0, false), &d_w0);
    assert!(t0.writes.lock().unwrap().is_empty() && m0.sent.lock().unwrap().is_empty());
    let o_b1 = watchdog_tick(&mut mk_ctx(&r0, T0 + 11 * MIN, false), &d_w0);
    assert!(t0.writes.lock().unwrap().is_empty() && m0.sent.lock().unwrap().len() == 1 && m0.sent.lock().unwrap()[0].system_code.as_deref() == Some("stuck") && o_b1.ledger.machine["members"]["supervisor"]["st"] == json!("stuck"));

    let (_d1, r1, t1, m1) = new_proj(false, false);
    set_st(&r1, "leader", "🟢 idle\n", T0); set_st(&r1, "supervisor", "🟡 working\n", T0 - 130 * MIN);
    t1.screens.lock().unwrap().insert("t-sup".into(), "rg output: error quota reached in test\n› \n".into());
    let d_w1 = mk_deps(t1.clone(), m1.clone(), obs("working", Some(T0 - 130 * MIN)));
    let o1 = watchdog_tick(&mut mk_ctx(&r1, T0, false), &d_w1);
    assert!(t1.writes.lock().unwrap().len() == 1 && t1.keys.lock().unwrap().as_slice() == &[("t-sup".into(), "enter".into())] && m1.sent.lock().unwrap().is_empty() && o1.ledger.machine["members"]["supervisor"]["st"] == json!("inquiry"));
    let _ = watchdog_tick(&mut mk_ctx(&r1, T0 + 11 * MIN, false), &d_w1);
    assert!(m1.sent.lock().unwrap().len() == 1 && m1.sent.lock().unwrap()[0].system_code.as_deref() == Some("stuck"));

    let (_d2, r2, t2, m2) = new_proj(false, false);
    set_st(&r2, "leader", "🟡 working\n", T0 - 40 * MIN); set_st(&r2, "supervisor", "🟢 idle\n", T0);
    let deps2 = mk_deps(t2.clone(), m2.clone(), obs("idle", None));
    let _ = watchdog_tick(&mut mk_ctx(&r2, T0, false), &deps2);
    assert!(t2.writes.lock().unwrap().is_empty() && m2.sent.lock().unwrap().is_empty() && std::fs::read_to_string(r2.join("work/status/watchdog.md")).unwrap().contains("leader 疑似假闲置"));
    set_st(&r2, "leader", "🟢 idle\n", T0 + 2 * MIN);
    let _ = watchdog_tick(&mut mk_ctx(&r2, T0 + 3 * MIN, false), &deps2);
    assert!(std::fs::read_to_string(r2.join("work/status/watchdog.md")).unwrap().contains("假闲置告警解除") && !S_MODE_MAIL_ALERT_CODES.contains(&"reconcile"));
    let (_d3, r3, t3, m3) = new_proj(false, true);
    set_st(&r3, "leader", "🟡 working\n", T0 - 40 * MIN);
    let _ = watchdog_tick(&mut mk_ctx(&r3, T0, true), &mk_deps(t3.clone(), m3.clone(), obs("idle", None)));
    assert!(t3.writes.lock().unwrap().is_empty() && m3.sent.lock().unwrap().is_empty());
}

/// CE#4 (pre-upgrade legacy inquiry / idlePokeAt on first tick) + J2-4 halfDeadKey exemption.
#[test]
fn s205_ce4_legacy_state_first_tick_and_halfdead_exempt() {
    let (_d1, r1, t1, m1) = new_proj(false, false);
    set_st(&r1, "leader", "🟢 idle\n", T0); set_st(&r1, "supervisor", "🟡 working\n", T0 - 50 * MIN);
    let leg = json!({"members":{"supervisor":{"st":"normal","idlePokeAt":T0-12*MIN,"idlePokeActivityMs":T0-50*MIN,"idlePokeLetterId":"legacy-mail-1","idlePokeAlerted":false}}});
    wf(&r1.join("work/status/watchdog.md"), &format!("state: normal\n<!-- machine\n{leg}\n-->\n"));
    let _ = watchdog_tick(&mut mk_ctx(&r1, T0, false), &mk_deps(t1.clone(), m1.clone(), obs("idle", None)));
    assert!(t1.writes.lock().unwrap().is_empty() && m1.sent.lock().unwrap().len() == 1 && m1.sent.lock().unwrap()[0].system_code.as_deref() == Some("false_idle"));

    let (_d2, r2, t2, m2) = new_proj(false, false);
    set_st(&r2, "leader", "🟢 idle\n", T0); set_st(&r2, "supervisor", "🟡 working\n", T0 - 140 * MIN);
    let leg2 = json!({"members":{"supervisor":{"st":"inquiry","inquiryAt":T0-15*MIN,"inquiryStatusMs":T0-140*MIN,"inquiryActivityMs":T0-140*MIN,"halfDeadKey":"hd|hd","halfDeadAlertAt":T0-MIN}}});
    wf(&r2.join("work/status/watchdog.md"), &format!("state: normal\n<!-- machine\n{leg2}\n-->\n"));
    t2.screens.lock().unwrap().insert("t-sup".into(), "half dead screen\n".into());
    let mut deps2 = mk_deps(t2.clone(), m2.clone(), obs("working", Some(T0 - 140 * MIN)));
    deps2.half_dead_match = Some(Arc::new(|eng, _| if eng == "codex" { Some(HalfDeadHit { matched: true, pattern: "hd".into(), line: "hd".into() }) } else { None }));
    let o2 = watchdog_tick(&mut mk_ctx(&r2, T0, false), &deps2);
    assert!(t2.writes.lock().unwrap().is_empty() && !m2.sent.lock().unwrap().iter().any(|m| m.system_code.as_deref() == Some("stuck")) && o2.ledger.machine["members"]["supervisor"]["st"] == json!("inquiry"));
}

fn registry_for(dir: &Path, root: &Path) -> PathBuf {
    let reg = dir.join("projects.json");
    wf(&reg, &json!({"version":2,"projects":[{"dir":root.to_string_lossy(),"mode":"M","time":"2026-12-28 00:00:00","registeredAt":"2026-12-28T00:00:00Z","updatedAt":"2026-12-28T00:00:00Z"}]}).to_string());
    reg
}
fn new_proj_claude() -> (tempfile::TempDir, PathBuf, Arc<RecTerm>, Arc<RecMail>) {
    let (dir, root, term, mail) = new_proj(false, false);
    let p = root.join("ledger/roster.md");
    let s = std::fs::read_to_string(&p).unwrap().replace("| supervisor | supervisor | codex |", "| supervisor | supervisor | claude |");
    wf(&p, &s);
    (dir, root, term, mail)
}

/// Stage 205 r3 F2: write_terminal Err must enter the 10m skip-escalation path
/// (exactly one watchdog_alert) and dedupe the transient-knock failure ledger row
/// so a real top-bar alert survives 45m.
#[test]
fn s205_r3_f2_write_err_escalates_once_and_keeps_topbar_alert() {
    let (dir, root, term, mail) = new_proj(false, false);
    set_st(&root, "leader", "🟡 working\n", T0 - 135 * MIN);
    set_st(&root, "supervisor", "🟡 working\n", T0 - 135 * MIN);
    term.screens.lock().unwrap().insert("t-leader".into(), "› \n".into());
    term.screens.lock().unwrap().insert("t-sup".into(), "› \n".into());
    *term.fail_write_sup.lock().unwrap() = true;
    let deps = WatchdogDeps {
        get_observation: Some(Arc::new(|m: &RosterMember| if m.role == "leader" || m.role == "supervisor" { obs("working", Some(T0 - 135 * MIN)) } else { obs("idle", None) })),
        needs_heal: Some(Arc::new(|_, _, _| false)),
        ..WatchdogDeps::new(term.clone(), mail.clone(), Arc::new(StubSeats))
    };
    let reg = registry_for(dir.path(), &root);
    let env = HashMap::from([("HOME".into(), root.join("home").to_string_lossy().into())]);
    let o0 = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
    assert_eq!(o0.ledger.machine["members"]["leader"]["st"], json!("stuck"), "leader working>120m sets stuck at T0");
    assert_eq!(collect_watchdog_alerts(&reg, &env, T0, term.as_ref()).alerts.len(), 1, "leader stuck lights top bar at T0");
    let mut last = o0;
    for k in 1..=9 {
        last = watchdog_tick(&mut mk_ctx(&root, T0 + k * 5 * MIN, false), &deps);
        if k == 2 {
            assert_eq!(last.ledger.machine["members"]["supervisor"]["st"], json!("stuck"), "supervisor must escalate to stuck by +10m");
            assert_eq!(mail.sent.lock().unwrap().len(), 1, "exactly one watchdog_alert by +10m");
        }
    }
    assert_eq!(mail.sent.lock().unwrap().len(), 1, "no extra alert across 9 ticks: {:?}", mail.sent.lock().unwrap().len());
    assert_eq!(mail.sent.lock().unwrap()[0].to, "leader");
    assert_eq!(mail.sent.lock().unwrap()[0].system_code.as_deref(), Some("stuck"));
    let md = std::fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
    assert_eq!(md.matches("终端瞬时敲门失败").count(), 1, "transient knock failure row must be logged once only:\n{md}");
    assert_eq!(collect_watchdog_alerts(&reg, &env, T0 + 45 * MIN, term.as_ref()).alerts.len(), 1, "top bar alert must stay lit at +45m:\n{md}");
}

/// Stage 205 r3 F3-A: 26-line human draft (first line scrolled out of the old 24-line
/// window) must never be written/enter-ed; skip then escalate to leader in 10m.
#[test]
fn s205_r3_f3a_long_multiline_draft_not_poked() {
    let (_d, root, term, mail) = new_proj_claude();
    set_st(&root, "leader", "🟢 idle\n", T0);
    set_st(&root, "supervisor", "🟡 working\n", T0 - 45 * MIN);
    let mut draft = String::from("❯ 人类正在撰写第 1 行超长草稿\n");
    for i in 2..=26 { draft.push_str(&format!("  草稿续行第 {i} 行（尚未按回车发送）\n")); }
    draft.push_str("────────────────────────────\n");
    term.screens.lock().unwrap().insert("t-sup".into(), draft);
    let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
    let o0 = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty(), "must not write reminder into human draft");
    assert!(term.keys.lock().unwrap().is_empty(), "must not press enter on human draft");
    assert_eq!(o0.ledger.machine["members"]["supervisor"]["idlePokeSkipAt"], json!(T0));
    assert!(mail.sent.lock().unwrap().is_empty());
    let _ = watchdog_tick(&mut mk_ctx(&root, T0 + 10 * MIN, false), &deps);
    assert!(term.writes.lock().unwrap().is_empty() && term.keys.lock().unwrap().is_empty());
    assert_eq!(mail.sent.lock().unwrap().len(), 1, "skip must escalate false_idle to leader at +10m");
    assert_eq!(mail.sent.lock().unwrap()[0].system_code.as_deref(), Some("false_idle"));
}

/// Stage 205 r3 F3-B: read_terminal Err or unrecognizable/covered screen must fail closed
/// (no write/enter), then escalate to leader in 10m.
#[test]
fn s205_r3_f3b_read_error_or_unrecognized_screen_not_poked() {
    for case in ["read_err", "no_prompt"] {
        let (_d, root, term, mail) = new_proj(false, false);
        set_st(&root, "leader", "🟢 idle\n", T0);
        set_st(&root, "supervisor", "🟡 working\n", T0 - 45 * MIN);
        if case == "read_err" {
            *term.fail_read.lock().unwrap() = true;
        } else {
            term.screens.lock().unwrap().insert("t-sup".into(), "⚠ full-screen dialog covering composer\nselect an option to continue\n".into());
        }
        let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
        let o0 = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
        assert!(term.writes.lock().unwrap().is_empty(), "{case}: must not write");
        assert!(term.keys.lock().unwrap().is_empty(), "{case}: must not press enter");
        assert_eq!(o0.ledger.machine["members"]["supervisor"]["idlePokeSkipAt"], json!(T0), "{case}");
        assert!(mail.sent.lock().unwrap().is_empty(), "{case}");
        let _ = watchdog_tick(&mut mk_ctx(&root, T0 + 10 * MIN, false), &deps);
        assert_eq!(mail.sent.lock().unwrap().len(), 1, "{case}: skip must escalate false_idle to leader at +10m");
        assert_eq!(mail.sent.lock().unwrap()[0].system_code.as_deref(), Some("false_idle"), "{case}");
    }
}

/// Stage 205 r3: read_screen_pair `ready` and `placeholder` (dim hint text) both count
/// as an empty input box and are allowed to knock; draft/unknown/read-error are not.
#[test]
fn s205_r3_f3_whitelist_ready_and_placeholder_both_knock() {
    for (label, screen) in [
        ("ready", "────────\n❯ \n────────\n"),
        ("placeholder", "────────\n❯ Type your message\n────────\n"),
    ] {
        let (_d, root, term, mail) = new_proj_claude();
        set_st(&root, "leader", "🟢 idle\n", T0);
        set_st(&root, "supervisor", "🟡 working\n", T0 - 45 * MIN);
        term.screens.lock().unwrap().insert("t-sup".into(), screen.into());
        let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
        let o = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
        assert_eq!(term.writes.lock().unwrap().len(), 1, "{label}: must knock empty input box");
        assert_eq!(term.keys.lock().unwrap().as_slice(), &[("t-sup".into(), "enter".into())], "{label}: must press enter");
        assert_eq!(o.ledger.machine["members"]["supervisor"]["idlePokeAt"], json!(T0), "{label}: must enter Sent path");
        assert!(mail.sent.lock().unwrap().is_empty(), "{label}");
    }
}

#[test]
fn s214_i628_wrapped_80col_draft_and_four_negatives() {
    // Helper: trigger enter-fail on tick 0 so pokePendingLine is recorded, then place `draft_screen` on tick 1
    let run_case = |draft_screen: &str| -> (Vec<(String, String)>, Vec<(String, String)>, Value) {
        let (_d, root, term, mail) = new_proj(false, false);
        set_st(&root, "leader", "🟢 idle\n", T0);
        set_st(&root, "supervisor", "🟡 working\n", T0 - 40 * MIN);
        term.screens.lock().unwrap().insert("t-sup".into(), "› \n".into());
        *term.fail_enter.lock().unwrap() = true;
        let deps = mk_deps(term.clone(), mail.clone(), obs("idle", None));
        let _ = watchdog_tick(&mut mk_ctx(&root, T0, false), &deps);
        let written = term.writes.lock().unwrap()[0].1.clone();
        let screen = draft_screen.replace("{WRITTEN}", &written);
        term.screens.lock().unwrap().insert("t-sup".into(), screen);
        term.writes.lock().unwrap().clear();
        term.keys.lock().unwrap().clear();
        *term.fail_enter.lock().unwrap() = false;
        let o1 = watchdog_tick(&mut mk_ctx(&root, T0 + 2 * MIN, false), &deps);
        (term.keys.lock().unwrap().clone(), term.writes.lock().unwrap().clone(), o1.ledger.machine["members"]["supervisor"].clone())
    };
    // Positive: 80-col wrapped draft (newline + leading spaces inside inquiry) -> sends enter, clears pokePendingLine
    let (_d0, r0, t0, m0) = new_proj(false, false);
    set_st(&r0, "leader", "🟢 idle\n", T0);
    set_st(&r0, "supervisor", "🟡 working\n", T0 - 40 * MIN);
    t0.screens.lock().unwrap().insert("t-sup".into(), "› \n".into());
    *t0.fail_enter.lock().unwrap() = true;
    let d0 = mk_deps(t0.clone(), m0.clone(), obs("idle", None));
    let _ = watchdog_tick(&mut mk_ctx(&r0, T0, false), &d0);
    let w0 = t0.writes.lock().unwrap()[0].1.clone();
    // Break mid-CJK sentence with real 2-space TUI continuation indent (no space before comma)
    let split_at = w0.find('，').or_else(|| w0.char_indices().nth(w0.chars().count() / 2).map(|(i, _)| i)).unwrap();
    let wrapped = format!("› {}\n  {}\n", &w0[..split_at], &w0[split_at..]);
    t0.screens.lock().unwrap().insert("t-sup".into(), wrapped);
    t0.writes.lock().unwrap().clear();
    t0.keys.lock().unwrap().clear();
    *t0.fail_enter.lock().unwrap() = false;
    let o_pos = watchdog_tick(&mut mk_ctx(&r0, T0 + 2 * MIN, false), &d0);
    assert_eq!(t0.keys.lock().unwrap().as_slice(), &[("t-sup".into(), "enter".into())], "wrapped 80-col CJK draft must send enter");
    assert!(t0.writes.lock().unwrap().is_empty(), "must not rewrite draft");
    assert!(o_pos.ledger.machine["members"]["supervisor"]["pokePendingLine"].is_null());

    // Negative 1: human wrote their own draft -> zero enter, zero write
    let (k1, w1, _) = run_case("› 先看下 roster\n");
    assert!(k1.is_empty() && w1.is_empty(), "neg1 human draft: k={k1:?} w={w1:?}");
    // Negative 2: human appended extra word -> zero enter, zero write
    let (k2, w2, _) = run_case("› {WRITTEN} 等等\n");
    assert!(k2.is_empty() && w2.is_empty(), "neg2 extra word: k={k2:?} w={w2:?}");
    // Negative 3: truncated half-sentence -> zero enter, zero write
    let (k3, w3, _) = run_case("› [看门狗] 请检查\n");
    assert!(k3.is_empty() && w3.is_empty(), "neg3 truncated: k={k3:?} w={w3:?}");
    // Negative 4: empty input box (ready) -> clears stale pokePendingLine (never bare-enter on empty box)
    let (k4, w4, st4) = run_case("› \n");
    assert!(st4["pokePendingLine"].is_null() && !w4.is_empty() && k4.len() == 1, "neg4 empty box re-sends fresh inquiry, not bare enter: k={k4:?} w={w4:?}");
}
