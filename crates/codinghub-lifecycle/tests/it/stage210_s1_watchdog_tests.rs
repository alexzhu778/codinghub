//! Stage 210-S1 integration tests covering watchdog five-in-one fixes:
//! I-650 (no trust auto-answer), I-648 (empty shell recovery guard + 3-in-5m
//! heal circuit breaker), I-651 S-4 (codex rollout FD priority C1-C3),
//! I-652 S3 (working > 120m rotating guard), and I-652 S4 (custom proc_root).

use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    lookup_native_id_default, watchdog_tick, HealOutcome, LookupNativeIdRequest, WatchdogDeps,
    WatchdogTickContext,
};
use codinghub_lifecycle::{MailSender, SeatStateSource, TerminalIo};
use codinghub_project::roster;
use codinghub_rpc_types::CoreRpcError;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const T0: i64 = 1_767_243_600_000;
const MIN_MS: i64 = 60_000;

#[derive(Default, Clone)]
struct FakeMail {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
}
impl MailSender for FakeMail {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut g = self.sent.lock().unwrap();
        g.push(req.clone());
        Ok(OutboundMailResult { mail_id: format!("m-{}", g.len()) })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

#[derive(Clone)]
struct FakeTerm {
    snaps: Arc<Mutex<Vec<TerminalSnapshot>>>,
    keys: Arc<Mutex<Vec<String>>>,
}
impl FakeTerm {
    fn new(snaps: Vec<TerminalSnapshot>) -> Self {
        Self { snaps: Arc::new(Mutex::new(snaps)), keys: Arc::new(Mutex::new(Vec::new())) }
    }
    fn set_snaps(&self, snaps: Vec<TerminalSnapshot>) {
        *self.snaps.lock().unwrap() = snaps;
    }
}
impl TerminalIo for FakeTerm {
    fn list_terminals(&self, _root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snaps.lock().unwrap().clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snaps.lock().unwrap().iter().find(|s| s.hc_term == term || s.role == term).cloned())
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.keys.lock().unwrap().push(format!("{term}:{key}"));
        Ok(())
    }
    fn set_label(&self, _term: &str, _k: &str, _v: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, req: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome {
            terminal: Some(snap(&req.role, &req.role, true, Some("idle"), &["claude"])),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> { Ok(()) }
}

struct StubSeatState;
impl SeatStateSource for StubSeatState {
    fn list_seat_states(&self, _root: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(Vec::new()) }
    fn get_seat_state(&self, _root: &Path, _role: &str) -> Result<Option<Value>, CoreRpcError> { Ok(None) }
}

fn snap(role: &str, hc_term: &str, live: bool, state: Option<&str>, fg_argv: &[&str]) -> TerminalSnapshot {
    TerminalSnapshot {
        role: role.to_string(),
        name: Some(hc_term.to_string()),
        hc_term: hc_term.to_string(),
        address: Some(format!("addr-{hc_term}")),
        engine: "claude".to_string(),
        native_id: None,
        live,
        state: state.map(str::to_string),
        status_app: None,
        fg_pid: None,
        pid: None,
        argv: fg_argv.iter().map(|s| s.to_string()).collect(),
        fg_argv: fg_argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        labels: BTreeMap::new(),
        env: BTreeMap::new(),
    }
}

fn setup_proj(dir: &Path, roles: &[(&str, &str, &str)]) -> (PathBuf, PathBuf) {
    let root = dir.join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::create_dir_all(root.join("work").join("status")).unwrap();
    std::fs::create_dir_all(root.join("proc")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut md = String::from(
        "mode: M\nfull_access: true\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n",
    );
    for (r, pos, term) in roles {
        md.push_str(&format!("| {r} | {pos} | claude | {term} | sess-{r} | {} | — | local | 在岗 | |\n", home.display()));
    }
    std::fs::write(root.join("ledger").join("roster.md"), md).unwrap();
    (root, home)
}

fn make_ctx(root: &Path, home: &Path, now_ms: i64) -> WatchdogTickContext {
    let mut env = HashMap::new();
    env.insert("HOME".to_string(), home.to_string_lossy().to_string());
    env.insert("CODINGHUB_STATE_FOR_WATCHDOG".to_string(), "legacy".to_string());
    WatchdogTickContext {
        root: root.to_path_buf(),
        roster: roster::parse_roster(root).unwrap(),
        is_s_mode: false,
        now_ms,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: Some(root.join("rotate-settings.json")),
        rotate_settings_override: None,
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

#[test]
fn s1_circuit_breaker_trips_30m_5m_cadence_real_mail_and_stays_open_2h() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]);
    let mail = Arc::new(FakeMail::default());
    let mut deps = WatchdogDeps::new(Arc::new(term.clone()), mail.clone(), Arc::new(StubSeatState));
    let heal_hits = Arc::new(AtomicUsize::new(0));
    let hh = Arc::clone(&heal_hits);
    deps.heal = Some(Arc::new(move |_| {
        hh.fetch_add(1, Ordering::SeqCst);
        HealOutcome { ok: true, term: Some("t-dev1".to_string()), ..Default::default() }
    }));

    // Production 5-minute cadence: 3 launches at 0m, 5m, 10m (all inside 30m window)
    for step in 0..3 {
        let mut ctx = make_ctx(&root, &home, T0 + step * 5 * MIN_MS);
        let out = watchdog_tick(&mut ctx, &deps);
        assert_eq!(out.ledger.machine["members"]["dev1"]["healCircuitOpen"], Value::Null);
    }
    assert_eq!(heal_hits.load(Ordering::SeqCst), 3);
    mail.sent.lock().unwrap().clear();

    // 4th tick (+15m): trips circuit, does not call heal, renders real watchdog_alert (--code down) to leader
    let out4 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 15 * MIN_MS), &deps);
    assert_eq!(heal_hits.load(Ordering::SeqCst), 3);
    assert_eq!(out4.ledger.machine["members"]["dev1"]["healCircuitOpen"], json!(true));
    assert!(out4.ledger.events.iter().any(|e| e.contains("30分钟内已达3次")), "{:?}", out4.ledger.events);
    {
        let sent = mail.sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "expected 1 real rendered alert mail, got {sent:?}");
        assert_eq!(sent[0].to, "leader");
        assert!(!sent[0].body.trim().is_empty() && sent[0].body.contains("dev1"), "rendered body={:?}", sent[0].body);
    }

    // +2 hours later (+135m): still stopped, no heal, no duplicate alert
    let out5 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 135 * MIN_MS), &deps);
    assert_eq!(heal_hits.load(Ordering::SeqCst), 3);
    assert_eq!(out5.ledger.machine["members"]["dev1"]["healCircuitOpen"], json!(true));
    assert_eq!(mail.sent.lock().unwrap().len(), 1, "must not re-alert while circuit stays open");

    // Human fixes seat: 1st tick with real AI fg_pid records pid (still open); 2nd tick with same fg_pid clears circuit & attempts
    let mut fixed = snap("dev1", "t-dev1", true, Some("idle"), &["claude"]);
    fixed.pid = Some(5001);
    fixed.fg_pid = Some(5001);
    term.set_snaps(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), fixed.clone()]);
    let out6a = watchdog_tick(&mut make_ctx(&root, &home, T0 + 140 * MIN_MS), &deps);
    assert_eq!(out6a.ledger.machine["members"]["dev1"]["healCircuitOpen"], json!(true));
    let out6b = watchdog_tick(&mut make_ctx(&root, &home, T0 + 141 * MIN_MS), &deps);
    assert_eq!(out6b.ledger.machine["members"]["dev1"]["healCircuitOpen"], json!(false));
    assert_eq!(out6b.ledger.machine["members"]["dev1"]["healAttemptTs"], json!([]));

    // Crash again -> allowed to heal again
    term.set_snaps(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]);
    let _ = watchdog_tick(&mut make_ctx(&root, &home, T0 + 145 * MIN_MS), &deps);
    assert_eq!(heal_hits.load(Ordering::SeqCst), 4);
}

