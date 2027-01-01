//! Stage 205-S3 round 2: J3 ladder, quota guard, C1943 counterexamples.
use codinghub_mail::channel::{ChannelContext, ChannelMeta, ChannelOutcome, ChannelProbe, MailChannel};
use codinghub_mail::config::EngineMailConfig;
use codinghub_mail::constants::{mark_letters_notified_with_ladder, MarkNotifiedOpts};
use codinghub_mail::flow::{build_courier_ctx, run_courier_tick, CourierCtx, CourierCtxOpts};
use codinghub_mail::hc::HcResult;
use codinghub_mail::mail::{enqueue_mail, list_queue, read_mail, read_mail_log_entries, transition_mail, EnqueueMailRequest};
use codinghub_mail::steps::confirm::{notification_window, notification_window_needs_idle, read_stuck_ledger, NotificationLane, NotificationWindowOpts, OscWriteResult, ReminderOutcome, ReminderRequest};
use codinghub_mail::steps::dispatch::RegisteredChannel;
use codinghub_mail::steps::identity::TerminalBreakerStore;
use codinghub_mail::steps::screen::{ScreenPair, ScreenRec};
use codinghub_mail::steps::unread_ladder::{escalate_overdue_unread_mail, evaluate_ladder, is_letter_remind_due, is_quota_exhausted_screen, ladder_timings, pre_remind_guard, remind_stage_plan, LadderDecision, LadderTimings, NotifyMarkMode, UNREAD_ESCALATE_LEADER_MS, UNREAD_REMIND_STEP1_MS, UNREAD_REMIND_STEP2_MS};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
const T0: i64 = 1_700_000_000_000;
const M: i64 = 60_000;
static NEXT: AtomicI64 = AtomicI64::new(0);
fn tmp_project() -> TempDir {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("ledger")).unwrap();
    fs::write(tmp.path().join("ledger/roster.md"), "# 名册\n\nmode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t0 |  |  |  | local | active |  |\n| supervisor2 | supervisor | claude | t1 |  |  |  | local | active |  |\n").unwrap();
    tmp
}
fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
fn map_of(v: Value) -> Map<String, Value> { v.as_object().cloned().unwrap_or_default() }
fn add_letter(root: &Path, to: &str, fields: Value) -> String {
    let seq = NEXT.fetch_add(1, Ordering::SeqCst);
    let res = enqueue_mail(root, &EnqueueMailRequest { from: "leader".into(), to: to.into(), msg_type: Some("task".into()), signed: format!("[from: leader] s205-{seq}"), now: Some(T0 + seq), ..Default::default() }).unwrap();
    if !map_of(fields.clone()).is_empty() { transition_mail(root, to, &res.id, map_of(fields), None).unwrap(); }
    res.id
}
fn sp(err: Option<&str>, state: &str, plain: &str) -> ScreenPair {
    ScreenPair { error: err.map(str::to_string), plain: plain.into(), ansi: None, rec: ScreenRec { state: state.into(), draft_text: String::new(), typed: false, mode: "plain".into() }, why: None }
}
fn ok_osc() -> OscWriteResult { OscWriteResult { ok: true, pid: Some(42), via: Some("osc7501".into()), reason: None } }
fn ok_rem(via: &str) -> ReminderOutcome { ReminderOutcome { ok: true, via: via.into(), term: Some("t0".into()), osc: Some(true), osc_reason: None } }
fn nw(root: &Path, role: &str, now: i64, env: &BTreeMap<String, String>, idle: Option<bool>) -> bool { notification_window(root, role, now, env, None, &NotificationWindowOpts { idle, ..Default::default() }).open }
fn reason_at(root: &Path, role: &str, now: i64, env: &BTreeMap<String, String>, idle: Option<bool>) -> Option<String> { notification_window(root, role, now, env, None, &NotificationWindowOpts { idle, ..Default::default() }).reason }
fn needs_idle(root: &Path, role: &str, now: i64, env: &BTreeMap<String, String>) -> bool { notification_window_needs_idle(root, role, now, env, Some(&NotificationLane::Untargeted), &NotificationWindowOpts::default()) }
fn mark(root: &Path, role: &str, id: &str, now: i64, nid: &str, mode: NotifyMarkMode) {
    let l = read_mail(root, role, id).unwrap();
    mark_letters_notified_with_ladder(root, role, &[l], &MarkNotifiedOpts { notification_id: nid, now_ms: now, via: "pty", term: "t1", engine: "claude", queued: false, log_reason: None }, mode);
}
#[test]
fn s205_j3_ladder_matrix_and_env_timings() {
    let env = BTreeMap::new();
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({}));
    assert!(nw(t.path(), "supervisor2", T0, &env, None));
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})); add_letter(t.path(), "supervisor2", json!({}));
    assert!(!nw(t.path(), "supervisor2", T0 + 2 * M - 1, &env, Some(true)) && !needs_idle(t.path(), "supervisor2", T0 + 2 * M - 1, &env));
    assert!(nw(t.path(), "supervisor2", T0 + 2 * M, &env, Some(true)) && needs_idle(t.path(), "supervisor2", T0 + 2 * M, &env));
    for idle in [None, Some(false)] {
        let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1}));
        assert_eq!(reason_at(t.path(), "supervisor2", T0 + 10 * M, &env, idle).as_deref(), Some("notified_recent"));
        assert_eq!(reason_at(t.path(), "supervisor2", T0 + 90 * M, &env, idle).as_deref(), Some("notified_unread"));
        assert!(!needs_idle(t.path(), "supervisor2", T0 + 10 * M - 1, &env));
    }
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1}));
    assert!(!nw(t.path(), "supervisor2", T0 + 10 * M - 1, &env, Some(true)) && nw(t.path(), "supervisor2", T0 + 10 * M, &env, Some(true)));
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 + 10 * M, "firstNotifiedAt": T0, "notificationCount": 2, "unreadRemindStage": 10}));
    assert!(nw(t.path(), "supervisor2", T0 + 30 * M, &env, Some(true)) && !nw(t.path(), "supervisor2", T0 + 30 * M - 1, &env, Some(true)));
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 3, "unreadRemindStage": 30}));
    assert_eq!(reason_at(t.path(), "supervisor2", T0 + 30 * M, &env, Some(true)).as_deref(), Some("notified_unread"));
    let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 2, "unreadEscalatedAt": T0 + 1}));
    assert!(!nw(t.path(), "supervisor2", T0 + 100 * M, &env, Some(true)));
    add_letter(t.path(), "supervisor2", json!({}));
    assert!(nw(t.path(), "supervisor2", T0 + 100 * M, &env, None));
    assert_eq!((UNREAD_REMIND_STEP1_MS, UNREAD_REMIND_STEP2_MS, UNREAD_ESCALATE_LEADER_MS), (600_000, 1_800_000, 5_400_000));
    let env2 = env_of(&[("MAIL_NOTIFY_REMIND_MS", "1000"), ("MAIL_UNREAD_REMIND_STEP2_MS", "3000"), ("MAIL_UNREAD_ESCALATE_MS", "6000"), ("MAIL_NEW_ARRIVAL_COALESCE_MS", "500")]);
    assert_eq!(ladder_timings(&env2), LadderTimings { step1_ms: 1000, step2_ms: 3000, escalate_ms: 6000, coalesce_ms: 500 });
    assert_eq!(ladder_timings(&env_of(&[("MAIL_NOTIFY_REMIND_MS", "1000")])).step2_ms, 3000);
}
#[test]
fn s205_quota_and_fail_closed_guard_real_shape() {
    for p in ["you've hit your usage limit", "you've hit your limit", "you have exhausted your quota", "quota reached", "prepaid balance is insufficient", "insufficient_quota", "usage limit reached"] {
        assert!(is_quota_exhausted_screen(&format!("x\n\x1b[31m{}\x1b[0m", p.to_uppercase())), "{p}");
    }
    let mut old = String::from("you've hit your usage limit\n"); for i in 0..10 { old.push_str(&format!("l{i}\n")); }
    assert!(!is_quota_exhausted_screen(&old));
    assert!(is_quota_exhausted_screen("ok\x1b]0;t\x1b\\ok\nyou've hit your limit"), "ST consumes backslash");
    let tmp = tmp_project(); add_letter(tmp.path(), "supervisor2", json!({"notifiedAt": T0, "notificationCount": 1}));
    let ready = |_t: &str, _e: &str| sp(None, "ready", "");
    let g = |term: &str, seat: bool, scr: ScreenPair, full: Option<&str>| pre_remind_guard(tmp.path(), "supervisor2", term, "claude", seat, &|_t, _e| scr.clone(), &|_| full.map(str::to_string));
    assert_eq!(g("t1", false, sp(None, "ready", ""), Some("x\nyou've hit your usage limit")).as_deref(), Some("quota_exhausted"));
    assert_eq!(g("t1", false, sp(None, "ready", ""), None).as_deref(), Some("full_screen_unavailable"));
    assert_eq!(g("t1", false, sp(None, "ready", ""), Some("ok")), None);
    assert_eq!(g("", false, sp(None, "ready", ""), None).as_deref(), Some("term_unknown"));
    assert_eq!(g("t1", false, sp(Some("read_failed"), "ready", ""), None).as_deref(), Some("screen_error"));
    for st in ["gone", "unknown", "busy", "covered"] { assert_eq!(g("t1", false, sp(None, st, ""), None), Some(format!("screen_{st}"))); }
    assert_eq!(g("t1", true, sp(None, "ready", ""), None).as_deref(), Some("blocked"));
    assert_eq!(g("t1", false, sp(None, "draft", "d"), None).as_deref(), Some("draft"));
    assert_eq!(g("t1", false, sp(None, "blocked", ""), None).as_deref(), Some("blocked"));
    let _ = ready;
}
#[test]
fn s205_ce1_crash_restart_two_bounds_write_fail_and_same_first_batch() {
    let overdue = json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 1});
    // (a) pending + leader alert exists -> no resend, promote ledger, mark letter
    let t = tmp_project(); let a = add_letter(t.path(), "supervisor2", overdue.clone());
    enqueue_mail(t.path(), &EnqueueMailRequest { from: "watchdog".into(), to: "leader".into(), msg_type: Some("mail_stuck".into()), system: true, signed: format!("[from: watchdog] [WATCHDOG 未读超时] supervisor2 {a}"), now: Some(T0), ..Default::default() }).unwrap();
    fs::create_dir_all(t.path().join("work/status")).unwrap();
    fs::write(t.path().join("work/status/mail-stuck.json"), json!({"v":1,"reminders":[{"key":"k","event":"unread_escalated_pending","role":"supervisor2","reason":"unread_90m","ids":[a],"at":T0-1,"via":"leader"}]}).to_string()).unwrap();
    let n = Arc::new(Mutex::new(0usize)); let c = n.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!(*n.lock().unwrap(), 0); assert_eq!(out.escalated.len(), 1); assert_eq!(read_stuck_ledger(t.path()).reminders[0].event, "unread_escalated");
    assert!(read_mail(t.path(), "supervisor2", &a).unwrap()["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0);
    // (b) pending + no alert -> resend exactly once
    let t = tmp_project(); let b = add_letter(t.path(), "supervisor2", overdue.clone());
    fs::create_dir_all(t.path().join("work/status")).unwrap();
    fs::write(t.path().join("work/status/mail-stuck.json"), json!({"v":1,"reminders":[{"key":"k","event":"unread_escalated_pending","role":"supervisor2","reason":"unread_90m","ids":[b],"at":T0-1,"via":"leader"}]}).to_string()).unwrap();
    let n = Arc::new(Mutex::new(0usize)); let c = n.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!((*n.lock().unwrap(), out.escalated.len()), (1, 1));
    // (c) same firstNotifiedAt split batches -> second letter gets its own alert
    let t = tmp_project(); let a = add_letter(t.path(), "supervisor2", overdue.clone());
    let n = Arc::new(Mutex::new(0usize)); let c = n.clone();
    escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    let b = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 - 99 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 1}));
    let out = escalate_overdue_unread_mail(t.path(), T0 + 1, &BTreeMap::new(), |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!(*n.lock().unwrap(), 2); assert_eq!(out.escalated, vec![("supervisor2".to_string(), b.clone())]);
    assert!(read_mail(t.path(), "supervisor2", &a).unwrap()["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0);
    // (d) ledger write failure -> zero send_reminder calls
    let t = tmp_project(); let d = add_letter(t.path(), "supervisor2", overdue.clone());
    fs::create_dir_all(t.path().join("work/status/mail-stuck.json")).unwrap();
    let n = Arc::new(Mutex::new(0usize)); let c = n.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!(*n.lock().unwrap(), 0); assert!(!out.errors.is_empty());
    assert!(read_mail(t.path(), "supervisor2", &d).unwrap().get("unreadEscalatedAt").is_none());
}
struct MockChan { calls: Arc<Mutex<Vec<String>>> }
impl MailChannel for MockChan {
    fn meta(&self) -> ChannelMeta { ChannelMeta { name: "pty", needs: &[] } }
    fn probe(&self, _c: &ChannelContext) -> ChannelProbe { ChannelProbe::available() }
    fn deliver(&self, c: &ChannelContext) -> ChannelOutcome { self.calls.lock().unwrap().push(c.payload.clone()); ChannelOutcome::delivered("pty", None) }
    fn idle(&self, _c: &ChannelContext) -> Option<bool> { Some(true) }
}
#[test]
fn s205_ce2_real_tick_mixed_escalated_saturated_old_and_new() {
    let tmp = tmp_project(); let now = Arc::new(AtomicI64::new(T0)); let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let a = add_letter(tmp.path(), "supervisor2", json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 2, "unreadEscalatedAt": T0 - 90 * M}));
    let b = add_letter(tmp.path(), "supervisor2", json!({"notifiedAt": T0 - 10 * M, "firstNotifiedAt": T0 - 40 * M, "notificationCount": 3, "unreadRemindStage": 30}));
    let _d = add_letter(tmp.path(), "supervisor2", json!({"notifiedAt": T0 - 5 * M, "firstNotifiedAt": T0 - 5 * M, "notificationCount": 1}));
    let c = add_letter(tmp.path(), "supervisor2", json!({}));
    let mut reg = BTreeMap::new(); reg.insert("pty".to_string(), RegisteredChannel { channel: Arc::new(MockChan { calls: Arc::clone(&calls) }), default_params: Map::new(), spool_cleaner: None });
    let now_c = Arc::clone(&now);
    let ctx = build_courier_ctx(CourierCtxOpts {
        root: Some(tmp.path().to_path_buf()), hc: Some(Arc::new(|args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or(""); let term = args.get(1).cloned().unwrap_or_else(|| "t1".into());
            let out = if cmd == "get" { json!({"name": term, "address": term, "state": "live", "agent": "claude", "status": {"state": "idle"}, "labels": {}}).to_string() } else if cmd == "read" { json!({"text": "──────────────\n❯ \n──────────────\n", "complete": true}).to_string() } else { "ok".into() };
            HcResult { status: 0, out, err: String::new(), error: None }
        })), hc_timeout_ms: Some(1_000), hc_write_timeout_ms: Some(1_000), log: None, breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))), paste: None,
        now: Some(Arc::new(move || now_c.load(Ordering::SeqCst))), sleep: Some(Arc::new(|_| {})), mail_stuck_remind: None, channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_| Some(EngineMailConfig { channels: vec!["pty".into()], retry_wait_ms: 50, max_fail_rounds: 1, ..Default::default() }))),
        get_seat_state: Arc::new(|_| None), saw_typed_input: Arc::new(|_, _| false), gate_set_phase: Arc::new(|_, _, _| {}), rotating_state_safe: Arc::new(|_, _, _| None), env: Some(HashMap::new()),
    });
    let t1 = run_courier_tick(&ctx); assert!(t1.roles.iter().any(|r| r.outcome == "notified"), "{t1:?}");
    let rc = read_mail(tmp.path(), "supervisor2", &c).unwrap(); let rb = read_mail(tmp.path(), "supervisor2", &b).unwrap(); let ra = read_mail(tmp.path(), "supervisor2", &a).unwrap();
    assert_eq!((rc["notificationCount"].as_u64(), rc.get("unreadRemindStage")), (Some(1), None));
    assert_eq!((rb["notificationCount"].as_u64(), rb["unreadRemindStage"].as_u64(), rb["notifiedAt"].as_i64()), (Some(3), Some(30), Some(T0 - 10 * M)));
    assert_eq!((ra["notificationCount"].as_u64(), ra["notifiedAt"].as_i64()), (Some(2), Some(T0 - 100 * M)));
    assert_eq!(calls.lock().unwrap().len(), 1);
    let _ = b; let _ = a;
    now.store(T0 + 10 * M, Ordering::SeqCst); let t2 = run_courier_tick(&ctx); assert!(t2.roles.iter().any(|r| r.outcome == "notified"), "{t2:?}");
    let rc = read_mail(tmp.path(), "supervisor2", &c).unwrap(); assert_eq!((rc["notificationCount"].as_u64(), rc["unreadRemindStage"].as_u64()), (Some(2), Some(10)));
    let rem = read_mail_log_entries(tmp.path(), "supervisor2"); assert!(rem.iter().any(|e| e.event == "reminded" && e.id == c && e.reason.starts_with("unread_10m:")));
    assert_eq!(calls.lock().unwrap().len(), 2);
    now.store(T0 + 30 * M, Ordering::SeqCst); let t3 = run_courier_tick(&ctx); assert!(t3.roles.iter().any(|r| r.outcome == "notified"), "{t3:?}");
    let rc = read_mail(tmp.path(), "supervisor2", &c).unwrap(); assert_eq!((rc["notificationCount"].as_u64(), rc["unreadRemindStage"].as_u64()), (Some(3), Some(30)));
    let log = read_mail_log_entries(tmp.path(), "supervisor2");
    assert!(log.iter().any(|e| e.event == "reminded" && e.id == c && e.reason.starts_with("unread_30m:")));
    assert!(!log.iter().any(|e| e.event == "reminded" && (e.id == a || e.id == b)), "{log:?}");
    let rb = read_mail(tmp.path(), "supervisor2", &b).unwrap(); assert_eq!(rb["notificationCount"].as_u64(), Some(3));
    assert_eq!(calls.lock().unwrap().len(), 3);
}
#[test]
fn s205_ce3_read_concurrency_and_toctou_patch() {
    let t = tmp_project(); let id = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})); transition_mail(t.path(), "supervisor2", &id, map_of(json!({"state": "delivered"})), Some("delivered")).unwrap();
    let res = pre_remind_guard(t.path(), "supervisor2", "t1", "claude", false, &|_t, _e| sp(None, "ready", ""), &|_| None);
    assert_eq!(res.as_deref(), Some("mail_read")); assert!(list_queue(t.path(), "supervisor2").is_empty());
    // 90m send happens then letter is read before marking -> delivered untouched, no unread_escalated log
    let t = tmp_project(); let id = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 1}));
    let root = t.path().to_path_buf(); let lid = id.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_req: &ReminderRequest| {
        transition_mail(&root, "supervisor2", &lid, map_of(json!({"state": "delivered"})), Some("delivered")).unwrap();
        ok_rem("leader")
    }, |_t: &str, _m: &str| ok_osc());
    let rec = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!(rec["state"], "delivered"); assert!(rec.get("unreadEscalatedAt").is_none());
    assert!(out.escalated.is_empty()); assert!(!read_mail_log_entries(t.path(), "supervisor2").iter().any(|e| e.event == "unread_escalated"));
    let _ = req_ids(&out);
}
fn req_ids(o: &codinghub_mail::steps::unread_ladder::EscalationOutcome) -> Vec<String> { o.reminders.iter().flat_map(|r| r.ids.clone()).collect() }
#[test]
fn s205_ce4_legacy_dual_and_leader_watchdog() {
    let t = tmp_project(); let mut ids = Vec::new();
    for _ in 0..3 { ids.push(add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 - 100 * M, "notificationCount": 3}))); }
    let calls = Arc::new(Mutex::new(Vec::<ReminderRequest>::new())); let c = calls.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |r: &ReminderRequest| { c.lock().unwrap().push(r.clone()); ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!(calls.lock().unwrap().len(), 1); assert_eq!(calls.lock().unwrap()[0].ids.len(), 3); assert_eq!(out.escalated.len(), 3);
    for id in &ids { let r = read_mail(t.path(), "supervisor2", id).unwrap(); assert_eq!((r["state"].as_str(), r["unreadEscalatedAt"].as_i64()), (Some("queued"), Some(T0))); }
    assert!(t.path().join("work/mail/supervisor2/dead").read_dir().unwrap().next().is_none());
    escalate_overdue_unread_mail(t.path(), T0 + 1, &BTreeMap::new(), |r: &ReminderRequest| { c.lock().unwrap().push(r.clone()); ok_rem("leader") }, |_t: &str, _m: &str| ok_osc());
    assert_eq!(calls.lock().unwrap().len(), 1, "second tick sends zero"); let t = tmp_project(); let lid = add_letter(t.path(), "leader", json!({"notifiedAt": T0 - 100 * M, "notificationCount": 3}));
    let osc = Arc::new(Mutex::new(Vec::<String>::new())); let o = osc.clone(); let n = Arc::new(Mutex::new(0usize)); let nn = n.clone();
    let out = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), |_r: &ReminderRequest| { *nn.lock().unwrap() += 1; ok_rem("leader") }, |t: &str, m: &str| { o.lock().unwrap().push(format!("{t}:{m}")); ok_osc() });
    assert_eq!((*n.lock().unwrap(), list_queue(t.path(), "leader").len()), (0, 1)); assert_eq!(out.escalated, vec![("leader".to_string(), lid)]);
    let wd = fs::read_to_string(t.path().join("work/status/watchdog.md")).unwrap(); assert!(wd.contains("mail_stuck") && wd.contains("leader")); assert!(osc.lock().unwrap().iter().any(|s| s.starts_with("t0:")));
    // (b) legacy letter missing notificationCount walks 10m then 30m without deadlock
    let t = tmp_project(); let env = BTreeMap::new(); let tt = ladder_timings(&env);
    let id = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0}));
    let l = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert!(!is_letter_remind_due(&l, T0 + 10 * M - 1, tt) && is_letter_remind_due(&l, T0 + 10 * M, tt));
    mark(t.path(), "supervisor2", &id, T0 + 10 * M, "n1", NotifyMarkMode::LadderRemind(tt));
    let l1 = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((l1["notificationCount"].as_u64(), l1["unreadRemindStage"].as_u64()), (Some(2), Some(10)));
    assert!(!is_letter_remind_due(&l1, T0 + 30 * M - 1, tt) && is_letter_remind_due(&l1, T0 + 30 * M, tt));
    mark(t.path(), "supervisor2", &id, T0 + 30 * M, "n2", NotifyMarkMode::LadderRemind(tt));
    let l2 = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((l2["notificationCount"].as_u64(), l2["unreadRemindStage"].as_u64()), (Some(3), Some(30)));
}
#[test]
fn s205_mode_ctx_env_and_plan_consistency() {
    let env = env_of(&[("MAIL_NOTIFY_REMIND_MS", "1000"), ("MAIL_UNREAD_REMIND_STEP2_MS", "3000")]);
    let tt = ladder_timings(&env); let t = tmp_project();
    let id = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1}));
    assert!(!nw(t.path(), "supervisor2", T0 + 999, &env, Some(true)) && nw(t.path(), "supervisor2", T0 + 1000, &env, Some(true)));
    let p10 = remind_stage_plan(T0 + 1000, T0, 1, 0, tt); assert_eq!((p10.tag, p10.stage, p10.count), ("unread_10m", 10, 2));
    mark(t.path(), "supervisor2", &id, T0 + 1000, "n1", NotifyMarkMode::LadderRemind(tt));
    let l = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((l["notificationCount"].as_u64(), l["unreadRemindStage"].as_u64()), (Some(2), Some(10)));
    assert!(!is_letter_remind_due(&l, T0 + 2999, tt) && is_letter_remind_due(&l, T0 + 3000, tt));
    let p30 = remind_stage_plan(T0 + 3000, T0, 2, 10, tt); assert_eq!((p30.tag, p30.stage, p30.count), ("unread_30m", 30, 3));
    mark(t.path(), "supervisor2", &id, T0 + 3000, "n2", NotifyMarkMode::LadderRemind(tt));
    let l = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((l["notificationCount"].as_u64(), l["unreadRemindStage"].as_u64()), (Some(3), Some(30)));
    let direct = evaluate_ladder(&[json!({"notifiedAt": T0, "notificationCount": 1})], T0 + 1000, &env, Some(true), &Default::default());
    assert_eq!(direct, LadderDecision::Open);
    // Default/NewOnly do not write stage or reminded log; escalated letters untouched in all modes
    let t2 = tmp_project(); let a = add_letter(t2.path(), "supervisor2", json!({}));
    mark(t2.path(), "supervisor2", &a, T0, "n1", NotifyMarkMode::Default);
    mark(t2.path(), "supervisor2", &a, T0 + 1000, "n2", NotifyMarkMode::Default);
    let ra = read_mail(t2.path(), "supervisor2", &a).unwrap(); assert_eq!(ra["notificationCount"].as_u64(), Some(2)); assert!(ra.get("unreadRemindStage").is_none());
    assert!(!read_mail_log_entries(t2.path(), "supervisor2").iter().any(|e| e.event == "reminded"));
    let e = add_letter(t2.path(), "supervisor2", json!({"notifiedAt": T0, "notificationCount": 2, "unreadEscalatedAt": T0 + 1}));
    mark(t2.path(), "supervisor2", &e, T0 + 10 * M, "n3", NotifyMarkMode::LadderRemind(tt));
    let re = read_mail(t2.path(), "supervisor2", &e).unwrap(); assert_eq!(re["notificationCount"].as_u64(), Some(2)); assert!(re.get("unreadRemindStage").is_none());
    let n0 = add_letter(t2.path(), "supervisor2", json!({}));
    mark(t2.path(), "supervisor2", &n0, T0, "n4", NotifyMarkMode::NewOnly);
    mark(t2.path(), "supervisor2", &n0, T0 + 1, "n5", NotifyMarkMode::NewOnly);
    assert_eq!(read_mail(t2.path(), "supervisor2", &n0).unwrap()["notificationCount"].as_u64(), Some(1));
}
#[test]
fn s205_same_seat_10m_cooldown_and_90m_unaffected() {
    let env = BTreeMap::new(); let t = tmp_project(); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 + 10 * M, "firstNotifiedAt": T0 + 10 * M, "notificationCount": 1})); assert!(!nw(t.path(), "supervisor2", T0 + 10 * M, &env, Some(true)) && !nw(t.path(), "supervisor2", T0 + 20 * M - 1, &env, Some(true)) && nw(t.path(), "supervisor2", T0 + 20 * M, &env, Some(true)));
    let t = tmp_project(); let a = add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})); add_letter(t.path(), "supervisor2", json!({"notifiedAt": T0 + 89 * M, "firstNotifiedAt": T0 + 89 * M, "notificationCount": 1})); let n = Arc::new(Mutex::new(0usize)); let c = n.clone(); let out = escalate_overdue_unread_mail(t.path(), T0 + 90 * M, &env, |_r: &ReminderRequest| { *c.lock().unwrap() += 1; ok_rem("leader") }, |_t: &str, _m: &str| ok_osc()); assert_eq!((*n.lock().unwrap(), out.escalated), (1, vec![("supervisor2".to_string(), a.clone())])); assert!(read_mail(t.path(), "supervisor2", &a).unwrap()["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0);
}

/// Stage 205 r3 F1-A: first notify ok -> +10m remind fails 3 rounds -> escalated;
/// +90m/+150m must still alert leader exactly once, keeping the letter in queue/.
struct FlakyChan { fail: AtomicBool, calls: AtomicUsize }
impl MailChannel for FlakyChan {
    fn meta(&self) -> ChannelMeta { ChannelMeta { name: "pty", needs: &[] } }
    fn probe(&self, _c: &ChannelContext) -> ChannelProbe { ChannelProbe::available() }
    fn deliver(&self, c: &ChannelContext) -> ChannelOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) && c.role.as_deref() == Some("supervisor2") { ChannelOutcome::failed("pty", "paste_verify_failed") } else { ChannelOutcome::delivered("pty", None) }
    }
    fn idle(&self, _c: &ChannelContext) -> Option<bool> { Some(true) }
}
fn flaky_ctx(root: &Path, chan: Arc<FlakyChan>, now: Arc<AtomicI64>) -> CourierCtx {
    let mut reg = BTreeMap::new();
    reg.insert("pty".to_string(), RegisteredChannel { channel: chan, default_params: Map::new(), spool_cleaner: None });
    let now_c = now.clone();
    build_courier_ctx(CourierCtxOpts {
        root: Some(root.to_path_buf()),
        hc: Some(Arc::new(|args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            let term = args.get(1).cloned().unwrap_or_else(|| "t1".into());
            let out = if cmd == "get" { json!({"name": term, "address": term, "state": "live", "agent": "claude", "status": {"state": "idle"}, "labels": {}}).to_string() }
                else if cmd == "read" { json!({"text": "──────────────\n❯ \n──────────────\n", "complete": true}).to_string() }
                else { "ok".into() };
            HcResult { status: 0, out, err: String::new(), error: None }
        })),
        hc_timeout_ms: Some(1_000), hc_write_timeout_ms: Some(1_000), log: None,
        breaker: Some(Arc::new(Mutex::new(TerminalBreakerStore::default()))), paste: None,
        now: Some(Arc::new(move || now_c.load(Ordering::SeqCst))), sleep: Some(Arc::new(|_| {})),
        mail_stuck_remind: None, channel_registry: Some(Arc::new(reg)),
        mail_spec_override: Some(Arc::new(|_| Some(EngineMailConfig { channels: vec!["pty".into()], retry_wait_ms: 1_000, max_fail_rounds: 3, ..Default::default() }))),
        get_seat_state: Arc::new(|_| None), saw_typed_input: Arc::new(|_, _| false), gate_set_phase: Arc::new(|_, _, _| {}),
        rotating_state_safe: Arc::new(|_, _, _| None), env: Some(HashMap::new()),
    })
}
fn no_dead(t: &TempDir, role: &str) -> bool {
    t.path().join("work/mail").join(role).join("dead").read_dir().map(|mut d| d.next().is_none()).unwrap_or(true)
}
fn mail_stuck_count(t: &TempDir, role: &str) -> usize {
    ["queue", "delivered", "dead"].iter().map(|d| {
        let p = t.path().join("work/mail").join(role).join(d);
        std::fs::read_dir(p).map(|rd| rd.flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json") && std::fs::read_to_string(e.path()).map(|s| s.contains("\"mail_stuck\"")).unwrap_or(false)).count()).unwrap_or(0)
    }).sum()
}
#[test]
fn s205_r3_f1a_escalated_after_notify_still_alerts_leader_once() {
    let t = tmp_project();
    let chan = Arc::new(FlakyChan { fail: AtomicBool::new(false), calls: AtomicUsize::new(0) });
    let now = Arc::new(AtomicI64::new(T0));
    let ctx = flaky_ctx(t.path(), chan.clone(), now.clone());
    let id = add_letter(t.path(), "supervisor2", json!({}));
    let r0 = run_courier_tick(&ctx);
    assert!(r0.roles.iter().any(|r| r.role == "supervisor2" && r.outcome == "notified"), "{r0:?}");
    let n = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((n["notifiedAt"].as_i64(), n["state"].as_str()), (Some(T0), Some("queued")), "{n}");
    chan.fail.store(true, Ordering::SeqCst);
    for step in 0..3 { now.store(T0 + 10 * M + step * 5_000, Ordering::SeqCst); let _ = run_courier_tick(&ctx); }
    let e = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((e["state"].as_str(), e["notifiedAt"].as_i64()), (Some("escalated"), Some(T0)), "{e}");
    for (mins, want) in [(30, 0), (90, 1), (150, 1)] { now.store(T0 + mins * M, Ordering::SeqCst); let _ = run_courier_tick(&ctx); assert_eq!(mail_stuck_count(&t, "leader"), want, "mail_stuck alerts after +{mins}m"); }
    assert_eq!(list_queue(t.path(), "supervisor2").len(), 1, "original letter must stay in queue/");
    let esc = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert!(esc["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0, "{esc}");
    assert!(no_dead(&t, "supervisor2"), "unread letter must never move to dead/");
    now.store(T0 + 160 * M, Ordering::SeqCst); let _ = run_courier_tick(&ctx);
    assert_eq!(mail_stuck_count(&t, "leader"), 1, "no duplicate alert after +150m");
}
#[test]
fn s205_r3_f1b_send_uncertain_after_notify_still_alerts_leader_once() {
    let t = tmp_project();
    let chan = Arc::new(FlakyChan { fail: AtomicBool::new(true), calls: AtomicUsize::new(0) });
    let now = Arc::new(AtomicI64::new(T0 + 10 * M));
    let ctx = flaky_ctx(t.path(), chan, now.clone());
    let id = add_letter(t.path(), "supervisor2", json!({}));
    transition_mail(t.path(), "supervisor2", &id, map_of(json!({"state": "sending", "holdReason": "send_uncertain", "holdSince": T0, "notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})), None).unwrap();
    for (mins, want) in [(10, 0), (90, 1), (150, 1)] { now.store(T0 + mins * M, Ordering::SeqCst); let _ = run_courier_tick(&ctx); assert_eq!(mail_stuck_count(&t, "leader"), want, "mail_stuck alerts after +{mins}m"); }
    assert_eq!(list_queue(t.path(), "supervisor2").len(), 1, "original letter must stay in queue/");
    let esc = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert!(esc["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0, "{esc}");
    assert!(no_dead(&t, "supervisor2"), "unread letter must never move to dead/");
    now.store(T0 + 160 * M, Ordering::SeqCst); let _ = run_courier_tick(&ctx);
    assert_eq!(mail_stuck_count(&t, "leader"), 1, "no duplicate alert");

    // F1-B2: state=="sending" with holdReason null (e.g. breaker open -> recover_in_flight skipped) must also alert at +90m.
    let t2 = tmp_project();
    let now2 = Arc::new(AtomicI64::new(T0 + 10 * M));
    let ctx2 = flaky_ctx(t2.path(), Arc::new(FlakyChan { fail: AtomicBool::new(true), calls: AtomicUsize::new(0) }), now2.clone());
    let id2 = add_letter(t2.path(), "supervisor2", json!({}));
    transition_mail(t2.path(), "supervisor2", &id2, map_of(json!({"state": "sending", "holdReason": Value::Null, "notifiedAt": T0, "firstNotifiedAt": T0, "notificationCount": 1})), None).unwrap();
    for (mins, want) in [(90, 1), (150, 1)] { now2.store(T0 + mins * M, Ordering::SeqCst); let _ = run_courier_tick(&ctx2); assert_eq!(mail_stuck_count(&t2, "leader"), want, "sending/no-holdReason alert after +{mins}m"); }
    assert_eq!(list_queue(t2.path(), "supervisor2").len(), 1, "sending letter must stay in queue/");
    let esc2 = read_mail(t2.path(), "supervisor2", &id2).unwrap();
    assert!(esc2["unreadEscalatedAt"].as_i64().unwrap_or(0) > 0, "{esc2}");
    assert!(no_dead(&t2, "supervisor2"), "sending letter must never move to dead/");
}

#[test]
fn s215_i652_i667_normalize_and_session_change_ladder_cleanup() {
    use codinghub_mail::mail::{normalize_native_id, reset_seat_notifications_on_session_change};
    // I-652 S2: "?" normalizes to None (does not match "?" == "?").
    assert_eq!(normalize_native_id(Some("?")), None);
    assert_eq!(normalize_native_id(Some("  ?  ")), None);
    assert_eq!(normalize_native_id(Some("—")), None);
    assert_eq!(normalize_native_id(Some("sess-1")).as_deref(), Some("sess-1"));

    let t = tmp_project();
    let a = add_letter(t.path(), "supervisor2", json!({
        "notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 3,
        "unreadRemindStage": 30, "unreadEscalatedAt": T0 - 10 * M
    }));
    let b_other = add_letter(t.path(), "leader", json!({
        "notifiedAt": T0 - 100 * M, "unreadRemindStage": 30, "unreadEscalatedAt": T0 - 10 * M
    }));
    fs::create_dir_all(t.path().join("work/status")).unwrap();
    let seed_ledger = json!({
        "v": 1,
        "reminders": [
            {"key": "k1", "event": "unread_escalated", "role": "supervisor2", "reason": "unread_90m", "ids": [a], "at": T0 - 10 * M, "via": "leader"},
            {"key": "k2", "event": "unread_escalated", "role": "leader", "reason": "unread_90m", "ids": [b_other], "at": T0 - 10 * M, "via": "human"}
        ]
    });
    fs::write(t.path().join("work/status/mail-stuck.json"), seed_ledger.to_string()).unwrap();

    // Non-rotate (revive: cancel_session_scoped = false) MUST NOT clear ladder or mail-stuck.json.
    let _ = reset_seat_notifications_on_session_change(
        t.path(), "supervisor2", Some("?"), Some("?"), Some(T0), false, "revive",
    );
    let r_rev = read_mail(t.path(), "supervisor2", &a).unwrap();
    assert_eq!(r_rev["unreadRemindStage"].as_u64(), Some(30));
    assert_eq!(r_rev["unreadEscalatedAt"].as_i64(), Some(T0 - 10 * M));
    assert_eq!(read_stuck_ledger(t.path()).reminders.len(), 2);

    // Rotate (cancel_session_scoped = true) MUST clear this seat's ladder and ONLY this seat's ledger entry.
    let t2 = tmp_project();
    let a2 = add_letter(t2.path(), "supervisor2", json!({
        "notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 3,
        "unreadRemindStage": 30, "unreadEscalatedAt": T0 - 10 * M
    }));
    let b2 = add_letter(t2.path(), "leader", json!({
        "notifiedAt": T0 - 100 * M, "unreadRemindStage": 30, "unreadEscalatedAt": T0 - 10 * M
    }));
    fs::create_dir_all(t2.path().join("work/status")).unwrap();
    fs::write(t2.path().join("work/status/mail-stuck.json"), json!({
        "v": 1,
        "reminders": [
            {"key": "k1", "event": "unread_escalated", "role": "supervisor2", "reason": "unread_90m", "ids": [a2], "at": T0 - 10 * M, "via": "leader"},
            {"key": "k2", "event": "unread_escalated", "role": "leader", "reason": "unread_90m", "ids": [b2], "at": T0 - 10 * M, "via": "human"}
        ]
    }).to_string()).unwrap();
    let _ = reset_seat_notifications_on_session_change(
        t2.path(), "supervisor2", Some("?"), Some("?"), Some(T0), true, "rotate",
    );
    let r_rot = read_mail(t2.path(), "supervisor2", &a2).unwrap();
    assert!(r_rot["unreadRemindStage"].is_null(), "{r_rot}");
    assert!(r_rot["unreadEscalatedAt"].is_null(), "{r_rot}");
    let led = read_stuck_ledger(t2.path());
    assert_eq!(led.reminders.len(), 1);
    assert_eq!(led.reminders[0].role, "leader");
    assert_eq!(led.reminders[0].ids, vec![b2]);
}

#[test]
fn s215_i627_recovery_osc_format_admin_and_exact_dedupe() {
    use codinghub_mail::constants::stuck_timings;
    use codinghub_mail::mail_admin::{requeue_mail, retry_mail};
    use codinghub_mail::steps::confirm::{advance_stuck_letters_with_osc, format_stuck_when};
    use codinghub_rpc_types::caller::VerifiedCaller;

    // ②: format_stuck_when for unread_* says inbox; non-unread says dead-letter.
    assert!(format_stuck_when("unread_90m", None).contains("信仍在收件箱"));
    assert!(format_stuck_when("unread_90m", Some(90 * M)).contains("信仍在收件箱"));
    assert!(format_stuck_when("unhandled", None).contains("死信盒"));

    // ②: confirm.rs OSC retry skips unread_* entries even with osc=Some(false).
    let t = tmp_project();
    fs::create_dir_all(t.path().join("work/status")).unwrap();
    fs::write(t.path().join("work/status/mail-stuck.json"), json!({
        "v": 1,
        "reminders": [{"key": "k|u|1", "event": "unread_escalated", "role": "leader", "reason": "unread_90m", "ids": ["000001"], "at": T0, "via": "human", "term": "t0", "osc": false}]
    }).to_string()).unwrap();
    let osc_calls = Arc::new(AtomicUsize::new(0));
    let oc = osc_calls.clone();
    let _ = advance_stuck_letters_with_osc(
        t.path(), T0 + 60_000, stuck_timings(&BTreeMap::new()), &BTreeMap::new(),
        |_r| ok_rem("human"), Some(move |_t: &str, _m: &str| { oc.fetch_add(1, Ordering::SeqCst); ok_osc() }),
    );
    assert_eq!(osc_calls.load(Ordering::SeqCst), 0, "OSC retry must skip unread_*");

    // ② + ⑤: crash recovery sets osc=Some(true) and does NOT match wrong role or substring ID.
    let t = tmp_project();
    let overdue = json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 1});
    let id = add_letter(t.path(), "supervisor2", overdue);
    // Write a leader mail alert for a DIFFERENT role with a SUPERSTRING id.
    enqueue_mail(t.path(), &EnqueueMailRequest {
        from: "watchdog".into(), to: "leader".into(), msg_type: Some("mail_stuck".into()), system: true,
        signed: format!("[from: watchdog] [WATCHDOG 未读超时] supervisor20 {id}9"), now: Some(T0), ..Default::default()
    }).unwrap();
    fs::create_dir_all(t.path().join("work/status")).unwrap();
    fs::write(t.path().join("work/status/mail-stuck.json"), json!({
        "v": 1,
        "reminders": [{"key": "k", "event": "unread_escalated_pending", "role": "supervisor2", "reason": "unread_90m", "ids": [id], "at": T0 - 1, "via": "leader"}]
    }).to_string()).unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let sc = sent.clone();
    let _ = escalate_overdue_unread_mail(t.path(), T0, &BTreeMap::new(), move |_| { sc.fetch_add(1, Ordering::SeqCst); ok_rem("leader") }, |_, _| ok_osc());
    assert_eq!(sent.load(Ordering::SeqCst), 1, "wrong role/substring id must NOT suppress alert");

    // Now test exact match crash recovery promotes with osc=Some(true) and sends 0 duplicates.
    let t2 = tmp_project();
    let id2 = add_letter(t2.path(), "supervisor2", json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 1}));
    enqueue_mail(t2.path(), &EnqueueMailRequest {
        from: "watchdog".into(), to: "leader".into(), msg_type: Some("mail_stuck".into()), system: true,
        signed: format!("[from: watchdog] [WATCHDOG 未读超时] supervisor2 {id2}"), now: Some(T0), ..Default::default()
    }).unwrap();
    fs::create_dir_all(t2.path().join("work/status")).unwrap();
    fs::write(t2.path().join("work/status/mail-stuck.json"), json!({
        "v": 1,
        "reminders": [{"key": "k", "event": "unread_escalated_pending", "role": "supervisor2", "reason": "unread_90m", "ids": [id2], "at": T0 - 1, "via": "leader"}]
    }).to_string()).unwrap();
    let sent2 = Arc::new(AtomicUsize::new(0));
    let sc2 = sent2.clone();
    let _ = escalate_overdue_unread_mail(t2.path(), T0, &BTreeMap::new(), move |_| { sc2.fetch_add(1, Ordering::SeqCst); ok_rem("leader") }, |_, _| ok_osc());
    assert_eq!(sent2.load(Ordering::SeqCst), 0);
    assert_eq!(read_stuck_ledger(t2.path()).reminders[0].osc, Some(true));

    // ③: retry_mail and requeue_mail clear unreadRemindStage & unreadEscalatedAt.
    let t3 = tmp_project();
    let caller = VerifiedCaller {
        seat: Some("leader".into()), position: Some("leader".into()), is_host_human: false,
        is_subcli: false, subcli_job: None, subcli_name: None, hc_term: Some("t0".into()),
        cwd: t3.path().to_path_buf(), project_root: Some(t3.path().to_path_buf()),
        is_external: false, source: "test".into(), pid: Some(100), lang: Some("zh".into()),
    };
    let r1 = add_letter(t3.path(), "supervisor2", json!({"notifiedAt": T0, "unreadRemindStage": 10, "unreadEscalatedAt": T0 + 1}));
    let res1 = retry_mail(t3.path(), "supervisor2", &r1, Some(&caller), Some(T0 + 2)).unwrap();
    assert!(res1.ok);
    let rec1 = read_mail(t3.path(), "supervisor2", &r1).unwrap();
    assert!(rec1["unreadRemindStage"].is_null() && rec1["unreadEscalatedAt"].is_null(), "{rec1}");

    let r2 = add_letter(t3.path(), "supervisor2", json!({"notifiedAt": T0, "unreadRemindStage": 30, "unreadEscalatedAt": T0 + 1}));
    transition_mail(t3.path(), "supervisor2", &r2, map_of(json!({"state": "dead", "deadReason": "unhandled"})), Some("dead")).unwrap();
    let res2 = requeue_mail(t3.path(), "supervisor2", &r2, Some(&caller), Some(T0 + 3), None).unwrap();
    assert!(res2.ok);
    let rec2 = read_mail(t3.path(), "supervisor2", &r2).unwrap();
    assert!(rec2["unreadRemindStage"].is_null() && rec2["unreadEscalatedAt"].is_null(), "{rec2}");
}

#[test]
fn s215_i635_collapsed_restore_deletes_stash_and_mismatch_keeps_card() {
    use codinghub_mail::courier::{build_courier_ctx, recover_in_flight, CourierCtxOpts};
    use codinghub_mail::hc::HcResult;
    use codinghub_mail::pty_lock::PasteOutcome;
    use codinghub_mail::steps::stash::{list_stashes, read_stash, stash_draft, update_stash_meta};
    use std::sync::Arc;

    let long_draft = (1..=35).map(|i| format!("draft line {i}")).collect::<Vec<_>>().join("\n");
    let make_ctx = |root: &Path, after_paste_box: &'static str| {
        let pasted = Arc::new(AtomicBool::new(false));
        let pasted_hc = Arc::clone(&pasted);
        let pasted_p = Arc::clone(&pasted);
        let hc: codinghub_mail::steps::identity::HcExecFn = Arc::new(move |args: &[String], _ms: u64| {
            let cmd = args.first().map(String::as_str).unwrap_or("");
            if cmd == "get" {
                HcResult {
                    status: 0,
                    out: json!({"name":"t1","address":"t1","state":"live","agent":"claude","status":{"state":"idle","app":"claude"},"labels":{}}).to_string(),
                    err: String::new(),
                    error: None,
                }
            } else {
                let row = if pasted_hc.load(Ordering::SeqCst) { after_paste_box } else { "❯ " };
                HcResult {
                    status: 0,
                    out: json!({"text": format!("──────────────\n{row}\n──────────────\n")}).to_string(),
                    err: String::new(),
                    error: None,
                }
            }
        });
        let paste = Arc::new(move |_term: &str, text: &str| {
            pasted_p.store(true, Ordering::SeqCst);
            PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: text.len(), cols: 120, rows: 40 }
        });
        build_courier_ctx(CourierCtxOpts {
            root: Some(root.to_path_buf()),
            hc: Some(hc),
            hc_timeout_ms: Some(1_000),
            hc_write_timeout_ms: Some(1_000),
            log: None,
            breaker: None,
            paste: Some(paste),
            now: Some({ let clk = Arc::new(AtomicI64::new(1_700_000_010_000)); Arc::new(move || clk.fetch_add(500, Ordering::SeqCst)) }),
            sleep: Some(Arc::new(|_| {})),
            mail_stuck_remind: None,
            channel_registry: None,
            mail_spec_override: None,
            get_seat_state: Arc::new(|_| None),
            saw_typed_input: Arc::new(|_, _| false),
            gate_set_phase: Arc::new(|_, _, _| {}),
            rotating_state_safe: Arc::new(|_, _, _| None),
            env: None,
        })
    };

    // Positive: 35-line draft restored as collapsed `[Pasted text #1 +34 lines]` -> stash deleted.
    {
        let tmp = tmp_project();
        let sid = stash_draft(
            tmp.path(), "supervisor2", Some("t1"), &long_draft,
            Some("L-fold"), Some("claude"), 1_700_000_000_000, Some(true),
        ).unwrap();
        let mut patch = Map::new();
        patch.insert("state".into(), json!("pending_restore"));
        assert!(update_stash_meta(tmp.path(), "supervisor2", &sid, &patch));
        let out = recover_in_flight(&make_ctx(tmp.path(), "❯ [Pasted text #1 +34 lines]"));
        assert!(out.restored.contains(&sid), "collapsed restore must succeed: {out:?}");
        assert!(list_stashes(tmp.path(), "supervisor2").is_empty(), "stash must be deleted after collapsed restore");
    }

    // Negative: verification mismatch -> stash kept and transitioned to state="card" (no draft loss).
    {
        let tmp = tmp_project();
        let sid = stash_draft(
            tmp.path(), "supervisor2", Some("t1"), &long_draft,
            Some("L-mismatch"), Some("claude"), 1_700_000_000_000, Some(true),
        ).unwrap();
        let mut patch = Map::new();
        patch.insert("state".into(), json!("pending_restore"));
        assert!(update_stash_meta(tmp.path(), "supervisor2", &sid, &patch));
        let out = recover_in_flight(&make_ctx(tmp.path(), "❯ unrelated text"));
        assert!(out.carded.contains(&sid), "mismatch must turn into card: {out:?}");
        let kept = read_stash(tmp.path(), "supervisor2", &sid).expect("stash must be kept on mismatch");
        assert_eq!(kept.meta.state, "card");
        assert_eq!(kept.text, long_draft);
    }
}

#[test]
fn s215_i673_protocol_sanitize_metric_redacts_and_preserves_benign() {
    use codinghub_mail::protocol::{build_protocol_message, ProtocolMessageOpts};
    let tmp = tmp_project();
    let run = |metric: &str| build_protocol_message(&ProtocolMessageOpts { root: tmp.path(), from_role: "watchdog", to_role: "leader", msg_type: Some("watchdog_alert"), code: Some("blocked"), role: Some("supervisor"), metric: Some(metric), ..Default::default() }).unwrap().signed;
    let s1 = run("sk-proj-123456 user_abcdef12 token=secret999");
    assert!(s1.contains("[REDACTED]") && !s1.contains("sk-proj-123456") && !s1.contains("user_abcdef12") && !s1.contains("secret999"), "{s1}");
    for ok in ["tokens: 120k", "上下文 85%", "Trust this folder?", "请确认授权"] { assert!(run(ok).contains(ok), "{ok}"); }
}

#[test]
fn s215_i652_rotate_rewalks_full_10m_30m_90m_ladder() {
    use codinghub_mail::mail::reset_seat_notifications_on_session_change;
    let env = BTreeMap::new();
    let seed = json!({"notifiedAt": T0 - 100 * M, "firstNotifiedAt": T0 - 100 * M, "notificationCount": 3, "unreadRemindStage": 30, "unreadEscalatedAt": T0 - 10 * M});
    let t = tmp_project();
    let id = add_letter(t.path(), "supervisor2", seed.clone());
    let _ = reset_seat_notifications_on_session_change(t.path(), "supervisor2", Some("s1"), Some("s1"), Some(T0), false, "revive");
    let r = read_mail(t.path(), "supervisor2", &id).unwrap();
    assert_eq!((r["notificationCount"].as_u64(), r["firstNotifiedAt"].as_i64()), (Some(3), Some(T0 - 100 * M)));
    let t2 = tmp_project();
    let id2 = add_letter(t2.path(), "supervisor2", seed);
    let _ = reset_seat_notifications_on_session_change(t2.path(), "supervisor2", Some("s1"), Some("s2"), Some(T0), true, "rotate");
    let t_new = T0 + 1_000;
    mark(t2.path(), "supervisor2", &id2, t_new, "n-new-1", NotifyMarkMode::Default);
    let m1 = read_mail(t2.path(), "supervisor2", &id2).unwrap();
    assert_eq!((m1["notificationCount"].as_u64(), m1["firstNotifiedAt"].as_i64()), (Some(1), Some(t_new)));
    assert!(nw(t2.path(), "supervisor2", t_new + 10 * M, &env, Some(true)));
    mark(t2.path(), "supervisor2", &id2, t_new + 10 * M, "n-new-2", NotifyMarkMode::LadderRemind(ladder_timings(&env)));
    assert_eq!(read_mail(t2.path(), "supervisor2", &id2).unwrap()["unreadRemindStage"].as_u64(), Some(10));
    assert!(nw(t2.path(), "supervisor2", t_new + 30 * M, &env, Some(true)));
    mark(t2.path(), "supervisor2", &id2, t_new + 30 * M, "n-new-3", NotifyMarkMode::LadderRemind(ladder_timings(&env)));
    assert_eq!(read_mail(t2.path(), "supervisor2", &id2).unwrap()["unreadRemindStage"].as_u64(), Some(30));
    let sent = Arc::new(AtomicUsize::new(0)); let sc = sent.clone();
    let esc = escalate_overdue_unread_mail(t2.path(), t_new + 90 * M, &env, &|req: &ReminderRequest| { if req.role == "supervisor2" { sc.fetch_add(1, Ordering::SeqCst); } ok_rem("mail") }, &|_: &str, _: &str| ok_osc());
    assert_eq!((esc.escalated.len(), sent.load(Ordering::SeqCst)), (1, 1));
}
