use codinghub_lifecycle::traits::{
    MailSendError, MailSender, OutboundMailRequest, OutboundMailResult, ReadMailRequest,
    ReadMailResult, SeatStateSource, TerminalIo, TerminalSnapshot, TerminalStartOutcome,
    TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{ledger_path_for, load_ledger, member_state_mut, save_ledger};
use codinghub_lifecycle::watchdog_daemon::stuck_reminder::{
    StuckReminderCtx, check_stuck_seats, normalize_screen_for_stuck_check, normalized_screen_hash,
    resolve_stuck_remind_minutes,
};
use codinghub_rpc_types::CoreRpcError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

type ReadHook = Box<dyn Fn() + Send + Sync>;

struct MockTerm {
    snap: Mutex<Option<TerminalSnapshot>>,
    screen: Mutex<Result<String, String>>,
    writes: Mutex<usize>,
    on_read: Mutex<Option<ReadHook>>,
}

impl MockTerm {
    fn new(snap: TerminalSnapshot, screen: &str) -> Self {
        Self {
            snap: Mutex::new(Some(snap)),
            screen: Mutex::new(Ok(screen.to_string())),
            writes: Mutex::new(0),
            on_read: Mutex::new(None),
        }
    }
}

impl TerminalIo for MockTerm {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(vec![]) }
    fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snap.lock().unwrap().clone())
    }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> {
        if let Some(cb) = self.on_read.lock().unwrap().as_ref() { cb(); }
        self.screen.lock().unwrap().clone().map_err(CoreRpcError::internal)
    }
    fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> {
        *self.writes.lock().unwrap() += 1; Ok(())
    }
    fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> {
        *self.writes.lock().unwrap() += 1; Ok(())
    }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        Err(CoreRpcError::internal("unused"))
    }
    fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> {
        *self.writes.lock().unwrap() += 1; Ok(())
    }
}

struct MockMail(Mutex<Vec<OutboundMailRequest>>);
impl MockMail { fn new() -> Self { Self(Mutex::new(Vec::new())) } }
impl MailSender for MockMail {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        self.0.lock().unwrap().push(req.clone());
        Ok(OutboundMailResult { mail_id: format!("m-{}", self.0.lock().unwrap().len()) })
    }
    fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> { Ok(Default::default()) }
    fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
}

struct MockState(Mutex<Option<String>>);
impl SeatStateSource for MockState {
    fn list_seat_states(&self, _: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(vec![]) }
    fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<Value>, CoreRpcError> {
        Ok(self.0.lock().unwrap().clone().map(|s| json!({ "effectiveState": s })))
    }
}

fn setup_proj(dir: &Path, with_leader: bool) {
    std::fs::create_dir_all(dir.join("ledger")).unwrap();
    std::fs::create_dir_all(dir.join("work/status")).unwrap();
    let leader_row = if with_leader {
        "| leader | leader | claude | lead-1 | s1 | . | sp1 | local | active | |\n"
    } else { "" };
    let roster = format!(
        "# 名册\nmode: M\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n{leader_row}| worker | supervisor | claude | wk-1 | s2 | . | sp1 | local | active | |\n"
    );
    std::fs::write(dir.join("ledger/roster.md"), roster).unwrap();
}

fn live_snap(labels: BTreeMap<String, String>) -> TerminalSnapshot {
    TerminalSnapshot {
        role: "worker".into(), hc_term: "wk-1".into(), engine: "claude".into(), live: true,
        fg_argv: vec!["bash".into(), "-lc".into(), "sleep 9999".into()], labels, ..Default::default()
    }
}

fn test_env(dir: &Path) -> HashMap<String, String> {
    HashMap::from([("CODINGHUB_TEST_MODE".into(), "1".into()), ("HOME".into(), dir.to_string_lossy().into())])
}

#[test]
fn s232_four_engines_screen_normalization_and_59m_to_1h0m() {
    let cases = [
        ("claude", "Running tests...\n✳ Thinking… (59m 34s · ↓ 4.2k tokens · esc to interrupt)\n❯ █\n⏵⏵ bypass permissions on (shift+tab to cycle)",
                   "Running tests...\n✽ Thinking… (1h 0m 09s · ↓ 14.9k tokens · esc to interrupt)\n❯ ▌\n⏵⏵ bypass permissions on (shift+tab to cycle)"),
        ("codex",  "Checking crate...\n⠋ Working (59m • esc to interrupt)\n› █\ngpt-5.4 high · 62% left · workspace",
                   "Checking crate...\n⠼ Working (1h 0m • esc to interrupt)\n› ▎\ngpt-5.4 high · 58% left · workspace"),
        ("agy",    "Building target...\n⠹ Executing command (59m)\n╭─── agy · gemini-pro · 41% ───╮",
                   "Building target...\n⠦ Executing command (1h 0m)\n╭─── agy · gemini-pro · 39% ───╮"),
        ("pi",     "Waiting for build...\n⠸ 59m 18s π model-a ◫ 38.2%\n─── pi · 38.2% · ctrl+c ───",
                   "Waiting for build...\n⠇ 1h 0m 44s π model-a ◫ 37.9%\n─── pi · 37.9% · ctrl+c ───"),
    ];
    for (eng, a, b) in cases {
        assert_eq!(normalized_screen_hash(a), normalized_screen_hash(b), "{eng} timer/spinner tick must match");
        assert_ne!(normalize_screen_for_stuck_check(a), normalize_screen_for_stuck_check(&format!("{a}\nNew output line")), "{eng} real change must differ");
    }
    let claude_a = "● Bash(sleep 110)\n∗ Orbiting… (14s)\n───────────────\n❯ \n───────────────\n  5h 0% · 7d 95% · resets 9pm · weekly limit\n  ⏵⏵ bypass permissions on (shift+tab to cycle)";
    let claude_b = "  Bash(sleep 110)\n✢ Orbiting… (30s)\n───────────────\n❯ \n───────────────\n  5h 0% · 7d 95%\n  ⏵⏵ bypass permissions on (shift+tab to cycle)";
    assert_eq!(normalized_screen_hash(claude_a), normalized_screen_hash(claude_b));
}