#[test]
fn s1_locked_and_rotating_do_not_count_or_trip_circuit() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]);
    let mut deps = WatchdogDeps::new(Arc::new(term), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
    let n = Arc::new(AtomicUsize::new(0));
    let nc = Arc::clone(&n);
    deps.heal = Some(Arc::new(move |_| {
        let k = nc.fetch_add(1, Ordering::SeqCst);
        let reason = if k % 2 == 0 { "locked" } else { "rotating" };
        HealOutcome { ok: false, reason: Some(reason.to_string()), ..Default::default() }
    }));
    let mut last = None;
    for step in 0..5 {
        last = Some(watchdog_tick(&mut make_ctx(&root, &home, T0 + step * 1000), &deps));
    }
    let st = &last.unwrap().ledger.machine["members"]["dev1"];
    assert_ne!(st.get("healCircuitOpen"), Some(&json!(true)));
    assert!(st.get("healAttemptTs").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true));
}

#[test]
fn s1_empty_shell_does_not_log_online_or_reset_heal_failures() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    write_young_bare_shell_proc(&root.join("proc"), 6100);
    let mut sh = snap("dev1", "t-dev1", true, Some("idle"), &["bash"]);
    sh.pid = Some(6100);
    sh.fg_pid = Some(6100);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), sh]);
    let mut deps = WatchdogDeps::new(Arc::new(term), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
    assert!(deps.needs_heal.is_none(), "must use real default_needs_heal_with");
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("locked".to_string()), ..Default::default() }));
    let mut ctx = make_ctx(&root, &home, T0);
    let ledger_path = root.join("work").join("status").join("watchdog.md");
    let mut ledger = codinghub_lifecycle::watchdog::load_ledger(&ledger_path);
    ledger.machine["members"]["dev1"] = json!({"st": "down", "healFailures": 2});
    let _ = codinghub_lifecycle::watchdog::save_ledger(&mut ledger, &ledger_path, Some(&ctx.env));
    let out = watchdog_tick(&mut ctx, &deps);
    let events = out.ledger.events.join("\n");
    assert!(!events.contains("dev1 回到在线"), "{events}");
    assert_eq!(out.ledger.machine["members"]["dev1"]["healFailures"], json!(2));
}

