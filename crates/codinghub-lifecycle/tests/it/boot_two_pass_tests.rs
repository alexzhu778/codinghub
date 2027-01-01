//! Stage 229 S1 two-pass cold-boot watchdog & `reviveLaunching` lease tests.
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    watchdog_tick, with_cold_boot_pass, HealOutcome, WatchdogDeps, WatchdogTickContext,
};
use codinghub_lifecycle::{MailSender, SeatStateSource, TerminalIo};
use codinghub_project::roster;
use codinghub_rpc_types::CoreRpcError;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const T0: i64 = 1_767_243_600_000;

#[derive(Default, Clone)]
struct FakeMail;
impl MailSender for FakeMail {
    fn send_mail(&self, _: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult { mail_id: "m1".into() })
    }
    fn read_mail(&self, _: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _: &Path, _: &str) -> Result<(), MailSendError> { Ok(()) }
}

#[derive(Clone)]
struct FakeTerm(Arc<Mutex<Vec<TerminalSnapshot>>>);
impl FakeTerm {
    fn new(snaps: Vec<TerminalSnapshot>) -> Self { Self(Arc::new(Mutex::new(snaps))) }
    fn set(&self, snaps: Vec<TerminalSnapshot>) { *self.0.lock().unwrap() = snaps; }
}
impl TerminalIo for FakeTerm {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(self.0.lock().unwrap().clone()) }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(self.0.lock().unwrap().iter().find(|s| s.hc_term == term || s.role == term).cloned())
    }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
    fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn set_label(&self, _: &str, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome { terminal: None, stdout: String::new(), stderr: String::new(), exit_code: 0 })
    }
    fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
}

struct StubSeatState;
impl SeatStateSource for StubSeatState {
    fn list_seat_states(&self, _: &Path) -> Result<Vec<Value>, CoreRpcError> { Ok(Vec::new()) }
    fn get_seat_state(&self, _: &Path, _: &str) -> Result<Option<Value>, CoreRpcError> { Ok(None) }
}

fn write_proc(proc_root: &Path, uptime_s: f64, pid: u32, comm: &str, start_ticks: u64, cmdline: &[&str]) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(proc_root.join("uptime"), format!("{uptime_s:.2} 0.00\n")).unwrap();
    std::fs::write(proc_root.join("meminfo"), "MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\n").unwrap();
    // fields after (comm): state(1) ppid(2) pgrp(3)..18 total before starttime(19th after state)
    let stat = format!("{pid} ({comm}) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start_ticks} 0 0\n");
    std::fs::write(dir.join("stat"), stat).unwrap();
    let mut raw = Vec::new();
    for a in cmdline { raw.extend_from_slice(a.as_bytes()); raw.push(0); }
    std::fs::write(dir.join("cmdline"), raw).unwrap();
}

fn snap(role: &str, term: &str, pid: i64, argv: &[&str]) -> TerminalSnapshot {
    TerminalSnapshot {
        role: role.into(), name: Some(term.into()), hc_term: term.into(),
        address: Some(format!("addr-{term}")), engine: "claude".into(), native_id: None,
        live: true, state: Some("live".into()), status_app: None,
        fg_pid: Some(pid), pid: Some(pid),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        fg_argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: None, labels: BTreeMap::new(), env: BTreeMap::new(),
    }
}

fn setup_proj(dir: &Path, roles: &[(&str, &str, &str)]) -> (PathBuf, PathBuf, roster::Roster) {
    let root = dir.join("proj");
    let proc_root = root.join("proc");
    let home = root.join("home");
    std::fs::create_dir_all(root.join("ledger")).unwrap();
    std::fs::create_dir_all(root.join("work/status")).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut md = String::from(
        "mode: M\nfull_access: true\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n",
    );
    for (r, pos, term) in roles {
        md.push_str(&format!("| {r} | {pos} | claude | {term} | sess-{r} | {} | — | local | 在岗 | |\n", home.display()));
        std::fs::write(root.join("work/status").join(format!("{r}.md")), "# status\n🟢 idle\n").unwrap();
    }
    std::fs::write(root.join("ledger/roster.md"), &md).unwrap();
    let r = roster::parse_roster(&root).unwrap();
    (root, proc_root, r)
}

fn base_ctx(root: &Path, proc_root: &Path, roster: roster::Roster, now_ms: i64) -> WatchdogTickContext {
    WatchdogTickContext {
        root: root.to_path_buf(), roster, now_ms, proc_root: proc_root.to_path_buf(),
        env: HashMap::from([("CODINGHUB_TEST".into(), "1".into()), ("WATCHDOG_NO_SEND".into(), "1".into())]),
        is_s_mode: false, health_probe_port: None, health_probe_log_path: None,
        rotate_settings_override: None, rotate_settings_path: None,
    }
}