#[test]
fn s232_alert_once_59m_to_1h0m_no_repeat_12_lines_and_concurrent_ledger_merge() {
    let tmp = tempfile::tempdir().unwrap();
    setup_proj(tmp.path(), true);
    let env = test_env(tmp.path());
    let mut lines: Vec<String> = (1..=14).map(|i| format!("output line {i}")).collect();
    lines.push("token=sk-ant-api03-secret1234567890abcdef".into());
    lines.push("───────────────".into());
    lines.push("   ".into());
    lines.push("✳ Working… (59m)".into());
    let screen_a = lines.join("\n");
    let screen_b = screen_a.replace("✳ Working… (59m)", "✽ Working… (1h 0m)");
    let term = MockTerm::new(live_snap(BTreeMap::new()), &screen_a);
    let mail = MockMail::new();
    let st = MockState(Mutex::new(Some("working".into())));
    let run = |now_ms: i64| check_stuck_seats(&StuckReminderCtx {
        project_root: tmp.path(), repo_root: None, env: &env, now_ms, threshold_minutes: 30,
        terminal_io: &term, mail_sender: &mail, seat_state_source: Some(&st), proc_root: tmp.path(),
    });
    let t0 = 1_700_000_000_000i64;
    assert!(run(t0).alerted.is_empty());
    // Concurrent writer updates another field in ledger during read_terminal -> must NOT be lost!
    let lp = ledger_path_for(tmp.path(), false);
    let (lp_cb, env_cb) = (lp.clone(), env.clone());
    *term.on_read.lock().unwrap() = Some(Box::new(move || {
        let mut l = load_ledger(&lp_cb);
        member_state_mut(&mut l.machine, "other_seat")["concurrentField"] = Value::Bool(true);
        member_state_mut(&mut l.machine, "worker")["lastHealAtMs"] = Value::from(12345i64);
        save_ledger(&l, &lp_cb, Some(&env_cb)).unwrap();
    }));
    *term.screen.lock().unwrap() = Ok(screen_b);
    assert_eq!(run(t0 + 31 * 60_000).alerted, vec!["worker"]);
    *term.on_read.lock().unwrap() = None;
    let saved = load_ledger(&lp);
    assert_eq!(saved.machine["members"]["other_seat"]["concurrentField"], Value::Bool(true));
    assert_eq!(saved.machine["members"]["worker"]["lastHealAtMs"], Value::from(12345i64));
    assert_eq!(saved.machine["members"]["worker"]["stuckRemindAlerted"], Value::Bool(true));
    // Verify 12 non-rule lines in mail body, secret redacted, zero terminal writes.
    assert_eq!(mail.0.lock().unwrap().len(), 1);
    let body = mail.0.lock().unwrap()[0].body.clone();
    assert!(body.contains("output line 5") && body.contains("output line 14") && !body.contains("───────────────"));
    assert!(body.contains("worker") && body.contains("sleep 9999") && !body.contains("sk-ant-api03-secret"));
    assert_eq!(*term.writes.lock().unwrap(), 0);
    // 59m -> 1h 0m & simulated restart -> no repeat.
    assert!(run(t0 + 45 * 60_000).alerted.is_empty());
    assert!(run(t0 + 65 * 60_000).alerted.is_empty());
    assert_eq!(mail.0.lock().unwrap().len(), 1);
    // Real screen change resets; stuck again -> alerts second time.
    *term.screen.lock().unwrap() = Ok("step 2 complete\n✳ Working… (00m 01s)".into());
    assert!(run(t0 + 70 * 60_000).alerted.is_empty());
    assert_eq!(run(t0 + 101 * 60_000).alerted, vec!["worker"]);
    assert_eq!(mail.0.lock().unwrap().len(), 2);
}