#[test]
fn s210_r2_real_recovery_clears_down_broken_survivor() {
    for prev_st in ["down", "broken", "survivor"] {
        let dir = tempfile::tempdir().unwrap();
        let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
        let mut ai = snap("dev1", "t-dev1", true, Some("idle"), &["claude"]);
        ai.pid = Some(7001);
        ai.fg_pid = Some(7001);
        let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), ai]);
        let deps = WatchdogDeps::new(Arc::new(term), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
        assert!(deps.needs_heal.is_none(), "must use real default_needs_heal_with");
        let mut ctx = make_ctx(&root, &home, T0);
        let ledger_path = root.join("work").join("status").join("watchdog.md");
        let mut ledger = codinghub_lifecycle::watchdog::load_ledger(&ledger_path);
        ledger.machine["members"]["dev1"] = json!({"st": prev_st, "healFailures": 2});
        let _ = codinghub_lifecycle::watchdog::save_ledger(&mut ledger, &ledger_path, Some(&ctx.env));
        let out = watchdog_tick(&mut ctx, &deps);
        assert_eq!(out.ledger.machine["members"]["dev1"]["st"], json!("normal"), "prev_st={prev_st}");
        assert_eq!(out.ledger.machine["members"]["dev1"]["healFailures"], json!(0), "prev_st={prev_st}");
        assert!(out.ledger.events.iter().any(|e| e.contains("dev1 回到在线")), "prev_st={prev_st}");
    }
}

#[test]
fn s1_trust_prompt_two_ticks_zero_keys_single_blocked_alert() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader")]);
    let mut b = snap("leader", "t-leader", true, Some("blocked"), &["claude"]);
    b.env.insert("statusMsg".to_string(), "Do you trust the files in this folder?".to_string());
    let term = FakeTerm::new(vec![b]);
    let mut deps = WatchdogDeps::new(Arc::new(term.clone()), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
    let key_hits = Arc::new(AtomicUsize::new(0));
    let kh = Arc::clone(&key_hits);
    deps.send_keys = Some(Arc::new(move |_t: &str, _k: &str| { kh.fetch_add(1, Ordering::SeqCst); true }));
    let alerts = Arc::new(Mutex::new(Vec::<String>::new()));
    let al = Arc::clone(&alerts);
    deps.send_typed_fn = Some(Arc::new(move |_to: &str, args: &[String]| {
        if let Some(i) = args.iter().position(|a| a == "--code") {
            if let Some(code) = args.get(i + 1) { al.lock().unwrap().push(code.clone()); }
        }
        None
    }));
    let _ = watchdog_tick(&mut make_ctx(&root, &home, T0), &deps);
    let _ = watchdog_tick(&mut make_ctx(&root, &home, T0 + 10_000), &deps);
    assert_eq!(key_hits.load(Ordering::SeqCst), 0);
    assert_eq!(alerts.lock().unwrap().iter().filter(|c| c.as_str() == "blocked").count(), 1);
}