#[test]
fn s1_pass1_heals_young_bare_shell_with_stale_idle_and_ordinary_tick_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-leader")]);
    // Shell age = 5s (< 30s) with stale `🟢 idle` status file
    write_proc(&proc_root, 105.0, 5001, "bash", 10_000, &["-bash"]);
    let term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", 5001, &["-bash"])]));
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term, Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(move |_| { c2.fetch_add(1, Ordering::SeqCst); HealOutcome { ok: true, term: Some("t-leader".into()), ..Default::default() } }));

    // Ordinary restart (cold_boot_pass = None): young bare shell (<30s) is NOT healed
    let mut ctx0 = base_ctx(&root, &proc_root, r.clone(), T0);
    let out0 = with_cold_boot_pass(None, || watchdog_tick(&mut ctx0, &deps));
    assert_eq!(out0.healed, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Cold-boot Pass 1: bypasses 30s threshold & stale `🟢 idle` and heals immediately
    let mut ctx1 = base_ctx(&root, &proc_root, r, T0 + 1_000);
    let out1 = with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx1, &deps));
    assert_eq!(out1.healed, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn s1_pass1_heals_missing_unrecovered_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-missing")]);
    std::fs::write(proc_root.join("meminfo"), "MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\n").unwrap();
    let term = Arc::new(FakeTerm::new(vec![])); // herdr did NOT recover t-missing
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term, Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.hc_core_reachable = Some(Arc::new(|| true));
    deps.heal = Some(Arc::new(move |_| { c2.fetch_add(1, Ordering::SeqCst); HealOutcome { ok: true, term: Some("t-missing".into()), ..Default::default() } }));

    let mut ctx = base_ctx(&root, &proc_root, r, T0);
    let out = with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx, &deps));
    assert_eq!(out.healed, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn s1_pass2_protects_exec_slow_start_same_pid_starttime_and_retries_crash_back_to_bare_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-leader")]);
    write_proc(&proc_root, 105.0, 5002, "bash", 10_000, &["-bash"]);
    let term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", 5002, &["-bash"])]));
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term.clone(), Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(move |_| { c2.fetch_add(1, Ordering::SeqCst); HealOutcome { ok: true, term: Some("t-leader".into()), ..Default::default() } }));

    // Pass 1 heals and writes reviveLaunching lease (TTL 120s)
    let mut ctx1 = base_ctx(&root, &proc_root, r.clone(), T0);
    assert_eq!(with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx1, &deps)).healed, 1);

    // At +60s: revive used `exec` -> SAME PID (5002) & SAME starttime (10_000), but comm="claude"
    write_proc(&proc_root, 165.0, 5002, "claude", 10_000, &["claude", "--resume", "sess-leader"]);
    term.set(vec![snap("leader", "t-leader", 5002, &["claude", "--resume", "sess-leader"])]);
    let mut ctx2 = base_ctx(&root, &proc_root, r.clone(), T0 + 60_000);
    let out2 = with_cold_boot_pass(Some(2), || watchdog_tick(&mut ctx2, &deps));
    assert_eq!(out2.healed, 0, "Pass 2 must NOT double-revive exec slow-start");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Now simulate crash back to bare shell >= 10s after a fresh Pass 1 heal
    write_proc(&proc_root, 205.0, 5002, "bash", 10_000, &["-bash"]);
    term.set(vec![snap("leader", "t-leader", 5002, &["-bash"])]);
    let mut ctx3 = base_ctx(&root, &proc_root, r.clone(), T0 + 200_000);
    assert_eq!(with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx3, &deps)).healed, 1);
    let mut ctx4 = base_ctx(&root, &proc_root, r, T0 + 260_000);
    let out4 = with_cold_boot_pass(Some(2), || watchdog_tick(&mut ctx4, &deps));
    assert_eq!(out4.healed, 1, "Pass 2 must invalidate lease and retry when crashed back to bare shell >=10s");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn s1_pass2_retries_when_pass1_heal_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-leader")]);
    write_proc(&proc_root, 105.0, 5003, "bash", 10_000, &["-bash"]);
    let term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", 5003, &["-bash"])]));
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term, Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(move |_| {
        let n = c2.fetch_add(1, Ordering::SeqCst);
        if n == 0 { HealOutcome { ok: false, reason: Some("spawn_err".into()), ..Default::default() } }
        else { HealOutcome { ok: true, term: Some("t-leader".into()), ..Default::default() } }
    }));

    let mut ctx1 = base_ctx(&root, &proc_root, r.clone(), T0);
    assert_eq!(with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx1, &deps)).healed, 0);
    let mut ctx2 = base_ctx(&root, &proc_root, r, T0 + 60_000);
    assert_eq!(with_cold_boot_pass(Some(2), || watchdog_tick(&mut ctx2, &deps)).healed, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn s1_blocker4_cold_boot_skips_rotating_seat_and_query_error_unknown_seat() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-leader"), ("dev", "dev", "t-dev")]);
    std::fs::write(proc_root.join("meminfo"), "MemTotal: 16000000 kB\nMemAvailable: 12000000 kB\n").unwrap();
    let term = Arc::new(FakeTerm::new(vec![]));
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term, Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.hc_core_reachable = Some(Arc::new(|| true));
    // leader is rotating (even with empty labels due to error); dev has a transient query error (error=true, not_found=false).
    deps.is_role_rotating = Some(Arc::new(|_, role, _| if role == "leader" { Some("rotating".into()) } else { None }));
    deps.get_observation = Some(Arc::new(|m| {
        if m.role == "leader" {
            codinghub_lifecycle::watchdog::TerminalObservation { error: true, not_found: true, ..Default::default() }
        } else {
            codinghub_lifecycle::watchdog::TerminalObservation { error: true, not_found: false, ..Default::default() }
        }
    }));
    deps.heal = Some(Arc::new(move |_| { c2.fetch_add(1, Ordering::SeqCst); HealOutcome { ok: true, term: Some("t".into()), ..Default::default() } }));

    let mut ctx = base_ctx(&root, &proc_root, r, T0);
    let out = with_cold_boot_pass(Some(1), || watchdog_tick(&mut ctx, &deps));
    assert_eq!(out.healed, 0, "Pass 1 must NOT heal rotating seat or unknown query-error seat");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn s1_blocker5_mid_run_hc_core_recovery_triggers_pass1_and_pass2() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, proc_root, r) = setup_proj(tmp.path(), &[("leader", "leader", "t-leader")]);
    write_proc(&proc_root, 105.0, 5004, "bash", 10_000, &["-bash"]);
    let term = Arc::new(FakeTerm::new(vec![snap("leader", "t-leader", 5004, &["-bash"])]));
    // Pre-seed hcCoreDown=true as if herdr-core was down in the previous tick
    let lp = codinghub_lifecycle::watchdog::ledger_path_for(&root, false);
    let mut led = codinghub_lifecycle::watchdog::load_ledger(&lp);
    led.machine = serde_json::json!({ "hcCoreDown": true });
    codinghub_lifecycle::watchdog::save_ledger(&led, &lp, None).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let mut deps = WatchdogDeps::new(term, Arc::new(FakeMail), Arc::new(StubSeatState));
    deps.heal = Some(Arc::new(move |_| {
        let n = c2.fetch_add(1, Ordering::SeqCst);
        if n == 0 { HealOutcome { ok: false, reason: Some("transient".into()), ..Default::default() } }
        else { HealOutcome { ok: true, term: Some("t-leader".into()), ..Default::default() } }
    }));

    // Ordinary tick (cold_boot_pass = None) sees hcCoreDown: true -> false -> acts as Pass 1 immediately
    let mut ctx1 = base_ctx(&root, &proc_root, r.clone(), T0);
    let _ = with_cold_boot_pass(None, || watchdog_tick(&mut ctx1, &deps));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "recovery tick must attempt Pass 1 immediately on young bare shell");
    let led1 = codinghub_lifecycle::watchdog::load_ledger(&lp);
    assert_eq!(led1.machine.get("hcCoreDown").and_then(Value::as_bool), Some(false));
    assert_eq!(led1.machine.get("hcRecoveryPass2DueAtMs").and_then(Value::as_i64), Some(T0 + 60_000));

    // At +60s, ordinary tick consumes hcRecoveryPass2DueAtMs as Pass 2 and retries the failed Pass 1
    let mut ctx2 = base_ctx(&root, &proc_root, r, T0 + 60_000);
    let out2 = with_cold_boot_pass(None, || watchdog_tick(&mut ctx2, &deps));
    assert_eq!(out2.healed, 1, "Pass 2 at +60s must retry and heal");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let led2 = codinghub_lifecycle::watchdog::load_ledger(&lp);
    assert!(led2.machine.get("hcRecoveryPass2DueAtMs").is_none(), "Pass 2 due marker must be cleared");
}