#[test]
fn s232_subcli_jobs_other_mail_config_unknown_and_guards() {
    let tmp = tempfile::tempdir().unwrap();
    setup_proj(tmp.path(), true);
    let env = test_env(tmp.path());
    let term = MockTerm::new(live_snap(BTreeMap::new()), "stuck line\n⠋ 01m 00s");
    let mail = MockMail::new();
    let st = MockState(Mutex::new(Some("working".into())));
    let run = |now_ms: i64, mins: u64| check_stuck_seats(&StuckReminderCtx {
        project_root: tmp.path(), repo_root: None, env: &env, now_ms, threshold_minutes: mins,
        terminal_io: &term, mail_sender: &mail, seat_state_source: Some(&st), proc_root: tmp.path(),
    });
    let now_wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    // 1. Config: project-dir config/ ignored; install-dir (repo_root) config/ works; 0 disables.
    let install_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("config")).unwrap();
    std::fs::write(tmp.path().join("config/watchdog-stuck.toml"), "stuck_remind_minutes = 5\n").unwrap();
    assert_eq!(resolve_stuck_remind_minutes(&env, None), 30);
    std::fs::create_dir_all(install_dir.path().join("config")).unwrap();
    std::fs::write(install_dir.path().join("config/watchdog-stuck.toml"), "stuck_remind_minutes = 0\n").unwrap();
    assert_eq!(resolve_stuck_remind_minutes(&env, Some(install_dir.path())), 0);
    assert!(run(now_wall, 0).skipped_disabled);
    // 2. Seed hash, then test read error + unknown real state -> neither alerts nor resets timer.
    assert!(run(now_wall - 40 * 60_000, 30).alerted.is_empty());
    *term.screen.lock().unwrap() = Err("hc read timeout".into());
    assert!(run(now_wall - 5 * 60_000, 30).alerted.is_empty());
    *term.screen.lock().unwrap() = Ok("stuck line\n⠙ 40m 00s".into());
    *st.0.lock().unwrap() = None;
    assert!(run(now_wall, 30).alerted.is_empty());
    let lp = ledger_path_for(tmp.path(), false);
    assert!(load_ledger(&lp).machine["members"]["worker"]["stuckRemindSinceMs"].as_i64().is_some());
    *st.0.lock().unwrap() = Some("working".into());
    // 3. Own running subcli job with recent events-1.jsonl suppresses alert.
    let own_job = tmp.path().join("work/subcli/jobs/j-own");
    std::fs::create_dir_all(&own_job).unwrap();
    std::fs::write(own_job.join("meta.json"), r#"{"parentName":"worker","status":"running"}"#).unwrap();
    std::fs::write(own_job.join("events-1.jsonl"), "{}\n").unwrap();
    assert!(run(now_wall, 30).alerted.is_empty());
    // 4. Mark own job done; add other seat's reply + other seat's running subcli job -> STILL alerts!
    std::fs::write(own_job.join("meta.json"), r#"{"parentName":"worker","status":"done"}"#).unwrap();
    std::fs::create_dir_all(tmp.path().join("work/coordination")).unwrap();
    std::fs::write(tmp.path().join("work/coordination/other-reply.md"), "done").unwrap();
    let other_job = tmp.path().join("work/subcli/jobs/j-other");
    std::fs::create_dir_all(&other_job).unwrap();
    std::fs::write(other_job.join("meta.json"), r#"{"parentName":"reviewer","status":"running"}"#).unwrap();
    std::fs::write(other_job.join("events-1.jsonl"), "{}\n").unwrap();
    assert_eq!(run(now_wall, 30).alerted, vec!["worker"]);
    // 5. Rotating / idle / booting guards + no-leader ledger-only path.
    let mut rot_labels = BTreeMap::new();
    rot_labels.insert("codinghub.lifecycle".into(), "rotating".into());
    *term.snap.lock().unwrap() = Some(live_snap(rot_labels));
    assert!(run(now_wall + 60 * 60_000, 30).alerted.is_empty());
    *term.snap.lock().unwrap() = Some(live_snap(BTreeMap::new()));
    *st.0.lock().unwrap() = Some("idle".into());
    assert!(run(now_wall + 61 * 60_000, 30).alerted.is_empty());
    assert!(load_ledger(&lp).machine["members"]["worker"]["stuckRemindHash"].is_null());
    *st.0.lock().unwrap() = Some("working".into());
    let mut l = load_ledger(&lp);
    member_state_mut(&mut l.machine, "worker")["reviveLaunching"] = Value::Bool(true);
    save_ledger(&l, &lp, Some(&env)).unwrap();
    assert!(run(now_wall + 100 * 60_000, 30).alerted.is_empty());
    let tmp2 = tempfile::tempdir().unwrap();
    setup_proj(tmp2.path(), false);
    let (env2, mail2) = (test_env(tmp2.path()), MockMail::new());
    let run2 = |t: i64| check_stuck_seats(&StuckReminderCtx {
        project_root: tmp2.path(), repo_root: None, env: &env2, now_ms: t, threshold_minutes: 30,
        terminal_io: &term, mail_sender: &mail2, seat_state_source: Some(&st), proc_root: tmp2.path(),
    });
    assert!(run2(1_700_000_000_000).alerted.is_empty());
    assert_eq!(run2(1_700_000_000_000 + 31 * 60_000).alerted, vec!["worker"]);
    assert!(mail2.0.lock().unwrap().is_empty());
}