#[cfg(unix)]
#[test]
fn s1_codex_rollout_fd_priority_c1_c2_c3() {
    use std::os::unix::fs::symlink;
    let uuid_a = "11111111-1111-1111-1111-111111111111";
    let uuid_b = "22222222-2222-2222-2222-222222222222";
    let run_case = |links: &[String]| {
        let dir = tempfile::tempdir().unwrap();
        let fd_dir = dir.path().join("42").join("fd");
        std::fs::create_dir_all(&fd_dir).unwrap();
        for (i, target) in links.iter().enumerate() {
            symlink(target, fd_dir.join(format!("{i}"))).unwrap();
        }
        lookup_native_id_default(&LookupNativeIdRequest {
            engine: Some("codex".to_string()),
            pid: 42,
            fg_pid: Some(42),
            term_pid: None,
            fg_argv: vec!["codex".to_string()],
            proc_root: dir.path().to_path_buf(),
        }).unwrap()
    };
    let c1 = run_case(&[
        format!("/home/u/.codex/sessions/rollout-2026-{uuid_a}.jsonl"),
        format!("/home/u/.codex/thread-writer-locks/{uuid_a}.lock"),
        format!("/home/u/.codex/thread-writer-locks/{uuid_b}.lock"),
    ]);
    assert_eq!(c1.native_id.as_deref(), Some(uuid_a));
    let c2 = run_case(&[
        format!("/home/u/.codex/sessions/rollout-2026-{uuid_a}.jsonl"),
        format!("/home/u/.codex/sessions/rollout-2026-{uuid_b}.jsonl"),
    ]);
    assert_eq!(c2.native_id.as_deref(), Some("?"));
    assert_eq!(c2.how.as_deref(), Some("proc fd 多会话不写"));
    let c3 = run_case(&[
        format!("/home/u/.codex/thread-writer-locks/{uuid_a}.lock"),
        format!("/home/u/.codex/thread-writer-locks/{uuid_b}.lock"),
    ]);
    assert_eq!(c3.native_id.as_deref(), Some("?"));
    assert_eq!(c3.how.as_deref(), Some("proc fd 多会话不写"));
}

#[test]
fn s1_working_timeout_suppressed_while_rotating_and_custom_proc_root() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let mut w = snap("dev1", "t-dev1", true, Some("working"), &["claude"]);
    w.env.insert("statusMs".to_string(), (T0 - 150 * MIN_MS).to_string());
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), w]);
    let mut deps = WatchdogDeps::new(Arc::new(term), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
    assert!(deps.needs_heal.is_none(), "WatchdogDeps::new must leave needs_heal None so custom proc_root is used");
    deps.is_role_rotating = Some(Arc::new(|_r, role, _l| (role == "dev1").then(|| "rotating".to_string())));
    let out = watchdog_tick(&mut make_ctx(&root, &home, T0), &deps);
    let events = out.ledger.events.join("\n");
    assert!(!events.contains("working 超时"), "{events}");
    assert!(!events.contains("判定卡死"), "{events}");
}

fn write_young_bare_shell_proc(proc_root: &Path, pid: i64) {
    std::fs::create_dir_all(proc_root.join(pid.to_string())).unwrap();
    std::fs::write(proc_root.join("uptime"), "1000.00 1000.00\n").unwrap();
    // starttime=99500 ticks (995.0s) -> age = 5s (< 30s)
    let stat = format!("{pid} (bash) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 99500 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n");
    std::fs::write(proc_root.join(pid.to_string()).join("stat"), stat).unwrap();
    std::fs::write(proc_root.join(pid.to_string()).join("cmdline"), b"bash\0").unwrap();
}

#[test]
fn s210_r2_circuit_breaker_requires_two_same_pid_ticks_and_rejects_idle_shell() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let proc_root = root.join("proc");
    write_young_bare_shell_proc(&proc_root, 6000);

    let mut shell_snap = snap("dev1", "t-dev1", true, Some("idle"), &["bash"]);
    shell_snap.pid = Some(6000);
    shell_snap.fg_pid = Some(6000);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), shell_snap]);
    let mut deps = WatchdogDeps::new(Arc::new(term.clone()), Arc::new(FakeMail::default()), Arc::new(StubSeatState));
    assert!(deps.needs_heal.is_none(), "must use real default_needs_heal_with");
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("locked".to_string()), ..Default::default() }));

    let ledger_path = root.join("work").join("status").join("watchdog.md");
    let mut ledger = codinghub_lifecycle::watchdog::load_ledger(&ledger_path);
    ledger.machine["members"]["dev1"] = json!({
        "st": "down",
        "healFailures": 2,
        "healCircuitOpen": true,
        "healAttemptTs": [T0 - 10 * MIN_MS, T0 - 5 * MIN_MS, T0]
    });
    let ctx0 = make_ctx(&root, &home, T0);
    let _ = codinghub_lifecycle::watchdog::save_ledger(&mut ledger, &ledger_path, Some(&ctx0.env));

    // 1. <30s bare bash (default_needs_heal_with returns false) MUST NOT clear circuit, attempts, or healFailures, and MUST NOT log 回到在线.
    let out1 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 5_000), &deps);
    let st1 = &out1.ledger.machine["members"]["dev1"];
    assert_eq!(st1["healCircuitOpen"], json!(true), "young bare bash must not clear circuit: {st1}");
    assert_eq!(st1["healAttemptTs"].as_array().map(|a| a.len()), Some(3), "young bare bash must not clear attempts: {st1}");
    assert_eq!(st1["healFailures"], json!(2), "young bare bash must not clear healFailures: {st1}");
    assert_eq!(st1["st"], json!("down"), "young bare bash must not flip st to normal: {st1}");
    assert!(!out1.ledger.events.iter().any(|e| e.contains("dev1 回到在线")), "{:?}", out1.ledger.events);

    // 2. Real AI process tick 1 (pid=6001): only records pid, circuit stays OPEN.
    let mut ai1 = snap("dev1", "t-dev1", true, Some("idle"), &["claude"]);
    ai1.pid = Some(6001);
    ai1.fg_pid = Some(6001);
    term.set_snaps(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), ai1]);
    let out2 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 60_000), &deps);
    let st2 = &out2.ledger.machine["members"]["dev1"];
    assert_eq!(st2["healCircuitOpen"], json!(true), "1st real AI tick must keep circuit open: {st2}");

    // 3. Real AI process tick 2 with DIFFERENT pid=6002: re-records pid, circuit stays OPEN.
    let mut ai2 = snap("dev1", "t-dev1", true, Some("idle"), &["claude"]);
    ai2.pid = Some(6002);
    ai2.fg_pid = Some(6002);
    term.set_snaps(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), ai2.clone()]);
    let out3 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 120_000), &deps);
    let st3 = &out3.ledger.machine["members"]["dev1"];
    assert_eq!(st3["healCircuitOpen"], json!(true), "changed PID must keep circuit open: {st3}");

    // 4. Real AI process tick 3 with SAME pid=6002: clears circuit and attempts!
    term.set_snaps(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), ai2]);
    let out4 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 180_000), &deps);
    let st4 = &out4.ledger.machine["members"]["dev1"];
    assert_eq!(st4["healCircuitOpen"], json!(false), "2nd consecutive same PID must clear circuit: {st4}");
    assert_eq!(st4["healAttemptTs"], json!([]), "2nd consecutive same PID must clear attempts: {st4}");
    assert_eq!(st4["st"], json!("normal"), "real recovery must restore normal: {st4}");
    assert_eq!(st4["healFailures"], json!(0), "real recovery must reset healFailures: {st4}");
}

#[test]
fn s210_r2_uncertain_pane_alerts_once_never_counts_circuit_or_failures_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]);
    let mail = Arc::new(FakeMail::default());
    let mut deps = WatchdogDeps::new(Arc::new(term), mail.clone(), Arc::new(StubSeatState));
    assert!(deps.needs_heal.is_none(), "must use real default_needs_heal_with");
    let heal_hits = Arc::new(AtomicUsize::new(0));
    let hh = Arc::clone(&heal_hits);
    deps.heal = Some(Arc::new(move |_| {
        hh.fetch_add(1, Ordering::SeqCst);
        HealOutcome { ok: false, reason: Some("uncertain_pane".to_string()), ..Default::default() }
    }));

    let mut last = None;
    for step in 0..4 {
        last = Some(watchdog_tick(&mut make_ctx(&root, &home, T0 + step * 5 * MIN_MS), &deps));
    }
    let st = &last.unwrap().ledger.machine["members"]["dev1"];
    assert_eq!(heal_hits.load(Ordering::SeqCst), 4, "uncertain_pane must keep retrying every tick");
    assert_eq!(st["st"], json!("down"), "first uncertain_pane must mark st=down: {st}");
    assert_ne!(st.get("healCircuitOpen"), Some(&json!(true)), "uncertain_pane must never trip circuit: {st}");
    assert!(st.get("healAttemptTs").and_then(Value::as_array).map(|a| a.is_empty()).unwrap_or(true), "uncertain_pane must not count attempts: {st}");
    assert_eq!(st.get("healFailures").and_then(Value::as_i64).unwrap_or(0), 0, "uncertain_pane must not increment healFailures: {st}");
    let sent = mail.sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "uncertain_pane must alert exactly once, got {sent:?}");
}


#[test]
fn s214_i664_watchdog_empty_shell_preserves_and_normal_switch_updates() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("sup", "supervisor", "t-sup")]);
    let acc_old = root.join("acc-old");
    let acc_new = root.join("acc-new");
    std::fs::create_dir_all(&acc_old).unwrap();
    std::fs::create_dir_all(&acc_new).unwrap();
    // Switch sup engine to agy
    let _ = roster::update_roster_member_with_env(
        &root,
        "sup",
        &roster::RosterMemberPatch { engine: Some("agy".into()), ..Default::default() },
        |_, _| {},
        &HashMap::new(),
    );
    // Create fake /proc/7001/environ (host home) and /proc/7002/environ (acc_new)
    std::fs::create_dir_all(root.join("proc/7001")).unwrap();
    std::fs::write(root.join("proc/7001/environ"), format!("HOME={}\0", home.display())).unwrap();
    std::fs::create_dir_all(root.join("proc/7002")).unwrap();
    std::fs::write(root.join("proc/7002/environ"), format!("HOME={}\0", acc_new.display())).unwrap();

    // 1) Empty shell ("bash") with fg_pid=7001 -> must NOT overwrite codinghub.agy_home!
    let mut s_empty = snap("sup", "t-sup", true, Some("idle"), &["bash"]);
    s_empty.engine = "agy".into();
    s_empty.fg_pid = Some(7001);
    s_empty.labels.insert("codinghub.agy_home".into(), acc_old.to_string_lossy().to_string());
    let term_empty = Arc::new(FakeTerm::new(vec![s_empty]));
    let mail = Arc::new(FakeMail::default());
    let label_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let lc = label_calls.clone();
    let mut deps_empty = WatchdogDeps::new(term_empty, mail.clone(), Arc::new(StubSeatState));
    deps_empty.set_label = Some(Arc::new(move |_t, kv| { lc.lock().unwrap().push(kv.to_string()); true }));
    let mut ctx = make_ctx(&root, &home, T0);
    let _ = watchdog_tick(&mut ctx, &deps_empty);
    assert!(label_calls.lock().unwrap().is_empty(), "empty shell must not rewrite agy_home: {:?}", *label_calls.lock().unwrap());

    // 2) Normal agy running with fg_pid=7002 (HOME=acc_new) -> MUST calibrate codinghub.agy_home!
    let mut s_live = snap("sup", "t-sup", true, Some("idle"), &["agy", "--conversation", "c1"]);
    s_live.engine = "agy".into();
    s_live.fg_pid = Some(7002);
    s_live.labels.insert("codinghub.agy_home".into(), acc_old.to_string_lossy().to_string());
    let term_live = Arc::new(FakeTerm::new(vec![s_live]));
    let lc2 = label_calls.clone();
    let mut deps_live = WatchdogDeps::new(term_live, mail, Arc::new(StubSeatState));
    deps_live.set_label = Some(Arc::new(move |_t, kv| { lc2.lock().unwrap().push(kv.to_string()); true }));
    let mut ctx2 = make_ctx(&root, &home, T0 + 10_000);
    let _ = watchdog_tick(&mut ctx2, &deps_live);
    assert_eq!(*label_calls.lock().unwrap(), vec![format!("codinghub.agy_home={}", acc_new.display())]);
}

#[test]
fn s214_i658_watchdog_blocked_sanitizes_ledger_and_metric() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("sup", "supervisor", "t-sup")]);
    let s = snap("sup", "t-sup", true, Some("blocked"), &["agy"]);
    let term = Arc::new(FakeTerm::new(vec![s]));
    let mail = Arc::new(FakeMail::default());
    let mut deps = WatchdogDeps::new(term, mail.clone(), Arc::new(StubSeatState));
    deps.get_observation = Some(Arc::new(|_| codinghub_lifecycle::watchdog::TerminalObservation {
        state: Some("live".into()),
        fg_pid: Some(1234),
        fg_argv: vec!["agy".into()],
        status_present: true,
        status_state: Some("blocked".into()),
        status_msg: "Trust this folder?\nPress Enter".into(),
        ..Default::default()
    }));
    let mut ctx = make_ctx(&root, &home, T0);
    let _ = watchdog_tick(&mut ctx, &deps);
    let ledger = std::fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
    assert!(ledger.contains("Trust this folder? Press Enter"), "ledger must carry single-line blocked detail: {ledger}");
    let sent = mail.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("Trust this folder? Press Enter"), "alert body must carry sanitized single-line metric: {}", sent[0].body);
}

#[test]
fn c2087_should_probe_agy_home_matrix() {
    use codinghub_lifecycle::seat_env::should_probe_agy_home;
    use codinghub_lifecycle::watchdog::TerminalObservation;
    let obs = |argv: &[&str]| TerminalObservation {
        fg_argv: argv.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    // 1) Foreground is agy -> always true (calibrate regardless of existing label)
    assert!(should_probe_agy_home(&obs(&["/home/u/.local/bin/agy", "--dangerously-skip-permissions"]), true));
    assert!(should_probe_agy_home(&obs(&["agy"]), false));
    // 2) Foreground is launch wrapper script -> only fill when label is absent
    assert!(!should_probe_agy_home(&obs(&["bash", "/proj/work/handoffs/s/.rotate-launch-1.sh"]), true));
    assert!(should_probe_agy_home(&obs(&["bash", "/proj/work/handoffs/s/.rotate-launch-1.sh"]), false));
    assert!(should_probe_agy_home(&obs(&["sh", "-e", "/tmp/start.sh"]), false));
    // 3) Bare shells & other commands (cargo/git) -> always false
    for argv in [&["-bash"][..], &["bash"][..], &["zsh", "-i"][..], &["cargo", "test"][..], &["git", "status"][..]] {
        assert!(!should_probe_agy_home(&obs(argv), false), "must reject {argv:?}");
        assert!(!should_probe_agy_home(&obs(argv), true), "must reject {argv:?}");
    }
}

#[test]
fn s215_i673_roster_cas_conflict_yields_without_counting_failures_or_down() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let term = FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]);
    let mail = Arc::new(FakeMail::default());
    let mut deps = WatchdogDeps::new(Arc::new(term), mail.clone(), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("roster_cas_conflict".into()), detail: Some("CAS 冲突让路".into()), ..Default::default() }));
    let mut out = watchdog_tick(&mut make_ctx(&root, &home, T0), &deps);
    let st = &out.ledger.machine["members"]["dev1"];
    assert_eq!(st.get("healFailures").and_then(Value::as_i64).unwrap_or(0), 0, "cas conflict must not count healFailures: {st}");
    assert_ne!(st.get("st").and_then(Value::as_str), Some("down"), "cas conflict must not mark down: {st}");
    assert_ne!(st.get("healCircuitOpen"), Some(&json!(true)), "cas conflict must not trip circuit: {st}");
    let ledger_md = std::fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
    assert!(ledger_md.contains("让路"), "ledger must log yield event: {ledger_md}");
    assert!(mail.sent.lock().unwrap().is_empty(), "cas conflict must not send down alert");

    // Real write failure (roster_rewrite_failed) still counts healFailures and marks down.
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("roster_rewrite_failed".into()), detail: Some("write failed".into()), ..Default::default() }));
    for step in 1..=3 {
        out = watchdog_tick(&mut make_ctx(&root, &home, T0 + step * 5 * MIN_MS), &deps);
    }
    let st_fail = &out.ledger.machine["members"]["dev1"];
    assert_eq!(st_fail["st"], json!("down"), "rewrite failed must mark down: {st_fail}");
    assert_eq!(st_fail["healFailures"], json!(3), "rewrite failed must count healFailures: {st_fail}");
}

#[test]
fn s215_i673_sanitize_metric_redacts_secrets_and_preserves_benign() {
    use codinghub_lifecycle::watchdog::sanitize_metric;
    let samples = [
        ("token=abc123456789xyz", "abc123456789xyz"),
        ("api_key=my_secret_key_99", "my_secret_key_99"),
        ("Bearer eyJhbGciOiJIUzI1NiJ9.abcdef", "eyJhbGciOiJIUzI1NiJ9"),
        ("sk-proj-1234567890abcdef", "sk-proj-1234567890abcdef"),
        ("pk-live-1234567890abcdef", "pk-live-1234567890abcdef"),
        ("pat-abc123456789xyz", "pat-abc123456789xyz"),
        ("user_2abc123456789xyz", "user_2abc123456789xyz"),
    ];
    for (input, secret) in samples {
        let out = sanitize_metric(Some(&format!("err: {input} tail")));
        assert!(out.contains("[REDACTED]"), "expected [REDACTED] for {input}, got: {out}");
        assert!(!out.contains(secret), "leaked secret {secret} in: {out}");
        assert!(out.encode_utf16().count() <= 64, "exceeded 64 UTF-16: {out}");
    }
    assert_eq!(sanitize_metric(Some("tokens: 120k")), "tokens: 120k");
    assert_eq!(sanitize_metric(Some("上下文 85%")), "上下文 85%");
    assert_eq!(sanitize_metric(Some("Trust this folder?")), "Trust this folder?");
    assert_eq!(sanitize_metric(Some("请确认是否信任该目录？")), "请确认是否信任该目录？");
    let mut st = serde_json::json!({});
    let _ = codinghub_lifecycle::watchdog::evaluate_error_state_alert("supervisor", Some("error"), "fail sk-proj-999999 user_abcdef12 tokens: 120k", &mut st, 1000, &codinghub_lifecycle::watchdog::ErrorStateOpts { sustained_ms: Some(0) });
    let err_out = codinghub_lifecycle::watchdog::evaluate_error_state_alert("supervisor", Some("error"), "fail sk-proj-999999 user_abcdef12 tokens: 120k", &mut st, 2000, &codinghub_lifecycle::watchdog::ErrorStateOpts { sustained_ms: Some(0) });
    let summary = err_out.summary.unwrap_or_default();
    assert!(summary.contains("[REDACTED]") && summary.contains("tokens: 120k") && !summary.contains("sk-proj-999999") && !summary.contains("user_abcdef12"), "{summary}");
    let long = format!("prefix {} suffix", "user_1234567890abcdef ".repeat(5));
    let long_out = sanitize_metric(Some(&long));
    assert!(long_out.contains("[REDACTED]") && !long_out.contains("user_1234567890abcdef"), "{long_out}");
    assert!(long_out.encode_utf16().count() <= 64, "long metric exceeded 64 UTF-16: {long_out}");
}

#[test]
fn s218_i677_roster_cas_conflict_alerts_once_at_three_and_resets() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = setup_proj(dir.path(), &[("leader", "leader", "t-leader"), ("dev1", "member", "t-dev1")]);
    let down_term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", false, None, &[])]));
    let mail = Arc::new(FakeMail::default());
    let mut deps = WatchdogDeps::new(down_term, mail.clone(), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("roster_cas_conflict".into()), detail: Some("SECRET_ROSTER_CONTENT_DO_NOT_LEAK".into()), ..Default::default() }));

    // 1st and 2nd consecutive CAS conflicts: silent yield, no alert, healFailures == 0, not down.
    for step in 0..=1 {
        let out = watchdog_tick(&mut make_ctx(&root, &home, T0 + step * 5 * MIN_MS), &deps);
        assert_eq!(out.ledger.machine["members"]["dev1"].get("healFailures").and_then(Value::as_i64).unwrap_or(0), 0);
        assert_ne!(out.ledger.machine["members"]["dev1"].get("st").and_then(Value::as_str), Some("down"));
        assert!(mail.sent.lock().unwrap().is_empty(), "CAS conflict #{step} must stay silent");
    }
    // 3rd consecutive CAS conflict: single seat_error alert with metric roster_cas_conflict>=3, no roster content.
    let _ = watchdog_tick(&mut make_ctx(&root, &home, T0 + 10 * MIN_MS), &deps);
    let sent3 = mail.sent.lock().unwrap().clone();
    assert_eq!(sent3.len(), 1, "3rd CAS conflict must send exactly 1 alert: {sent3:?}");
    let joined = format!("{:?}", sent3[0]);
    assert!(joined.contains("seat_error") && joined.contains("roster_cas_conflict>=3") && joined.contains("dev1"), "{joined}");
    assert!(!joined.contains("SECRET_ROSTER_CONTENT_DO_NOT_LEAK"), "must never leak roster content: {joined}");
    let ledger_md = std::fs::read_to_string(root.join("work/status/watchdog.md")).unwrap();
    assert!(ledger_md.contains("名册冲突 3 次") && !ledger_md.contains("SECRET_ROSTER_CONTENT_DO_NOT_LEAK"), "{ledger_md}");

    // 4th consecutive CAS conflict: deduplicated, must NOT re-alert.
    let out4 = watchdog_tick(&mut make_ctx(&root, &home, T0 + 15 * MIN_MS), &deps);
    assert_eq!(mail.sent.lock().unwrap().len(), 1, "4th consecutive CAS conflict must be deduped");
    assert_eq!(out4.ledger.machine["members"]["dev1"].get("healFailures").and_then(Value::as_i64).unwrap_or(0), 0);

    // Seat back online -> counter resets; single CAS conflict after recovery must NOT alert.
    let live_term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", true, Some("idle"), &["claude"]), snap("dev1", "t-dev1", true, Some("idle"), &["claude"])]));
    let out_live = watchdog_tick(&mut make_ctx(&root, &home, T0 + 20 * MIN_MS), &WatchdogDeps::new(live_term, mail.clone(), Arc::new(StubSeatState)));
    assert_eq!(out_live.ledger.machine["members"]["dev1"].get("rosterCasConflicts").and_then(Value::as_i64).unwrap_or(0), 0);
    let _ = watchdog_tick(&mut make_ctx(&root, &home, T0 + 25 * MIN_MS), &deps);
    assert_eq!(mail.sent.lock().unwrap().len(), 1, "single CAS conflict after recovery must not alert");

    // Non-CAS heal result (paused) resets the streak; 3 more consecutive CAS conflicts alert once more (total 2).
    let mut paused_deps = deps.clone();
    paused_deps.heal = Some(Arc::new(|_| HealOutcome { ok: false, reason: Some("paused".into()), ..Default::default() }));
    let out_p = watchdog_tick(&mut make_ctx(&root, &home, T0 + 30 * MIN_MS), &paused_deps);
    assert_eq!(out_p.ledger.machine["members"]["dev1"].get("rosterCasConflicts").and_then(Value::as_i64).unwrap_or(0), 0);
    let mut out_last = out_p;
    for step in 1..=3 { out_last = watchdog_tick(&mut make_ctx(&root, &home, T0 + (30 + step * 5) * MIN_MS), &deps); }
    assert_eq!(mail.sent.lock().unwrap().len(), 2, "new streak of 3 CAS conflicts must alert once");
    assert_eq!(out_last.ledger.machine["members"]["dev1"].get("healFailures").and_then(Value::as_i64).unwrap_or(0), 0);
}

