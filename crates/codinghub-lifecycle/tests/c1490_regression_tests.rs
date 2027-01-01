//! C1490 regression tests (lifecycle final-round fixes):
//! system `flock` replacing the exec slot (real dual-process
//! holder, force takeover, fd handoff, adoption handshake),
//! interruptible worker waits + single finalize claim + keep
//! released only when this surgery enabled it, schedule `firing`
//! recovery (found → booked ok / missing → missed, never resent;
//! edit/toggle clear), watchdog ordering (lock before label,
//! retry booked before launch, double-keyed seat map) + health
//! probe line-end panic, capture/backfill separation (`/new`
//! draft-stash gate, kimi prefix unification, opencode realpath
//! + full snapshot, by-directory multi-candidate refusal),
//!   lock-centric `rotate.active`, and six-engine end-to-end
//!   capture. Everything writes only into `tempfile` isolation
//!   dirs; the one dual-process test spawns this test binary as a
//!   flock holder child.
#![allow(clippy::too_many_arguments)]

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_exec, cmd_force, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::surgery::{
    FinalizeFailedParams, capture_new_native_id,
    finalize_failed_surgery, list_engine_session_ids_default,
    lookup_native_id_by_cwd_default,
};
use codinghub_lifecycle::rotate::worker::{
    WorkerSignalController, finalize_worker_abort_on_signal, sleep_interruptible,
};
use codinghub_lifecycle::rotate::{
    DetachedWorkerReq, HcResult, ListSessionsCtx, LogFn, LookupNativeIdCtx,
    NativeIdLookupOutcome, RotateCaller, RotateDeps, RotateTermObs, hc_result_via_terminal_io,
};
use codinghub_lifecycle::schedules::{
    ScheduleDelivery, ScheduleDeliveryResult, ToggleOptions, UpsertOptions, schedules_file_path,
    tick_project_schedules, toggle_schedule, upsert_schedule,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    HealOutcome, HealRequest, LookupNativeIdRequest, TerminalObservation, WatchdogDeps,
    WatchdogLedger, WatchdogTickContext, describe_health_probe_line, fetch_core_seat_state_map,
    lookup_native_id_default, transition_to_rotating_blocked, try_backfill_native_id,
    BackfillParams, watchdog_tick,
};
use codinghub_lifecycle::{LifecycleService, MailSender, SeatStateSource, TerminalIo};
use codinghub_project::roster::{self, RosterMember};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{CoreRpcError, RotateActionParams, RotateSettings};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const T0: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------------------
// Fakes + helpers (mirrors the block10/block4 fixture shapes)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct FakeMailSender {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: Arc<Mutex<Vec<String>>>,
}

impl MailSender for FakeMailSender {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut g = self.sent.lock().expect("sent");
        g.push(req.clone());
        Ok(OutboundMailResult {
            mail_id: format!("mail-{}", g.len()),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, to: &str) -> Result<(), MailSendError> {
        self.kicks.lock().expect("kicks").push(to.to_string());
        Ok(())
    }
}

#[derive(Default, Clone)]
struct FakeTerminalIo {
    snapshots: Vec<TerminalSnapshot>,
    keeps: Arc<Mutex<Vec<(String, bool)>>>,
    writes: Arc<Mutex<Vec<String>>>,
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snapshots.clone())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes
            .lock()
            .expect("writes")
            .push(format!("{term}:{text}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        _req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn set_keep(&self, term: &str, keep: bool) -> Result<(), CoreRpcError> {
        self.keeps
            .lock()
            .expect("keeps")
            .push((term.to_string(), keep));
        Ok(())
    }
}

struct StubSeatStateSource;

impl SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &Path,
    ) -> Result<Vec<Value>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(
        &self,
        _project_root: &Path,
        _role: &str,
    ) -> Result<Option<Value>, CoreRpcError> {
        Ok(None)
    }
}

type CallLog = Arc<Mutex<Vec<String>>>;

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

const ROSTER_AGY: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | agy | t-leader | sess-leader | — | — | local | 在岗 | |\n";

const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn write_bytes(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

fn write_roster(root: &Path, text: &str) {
    write_file(&root.join("ledger").join("roster.md"), text);
}

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

/// Same shape as the crate's `millis_to_iso` (JS `toISOString`).
fn iso_of(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Utc
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(T0));
    Arc::new(move || base.fetch_add(3, Ordering::SeqCst))
}

fn obs_old() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: None,
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_654),
        fg_argv: "claude --resume sess-leader".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let mut deps = RotateDeps::new(
        Arc::new(FakeTerminalIo::default()) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
    );
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
        ("HC_BIN", "fake-hc"),
        ("ROTATE_POLL_MS", "1"),
    ]);
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_hc
            .lock()
            .expect("calls")
            .push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    deps.hc_get = Some(Arc::new(move |_term: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_term: &str| String::new()));
    deps.now_fn = Some(advancing_clock());
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.poll_ms_fn = Some(Arc::new(|| 1));
    deps.signal_pid = Some(Arc::new(|_, _| false));
    deps.is_pid_alive = Some(Arc::new(|pid: i64, _root: &Path| {
        pid == std::process::id() as i64
    }));
    deps.write_pty = Some(Arc::new(|_, _| {}));
    deps.engine_wait_ms_fn = Some(Arc::new(|| 50));
    deps.new_id_timeout_ms_fn = Some(Arc::new(|| 50));
    deps.first_sentence_wait_ms = Some(0);
    deps.proc_root = Some(home.join("proc-fake"));
    deps.host_home = Some(home.to_path_buf());
    deps
}

fn params_for(root: &Path, role: &str, caller: RotateCaller, opts: CmdOpts) -> CmdParams {
    let (roster, member) =
        resolve_rotate_context(root, role).expect("resolve rotate context");
    CmdParams {
        root: root.to_path_buf(),
        roster,
        member,
        caller,
        opts,
        worker_nonce: None,
    }
}

fn write_lock(root: &Path, role: &str, patch: Value) {
    rotate_lock::write_rotate_lock(root, role, &patch).expect("write rotate lock");
}

fn pending_path(root: &Path, role: &str) -> PathBuf {
    codinghub_lifecycle::rotate::handoff::pending_handoff_path(root, role)
        .expect("pending path")
}

fn exec_lock_json() -> Value {
    json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "oldNativeId": "sess-leader", "hcTerm": "t-leader", "engine": "claude", "startedAt": T0})
}

fn human_caller(project_root: Option<PathBuf>) -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::from("/tmp/ch185-caller-cwd"),
        project_root,
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

fn proc_start_time_of(pid: i64) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rp = stat.rfind(')')?;
    stat[rp + 2..].split_whitespace().nth(19).map(|s| s.trim().to_string())
}

fn wait_ready_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

fn real_signal(pid: i64, sig: &str) -> bool {
    let signum = match sig {
        "SIGTERM" => libc::SIGTERM,
        "SIGKILL" => libc::SIGKILL,
        "SIGINT" => libc::SIGINT,
        _ => return false,
    };
    unsafe { libc::kill(pid as i32, signum) == 0 }
}

// ---------------------------------------------------------------------------
// §I flock: true dual-process holder (this test binary as child)
// ---------------------------------------------------------------------------

/// Holder-process entrypoint: only active when the parent test
/// spawns this binary with `CODINGHUB_C1490_HOLD_FLOCK=1`. Acquires
/// the real per-seat flock, signals readiness via a file holding
/// its pid, then sleeps until killed. In a normal test run it
/// returns immediately.
#[test]
fn c1490_child_flock_holder() {
    if std::env::var("CODINGHUB_C1490_HOLD_FLOCK").as_deref() != Ok("1") {
        return;
    }
    if std::env::var("CODINGHUB_C1490_HOLD_IGNORE_TERM").as_deref() == Ok("1") {
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    let root = PathBuf::from(
        std::env::var("CODINGHUB_C1490_HOLD_ROOT").expect("hold root env"),
    );
    let role = std::env::var("CODINGHUB_C1490_HOLD_ROLE").unwrap_or_else(|_| "leader".to_string());
    let ready = PathBuf::from(
        std::env::var("CODINGHUB_C1490_HOLD_READY").expect("hold ready env"),
    );
    let guard = rotate_lock::try_acquire_rotate_flock(&root, &role)
        .expect("holder flock open")
        .expect("holder must acquire the flock");
    write_file(&ready, &format!("{}\n", std::process::id()));
    // Hold until the parent kills us (SIGKILL in most scenarios);
    // the guard stays bound (and flocked) for the whole loop.
    let _held = &guard;
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn spawn_flock_holder(
    root: &Path,
    role: &str,
    ready: &Path,
    ignore_term: bool,
) -> std::process::Child {
    let exe = std::env::current_exe().expect("current exe");
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["c1490_child_flock_holder", "--exact", "--nocapture"])
        .env("CODINGHUB_C1490_HOLD_FLOCK", "1")
        .env("CODINGHUB_C1490_HOLD_ROOT", root)
        .env("CODINGHUB_C1490_HOLD_ROLE", role)
        .env("CODINGHUB_C1490_HOLD_READY", ready)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if ignore_term {
        cmd.env("CODINGHUB_C1490_HOLD_IGNORE_TERM", "1");
    }
    cmd.spawn().expect("spawn flock holder child")
}

fn exec_fixture(root: &Path, home: &Path, calls: &CallLog) -> (RotateDeps, CmdParams) {
    write_roster(root, ROSTER_TWO);
    let deps = base_deps(home, calls, obs_old());
    write_lock(root, "leader", exec_lock_json());
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let params = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
    (deps, params)
}

/// §I.6①+③: a real second process holding the flock blocks
/// `cmd_exec` with `rotate_in_progress`; SIGKILL of the holder
/// releases the flock immediately (kernel release, no pid
/// guessing) and a fresh exec proceeds. The lock file survives.
#[test]
fn c1490_flock_dual_process_exec_blocked_then_sigkill_releases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let (mut deps, params) = exec_fixture(&root, &home, &calls);
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_c = Arc::clone(&spawns);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |_req: &DetachedWorkerReq| {
        spawns_c.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }));

    let ready = dir.path().join("holder-ready.txt");
    let mut holder = spawn_flock_holder(&root, "leader", &ready, false);
    assert!(
        wait_ready_file(&ready, Duration::from_secs(15)),
        "holder child never acquired the flock"
    );

    // While the holder lives: primitive refuses, cmd_exec refuses
    // with rotate_in_progress (exit 5) and never spawns.
    let blocked = rotate_lock::try_acquire_rotate_flock(&root, "leader").expect("flock probe");
    assert!(blocked.is_none(), "second acquirer must see the flock busy");
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("exec must be refused");
    assert_eq!(err.code, 5, "{err:?}");
    assert_eq!(err.wire_code.as_deref(), Some("rotate_in_progress"), "{err:?}");
    assert_eq!(spawns.load(Ordering::SeqCst), 0, "no worker may spawn");

    // SIGKILL the holder: the kernel releases the flock at once.
    holder.kill().expect("SIGKILL holder");
    let _ = holder.wait();
    let guard = rotate_lock::try_acquire_rotate_flock(&root, "leader")
        .expect("flock probe after kill")
        .expect("flock must be free immediately after SIGKILL");
    drop(guard);
    let flock_file = rotate_lock::RotateFlockGuard::path(&root, "leader").expect("flock path");
    assert!(flock_file.exists(), "lock file is never deleted: {flock_file:?}");

    // And the full exec path proceeds now.
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("exec proceeds after release");
    assert!(outcome.started, "{outcome:?}");
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
}

/// §I.6②: human force vs watchdog-side holder — the holder took
/// the flock the way `spawn_rotate_hard_fallback_default` does;
/// `cmd_force` (human) takes over: SIGTERM the recorded owner,
/// flock acquired, worker spawned, exactly one launch wins.
#[test]
fn c1490_cmd_force_takes_over_watchdog_flock_holder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    write_roster(&root, ROSTER_AGY);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_c = Arc::clone(&spawns);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |_req: &DetachedWorkerReq| {
        spawns_c.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }));
    let signals: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let signals_c = Arc::clone(&signals);
    deps.signal_pid = Some(Arc::new(move |pid: i64, sig: &str| {
        signals_c.lock().expect("signals").push((pid, sig.to_string()));
        real_signal(pid, sig)
    }));
    deps.env.insert("ROTATE_FLOCK_FORCE_TERM_MS".to_string(), "3000".to_string());
    deps.env.insert("ROTATE_FLOCK_FORCE_KILL_MS".to_string(), "3000".to_string());
    let params = params_for(&root, "leader", RotateCaller::human(), CmdOpts::default());

    let ready = dir.path().join("holder-ready.txt");
    let mut holder = spawn_flock_holder(&root, "leader", &ready, false);
    assert!(wait_ready_file(&ready, Duration::from_secs(15)), "holder never ready");
    let holder_pid: i64 = std::fs::read_to_string(&ready)
        .expect("ready pid")
        .trim()
        .parse()
        .expect("holder pid");
    // Record the holder as the lock owner (pid + startTime), the
    // identity the force takeover may signal.
    let mut lock_patch = exec_lock_json();
    lock_patch["pid"] = json!(holder_pid);
    if let Some(st) = proc_start_time_of(holder_pid) {
        lock_patch["startTime"] = json!(st);
    }
    write_lock(&root, "leader", lock_patch);
    deps.is_pid_alive = Some(Arc::new(move |pid: i64, _root: &Path| {
        pid == std::process::id() as i64
    }));
    deps.proc_root = Some(PathBuf::from("/proc"));

    let outcome = cmd_force(&params, &deps, &noop_log()).expect("force takes over and spawns");
    assert!(outcome.started, "{outcome:?}");
    assert_eq!(spawns.load(Ordering::SeqCst), 1, "exactly one worker spawned");
    let seen = signals.lock().expect("signals").clone();
    assert!(
        seen.iter().any(|(pid, sig)| *pid == holder_pid && sig == "SIGTERM"),
        "force must SIGTERM the lock owner first: {seen:?}"
    );
    // Holder is dead (SIGTERM sufficed; no SIGKILL needed).
    let dead = wait_ready_exit(&mut holder, Duration::from_secs(5));
    assert!(dead, "holder should be gone after takeover");
    assert!(
        !seen.iter().any(|(_, sig)| sig == "SIGKILL"),
        "no SIGKILL needed when SIGTERM releases: {seen:?}"
    );
}

fn wait_ready_exit(child: &mut std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return false,
        }
    }
}

/// §I.4 primitive: a TERM-ignoring holder is escalated to SIGKILL
/// after the (injected short) grace, and the flock is only handed
/// out once really held.
#[test]
fn c1490_flock_force_escalates_sigterm_to_sigkill() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let ready = dir.path().join("holder-ready.txt");
    let mut holder = spawn_flock_holder(&root, "leader", &ready, true);
    assert!(wait_ready_file(&ready, Duration::from_secs(15)), "holder never ready");
    let holder_pid: i64 = std::fs::read_to_string(&ready)
        .expect("ready pid")
        .trim()
        .parse()
        .expect("holder pid");
    let mut patch = exec_lock_json();
    patch["pid"] = json!(holder_pid);
    if let Some(st) = proc_start_time_of(holder_pid) {
        patch["startTime"] = json!(st);
    }
    write_lock(&root, "leader", patch);

    let signals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let signals_c = Arc::clone(&signals);
    let opts = rotate_lock::RotateFlockForceOpts {
        proc_root: Some(PathBuf::from("/proc")),
        signal_pid: Some(Arc::new(move |pid: i64, sig: &str| {
            signals_c.lock().expect("signals").push(sig.to_string());
            real_signal(pid, sig)
        })),
        sleep_fn: None,
        term_wait_ms: 300,
        kill_wait_ms: 3_000,
    };
    let guard = rotate_lock::acquire_rotate_flock_with_force(&root, "leader", &opts)
        .expect("force acquire")
        .expect("flock must be taken after SIGKILL escalation");
    drop(guard);
    assert_eq!(
        signals.lock().expect("signals").clone(),
        vec!["SIGTERM".to_string(), "SIGKILL".to_string()],
        "TERM first, KILL after the grace"
    );
    assert!(wait_ready_exit(&mut holder, Duration::from_secs(5)), "holder must be dead");
    let flock_file = rotate_lock::RotateFlockGuard::path(&root, "leader").expect("flock path");
    assert!(flock_file.exists(), "lock file survives takeover");
}

/// §I.3: the flock fd handed to a spawned child keeps the lock
/// alive after the parent drops its copy (zero-gap handoff), and
/// `adopt_fd` resets FD_CLOEXEC on the inherited fd.
#[test]
fn c1490_flock_fd_handoff_keeps_lock_without_gap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let guard = rotate_lock::try_acquire_rotate_flock(&root, "leader")
        .expect("acquire")
        .expect("guard");
    let fd = guard.fd();
    assert!(fd > 2, "flock fd: {fd}");
    guard.clear_cloexec();
    // Spawn through the real detached-worker fork spawner (std
    // Command would close the inherited fd before exec): a tiny
    // script that execs sleep, carrying the flock fd across.
    let script = dir.path().join("holder.sh");
    write_file(&script, "#!/bin/sh\nexec sleep 30\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod holder script");
    }
    let req = DetachedWorkerReq {
        root: root.clone(),
        role: "leader".to_string(),
        lock_fd: Some(fd),
        ..Default::default()
    };
    let child_pid = codinghub_lifecycle::rotate::spawn_detached_worker_exe(&script, &req)
        .expect("fork-spawn holder");
    assert!(child_pid > 0);
    // Parent still holds its copy: busy.
    assert!(
        rotate_lock::try_acquire_rotate_flock(&root, "leader")
            .expect("probe")
            .is_none()
    );
    drop(guard);
    // Parent copy gone, child dup keeps the OFD (and flock) alive.
    let still_busy = rotate_lock::try_acquire_rotate_flock(&root, "leader")
        .expect("probe")
        .is_none();
    // Kill the holder regardless of the assertion so no sleep leaks.
    unsafe {
        libc::kill(child_pid as i32, libc::SIGKILL);
    }
    assert!(still_busy, "inherited fd must hold the flock with zero gap");
    // Reaped by the spawner's waiter thread; poll for the release.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if rotate_lock::try_acquire_rotate_flock(&root, "leader")
            .expect("probe")
            .is_some()
        {
            break;
        }
        assert!(Instant::now() < deadline, "flock must release after holder death");
        std::thread::sleep(Duration::from_millis(10));
    }
    // (fallthrough into the cloexec checks below; child already dead)
    let _ = child_pid;

    // adopt_fd: sets FD_CLOEXEC back on the inherited fd.
    let guard2 = rotate_lock::try_acquire_rotate_flock(&root, "leader")
        .expect("acquire2")
        .expect("guard2");
    let dup_fd = unsafe { libc::dup(guard2.fd()) };
    assert!(dup_fd > 2);
    let adopted = rotate_lock::RotateFlockGuard::adopt_fd(dup_fd, guard2.lock_path().to_path_buf());
    let flags = unsafe { libc::fcntl(dup_fd, libc::F_GETFD) };
    assert!(flags >= 0 && (flags & libc::FD_CLOEXEC) != 0, "CLOEXEC must be set on adopt");
    drop(adopted);
    drop(guard2);
}

/// §I.5: a spawned worker that never reports adoption fails the
/// launch honestly (exit 7, lock cleared, child terminated); one
/// that reports `workerAdoptedAt` earns `started` + real pid.
#[test]
fn c1490_exec_adoption_timeout_fails_and_marker_succeeds() {
    // --- timeout path ---
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let (mut deps, params) = exec_fixture(&root, &home, &calls);
    deps.worker_adoption_timeout_ms = Some(300);
    deps.is_pid_alive = Some(Arc::new(|_pid: i64, _root: &Path| true));
    let children: Arc<Mutex<Vec<std::process::Child>>> = Arc::new(Mutex::new(Vec::new()));
    let children_c = Arc::clone(&children);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |_req: &DetachedWorkerReq| {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id() as i64;
        children_c.lock().expect("children").push(child);
        Ok(pid)
    }));
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("adoption must fail");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("未接手"), "{}", err.message);
    assert!(
        rotate_lock::read_rotate_lock(&root, "leader").is_none(),
        "failed adoption clears the lock"
    );
    // Launcher terminated the unadopted child.
    {
        let mut guard = children.lock().expect("children");
        let child = guard.first_mut().expect("sleep child");
        assert!(
            wait_ready_exit(child, Duration::from_secs(5)),
            "unadopted child must be terminated"
        );
    }

    // --- marker path ---
    let dir2 = tempfile::tempdir().expect("tempdir");
    let root2 = dir2.path().join("proj");
    let home2 = dir2.path().join("home");
    std::fs::create_dir_all(&root2).expect("root2");
    std::fs::create_dir_all(&home2).expect("home2");
    let calls2: CallLog = Arc::new(Mutex::new(Vec::new()));
    let (mut deps2, params2) = exec_fixture(&root2, &home2, &calls2);
    deps2.worker_adoption_timeout_ms = Some(3_000);
    deps2.is_pid_alive = Some(Arc::new(|_pid: i64, _root: &Path| true));
    let children2: Arc<Mutex<Vec<std::process::Child>>> = Arc::new(Mutex::new(Vec::new()));
    let children2_c = Arc::clone(&children2);
    deps2.spawn_detached_worker_fn = Some(Arc::new(move |req: &DetachedWorkerReq| {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id() as i64;
        children2_c.lock().expect("children").push(child);
        let _ = rotate_lock::mark_worker_adopted(
            &req.root,
            &req.role,
            req.worker_nonce.as_deref().unwrap_or(""),
            codinghub_lifecycle::traits::now_ms(),
        );
        Ok(pid)
    }));
    let outcome = cmd_exec(&params2, &deps2, &noop_log()).expect("adoption succeeds");
    assert!(outcome.started, "{outcome:?}");
    let child_pid = outcome.pid.expect("real pid reported");
    assert!(child_pid > 0);
    // C1501 §I.2: the launcher never wrote the spawn pid into the
    // lock — the fake worker (this test process) stamped its own
    // pid at adoption, plus this launch's adopted nonce.
    let adopted_lock = rotate_lock::read_rotate_lock(&root2, "leader").expect("lock");
    assert_eq!(
        adopted_lock.get("pid").and_then(Value::as_i64),
        Some(std::process::id() as i64),
        "lock pid is the worker's self-report, not the launcher's writeback: {adopted_lock}"
    );
    assert_eq!(
        adopted_lock.get("workerAdoptedNonce").and_then(Value::as_str),
        adopted_lock.get("workerNonce").and_then(Value::as_str),
        "adopted nonce binds this launch: {adopted_lock}"
    );
    let mut guard = children2.lock().expect("children2");
    let child = guard.first_mut().expect("sleep child");
    let _ = child.kill();
    let _ = child.wait();
}

/// C1501 §I.1: writing a fresh worker credential clears the
/// previous launch's adoption markers, and the adoption wait
/// only counts a report carrying *this* launch's nonce (written
/// by the worker together with its own pid/startTime) — a stale
/// re-stamp under the old nonce never adopts.
#[test]
fn c1501_write_credential_clears_stale_adoption_and_await_requires_this_nonce() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let mut stale = exec_lock_json();
    stale["workerNonce"] = json!("stale-nonce");
    stale["workerAdoptedAt"] = json!(111);
    stale["workerAdoptedNonce"] = json!("stale-nonce");
    write_lock(&root, "leader", stale);

    let nonce = codinghub_lifecycle::rotate::write_worker_credential_to_lock(
        &root,
        "leader",
        &RotateCaller::human(),
    )
    .expect("credential write");
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(
        lock.get("workerNonce").and_then(Value::as_str),
        Some(nonce.as_str()),
        "{lock}"
    );
    assert!(lock.get("workerAdoptedAt").is_none(), "stale adoptedAt cleared: {lock}");
    assert!(
        lock.get("workerAdoptedNonce").is_none(),
        "stale adoptedNonce cleared: {lock}"
    );

    // A stale worker re-stamping the OLD nonce must not satisfy
    // this launch's adoption wait.
    rotate_lock::mark_worker_adopted(&root, "leader", "stale-nonce", T0).expect("stale mark");
    let err = rotate_lock::await_worker_adoption(&root, "leader", 424_242, 150, Some(&nonce), &|_| true)
        .expect_err("stale nonce must not adopt");
    assert!(err.contains("workerAdoptedNonce"), "{err}");

    // This launch's own report adopts, carrying the worker's
    // self pid/startTime.
    rotate_lock::mark_worker_adopted(&root, "leader", &nonce, T0 + 1).expect("mark");
    rotate_lock::await_worker_adoption(&root, "leader", 424_242, 1_000, Some(&nonce), &|_| true)
        .expect("this nonce adopts");
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(
        lock.get("workerAdoptedNonce").and_then(Value::as_str),
        Some(nonce.as_str()),
        "{lock}"
    );
    assert_eq!(
        lock.get("pid").and_then(Value::as_i64),
        Some(std::process::id() as i64),
        "worker stamps its own pid: {lock}"
    );
    assert!(
        lock.get("startTime")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "worker stamps its own startTime: {lock}"
    );

    // Any other expected nonce still refuses.
    let err2 = rotate_lock::await_worker_adoption(
        &root,
        "leader",
        424_242,
        120,
        Some("other-nonce"),
        &|_| true,
    )
    .expect_err("wrong nonce must not adopt");
    assert!(err2.contains("workerAdoptedNonce"), "{err2}");
}

/// C1501 §I.3: the shared unadopted-worker termination sends
/// SIGTERM first, escalates to SIGKILL only after the grace
/// expires with the process still alive, and confirms exit —
/// in that order — before the caller may clear the lock.
#[test]
fn c1501_terminate_unadopted_worker_escalates_term_to_kill_in_order() {
    // SIGTERM suffices: no SIGKILL.
    let alive = Arc::new(Mutex::new(true));
    let alive_sig = Arc::clone(&alive);
    let signals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let signals_sig = Arc::clone(&signals);
    let ok = rotate_lock::terminate_unadopted_worker_with_signal(
        4242,
        &move |_| *alive.lock().expect("alive"),
        &move |_, sig: &str| {
            signals_sig.lock().expect("signals").push(sig.to_string());
            if sig == "SIGTERM" {
                *alive_sig.lock().expect("alive") = false;
            }
            true
        },
    );
    assert!(ok, "confirmed exit after SIGTERM");
    assert_eq!(signals.lock().expect("signals").clone(), vec!["SIGTERM".to_string()]);

    // SIGTERM ignored: SIGKILL after the grace, then exit confirmed.
    let alive2 = Arc::new(Mutex::new(true));
    let alive2_sig = Arc::clone(&alive2);
    let signals2: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let signals2_sig = Arc::clone(&signals2);
    let ok2 = rotate_lock::terminate_unadopted_worker_with_signal(
        4242,
        &move |_| *alive2.lock().expect("alive"),
        &move |_, sig: &str| {
            signals2_sig.lock().expect("signals").push(sig.to_string());
            if sig == "SIGKILL" {
                *alive2_sig.lock().expect("alive") = false;
            }
            true
        },
    );
    assert!(ok2, "confirmed exit after SIGKILL escalation");
    assert_eq!(
        signals2.lock().expect("signals").clone(),
        vec!["SIGTERM".to_string(), "SIGKILL".to_string()],
        "TERM first, KILL after the grace"
    );

    // Unverifiable pid: no-op success, no signal sent.
    let signals3: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let signals3_sig = Arc::clone(&signals3);
    assert!(rotate_lock::terminate_unadopted_worker_with_signal(
        0,
        &|_| true,
        &move |_, sig: &str| {
            signals3_sig.lock().expect("signals").push(sig.to_string());
            true
        },
    ));
    assert!(signals3.lock().expect("signals").is_empty());
}

/// C1501 §I.4: two seats spawn workers concurrently through the
/// real fork spawner; seat B's still-running child must not
/// inherit seat A's flock fd — killing A's child releases A's
/// flock immediately while B's child lives on.
#[test]
fn c1501_dual_seat_child_does_not_inherit_other_seat_lock_fd() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let guard_a = rotate_lock::try_acquire_rotate_flock(&root, "leader")
        .expect("probe a")
        .expect("guard a");
    let guard_b = rotate_lock::try_acquire_rotate_flock(&root, "supervisor")
        .expect("probe b")
        .expect("guard b");
    let (fd_a, fd_b) = (guard_a.fd(), guard_b.fd());
    assert!(fd_a > 2 && fd_b > 2 && fd_a != fd_b, "fds {fd_a}/{fd_b}");

    let script = dir.path().join("holder.sh");
    write_file(&script, "#!/bin/sh\nexec sleep 30\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod holder script");
    }
    // Both spawns happen while *both* parent lock fds are open:
    // without the pre-exec close sweep each child inherits the
    // other's flock fd and keeps that seat locked past its own
    // worker's death.
    let req_a = DetachedWorkerReq {
        root: root.clone(),
        role: "leader".to_string(),
        lock_fd: Some(fd_a),
        ..Default::default()
    };
    let req_b = DetachedWorkerReq {
        root: root.clone(),
        role: "supervisor".to_string(),
        lock_fd: Some(fd_b),
        ..Default::default()
    };
    let pid_a = codinghub_lifecycle::rotate::spawn_detached_worker_exe(&script, &req_a)
        .expect("fork-spawn seat A child");
    let pid_b = codinghub_lifecycle::rotate::spawn_detached_worker_exe(&script, &req_b)
        .expect("fork-spawn seat B child");
    drop(guard_a);
    drop(guard_b);
    // Let both children finish setsid+exec (and the fd sweep).
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        rotate_lock::try_acquire_rotate_flock(&root, "leader").expect("probe").is_none(),
        "seat A flock held by its child"
    );
    assert!(
        rotate_lock::try_acquire_rotate_flock(&root, "supervisor").expect("probe").is_none(),
        "seat B flock held by its child"
    );

    unsafe {
        libc::kill(pid_a as i32, libc::SIGKILL);
    }
    // Seat A releases at once even though seat B's child still lives.
    let deadline = Instant::now() + Duration::from_secs(5);
    let freed_a = loop {
        if let Ok(Some(g)) = rotate_lock::try_acquire_rotate_flock(&root, "leader") {
            drop(g);
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(freed_a, "seat A flock must release while seat B child lives (no fd leak)");
    assert!(
        rotate_lock::try_acquire_rotate_flock(&root, "supervisor").expect("probe").is_none(),
        "seat B flock still held by its living child"
    );

    unsafe {
        libc::kill(pid_b as i32, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(g)) = rotate_lock::try_acquire_rotate_flock(&root, "supervisor") {
            drop(g);
            break;
        }
        assert!(Instant::now() < deadline, "seat B flock must release after its child dies");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// C1501 §II.2: when the signal thread (another thread) already
/// claimed the single finalization, `finalize_failed_surgery`
/// on this thread stands down immediately — no second pass, the
/// lock is left exactly as the claim owner left it.
#[test]
fn c1501_finalize_failed_surgery_stands_down_when_other_thread_claimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let controller = Arc::new(WorkerSignalController::new());
    deps.worker_signal = Some(controller.clone());
    write_lock(&root, "leader", exec_lock_json());

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let controller_c = Arc::clone(&controller);
    let claimer = std::thread::spawn(move || {
        assert!(controller_c.claim_finalize(), "claimer thread wins the claim");
        let _ = tx.send(());
        std::thread::sleep(Duration::from_millis(50));
    });
    rx.recv().expect("claim landed on the other thread");

    // This thread lost the claim: finalize must stand down and
    // leave the lock untouched for the claim owner.
    let _outcome = finalize_failed_surgery(
        &FinalizeFailedParams {
            root: Some(root.clone()),
            role: "leader".to_string(),
            hc_term: Some("t-leader".to_string()),
            reason: "loser must not finalize".to_string(),
            session_mutated: false,
            ..Default::default()
        },
        &deps,
        None,
    );
    assert!(
        rotate_lock::read_rotate_lock(&root, "leader").is_some(),
        "losing thread must not run a second finalization (lock untouched)"
    );
    let _ = claimer.join();
}

// ---------------------------------------------------------------------------
// §II signals: interruptible sleep, single claim, keep gating, hc keep
// ---------------------------------------------------------------------------

#[test]
fn c1490_sleep_interruptible_aborts_on_stop_and_completes() {
    // No stop: full duration elapses, returns true.
    let controller = WorkerSignalController::new();
    let started = Instant::now();
    assert!(controller.sleep_interruptible(Duration::from_millis(40)));
    assert!(started.elapsed() >= Duration::from_millis(40));

    // Stop mid-sleep: returns false promptly, not after 10s.
    let controller = Arc::new(WorkerSignalController::new());
    let controller_c = Arc::clone(&controller);
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        controller_c.request_stop();
    });
    let started = Instant::now();
    assert!(!sleep_interruptible(Duration::from_secs(10), &controller));
    assert!(started.elapsed() < Duration::from_secs(2), "must abort promptly");
    let _ = stopper.join();
}

#[test]
fn c1490_deps_sleep_interruptible_ms_aborts_long_wait() {
    let home = PathBuf::from("/tmp/ch185-c1490-home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let controller = Arc::new(WorkerSignalController::new());
    deps.worker_signal = Some(controller.clone());
    deps.sleep_fn = Some(Arc::new(|ms: i64| {
        std::thread::sleep(Duration::from_millis(ms.max(0) as u64));
    }));
    let controller_c = Arc::clone(&controller);
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        controller_c.request_stop();
    });
    let started = Instant::now();
    assert!(!deps.sleep_interruptible_ms(5_000));
    assert!(started.elapsed() < Duration::from_secs(2));
    let _ = stopper.join();

    // Without a controller the plain sleep path completes.
    deps.worker_signal = None;
    assert!(deps.sleep_interruptible_ms(5));
}

#[test]
fn c1490_finalize_failed_surgery_claims_finalize_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let controller = Arc::new(WorkerSignalController::new());
    deps.worker_signal = Some(controller.clone());
    write_lock(root.as_path(), "leader", exec_lock_json());

    // Ordinary error path: finalize claims the single finalization.
    let outcome = finalize_failed_surgery(
        &FinalizeFailedParams {
            root: Some(root.clone()),
            role: "leader".to_string(),
            hc_term: Some("t-leader".to_string()),
            reason: "ordinary failure".to_string(),
            session_mutated: false,
            ..Default::default()
        },
        &deps,
        None,
    );
    assert_eq!(outcome.pre_stop_fail, Some(true));
    assert!(controller.finalize_claimed(), "ordinary path must claim first");
    assert!(
        !controller.claim_finalize(),
        "exactly one claim: a second claimer (signal thread) stands down"
    );
    assert!(rotate_lock::read_rotate_lock(&root, "leader").is_none());
}

#[test]
fn c1490_abort_releases_keep_only_when_surgery_enabled_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let terminal = Arc::new(FakeTerminalIo::default());
    let keeps = Arc::clone(&terminal.keeps);
    let mut deps = base_deps(&home, &calls, obs_old());
    deps.terminal_io = terminal.clone() as Arc<dyn TerminalIo>;
    let controller = Arc::new(WorkerSignalController::new());
    deps.worker_signal = Some(controller.clone());

    // Surgery never enabled keep: abort must NOT touch the seat's
    // pre-existing keep setting, but still cleans the owned lock.
    write_lock(&root, "leader", exec_lock_json());
    let cleaned = finalize_worker_abort_on_signal(
        &root,
        "leader",
        "t-leader",
        &deps,
        "abort without keep",
    );
    assert!(cleaned, "owned lock cleanup still runs");
    assert!(
        keeps.lock().expect("keeps").is_empty(),
        "pre-existing seat keep must survive: {:?}",
        keeps.lock().expect("keeps")
    );

    // Surgery enabled keep: abort releases exactly that keep.
    write_lock(&root, "leader", exec_lock_json());
    controller.note_keep_enabled_by_surgery();
    let cleaned = finalize_worker_abort_on_signal(
        &root,
        "leader",
        "t-leader",
        &deps,
        "abort with keep",
    );
    assert!(cleaned);
    assert_eq!(
        keeps.lock().expect("keeps").clone(),
        vec![("t-leader".to_string(), false)],
        "only the surgery-enabled keep is released"
    );
}

#[test]
fn c1490_hc_keep_via_terminal_io_delegates_both_ways() {
    let io = FakeTerminalIo::default();
    let on = hc_result_via_terminal_io(
        &io,
        &["keep".to_string(), "t-1".to_string()],
    );
    assert_eq!(on.status, 0, "{on:?}");
    let off = hc_result_via_terminal_io(
        &io,
        &["keep".to_string(), "t-1".to_string(), "--off".to_string()],
    );
    assert_eq!(off.status, 0, "{off:?}");
    assert_eq!(
        io.keeps.lock().expect("keeps").clone(),
        vec![("t-1".to_string(), true), ("t-1".to_string(), false)]
    );
    let missing = hc_result_via_terminal_io(&io, &["keep".to_string()]);
    assert_ne!(missing.status, 0, "missing term must fail honestly");
}

/// Capture polling aborts on a stop signal instead of sleeping
/// through to its timeout (§II.1 integration).
#[test]
fn c1490_capture_aborts_on_stop_signal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let controller = Arc::new(WorkerSignalController::new());
    controller.request_stop();
    deps.worker_signal = Some(controller.clone());
    deps.extract_id_from_argv = Some(Arc::new(|_, _| None));
    deps.lookup_native_id = Some(Arc::new(|_, _| NativeIdLookupOutcome {
        native_id: None,
        how: Some("strict miss".to_string()),
    }));
    deps.list_engine_session_ids = Some(Arc::new(|_, _| Vec::new()));
    let out = capture_new_native_id(
        &deps,
        "t-leader",
        "claude",
        Some("sess-old"),
        dir.path(),
        &noop_log(),
        None,
    );
    assert!(!out.ok, "{out:?}");
    assert!(
        out.reason
            .as_deref()
            .unwrap_or_default()
            .contains("worker_signal_abort"),
        "{out:?}"
    );
}

// ---------------------------------------------------------------------------
// §III schedules: firing recovery
// ---------------------------------------------------------------------------

fn jan15_10am() -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis()
}

fn seed_daily_due(root: &Path, tick_now: i64) -> String {
    let created = upsert_schedule(
        root,
        &json!({
            "name": "每日简报",
            "to": "leader",
            "message": "请处理今日简报",
            "trigger": {"kind": "daily", "hour": 9, "minute": 30}
        }),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: tick_now - 86_400_000,
        },
    )
    .expect("seed daily");
    created.task["id"].as_str().expect("id").to_string()
}

fn read_disk_tasks(root: &Path) -> Vec<Value> {
    let raw = std::fs::read_to_string(schedules_file_path(root)).expect("read store");
    let parsed: Value = serde_json::from_str(&raw).expect("store json");
    parsed["tasks"].as_array().expect("tasks array").clone()
}

fn rewrite_disk_tasks(root: &Path, tasks: &[Value]) {
    let payload = json!({"version": 1, "tasks": tasks});
    let raw = serde_json::to_string_pretty(&payload).expect("serialize");
    write_file(&schedules_file_path(root), &format!("{raw}\n"));
}

/// Inject a firing claim stamped with `pid` into the stored task.
fn inject_firing_claim(root: &Path, id: &str, mail_id: &str, at_ms: i64, pid: i64) {
    let mut tasks = read_disk_tasks(root);
    let task = tasks
        .iter_mut()
        .find(|t| t["id"] == id)
        .expect("seeded task");
    let iso = iso_of(at_ms);
    task["firing"] = json!({
        "at": iso,
        "pid": pid,
        "ownerToken": "dead-owner-token",
        "mailId": mail_id,
        "idempotencyKey": mail_id,
    });
    rewrite_disk_tasks(root, &tasks);
}

/// Inject a foreign-process firing claim (optionally changing its
/// pre-generated mail id) into the stored task.
fn inject_foreign_firing(root: &Path, id: &str, mail_id: &str, at_ms: i64) {
    inject_firing_claim(root, id, mail_id, at_ms, (std::process::id() as i64) + 777_777);
}

/// Write the letter a crashed scheduler tick enqueued, in the
/// production mailbox shape (C1501 §II.3): the file is named by
/// the *enqueued* letter's production id
/// (`{ts13}-{seq06}-scheduler.json`, minted by the mail enqueue
/// path — never by the firing claim's pre-generated id, whose
/// `{ts13}-000000-{hex6}` shape rides in `idempotency_key`), and
/// the record carries the production letter fields. Returns the
/// enqueued letter id recovery must book.
fn write_production_schedule_letter(
    root: &Path,
    firing_mail_id: &str,
    firing_at: i64,
    task_id: &str,
) -> String {
    let real_id = format!("{:013}-000001-scheduler", firing_at);
    let signed = format!("[from: scheduler] [SCHEDULE {task_id} · 每日简报] 请处理今日简报");
    let rec = json!({
        "v": 1,
        "id": real_id,
        "ts": firing_at,
        "from": "scheduler",
        "to": "leader",
        "type": "schedule_trigger",
        "system": true,
        "signed": signed,
        "sha256": "0".repeat(64),
        "expiresAt": firing_at + 86_400_000,
        "state": "queued",
        "attempts": 0,
        "holdReason": null,
        "via": null,
        "deliveredAt": null,
        "deadReason": null,
        "stashId": null,
        "targetTerm": null,
        "targetEngine": null,
        "deliveredTerm": null,
        "deliveredEngine": null,
        "idempotency_key": firing_mail_id,
    });
    write_file(
        &root
            .join("work")
            .join("mail")
            .join("leader")
            .join("queue")
            .join(format!("{real_id}.json")),
        &format!("{}\n", serde_json::to_string_pretty(&rec).expect("letter json")),
    );
    real_id
}

#[test]
fn c1490_schedule_recovery_found_books_ok_without_resend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = jan15_10am();
    let id = seed_daily_due(&root, t0);
    let firing_at = t0 - 3_600_000;
    // Production firing-claim shape (`{:013}-000000-{hex6}`), and
    // the dead process *did* enqueue before crashing — filed
    // under the production mailbox filename for the enqueued
    // letter (C1501 §II.3), carrying the firing id as its
    // idempotency key.
    let mail_id = format!("{:013}-000000-abc123", firing_at);
    inject_foreign_firing(&root, &id, &mail_id, firing_at);
    let real_id = write_production_schedule_letter(&root, &mail_id, firing_at, &id);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let deliver = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        calls_c.fetch_add(1, Ordering::SeqCst);
        Ok(ScheduleDeliveryResult {
            mail_id: Some("should-not-happen".to_string()),
        })
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "recovery must never resend");
    assert!(outcome.triggered.is_empty(), "{outcome:?}");
    assert!(outcome.errors.is_empty(), "{outcome:?}");

    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "claim cleared: {task}");
    assert_eq!(task["lastStatus"], json!("ok"));
    assert_eq!(
        task["lastMailId"],
        json!(real_id),
        "booked under the enqueued letter's production id"
    );
    assert_eq!(
        task["lastRunAt"],
        json!(iso_of(firing_at)),
        "booked at the firing instant"
    );
    let next = task["nextRunAt"].as_str().expect("nextRunAt recomputed");
    assert!(next > iso_of(t0).as_str(), "next slot is future: {next}");
    assert_eq!(task["enabled"], json!(true));
}

/// C1501 §II.3: a claim stamped with this process's pid but a
/// foreign `ownerToken` is a previous process's stale firing
/// (pid reuse), not ours — recovery books it (found → ok)
/// without resending, exactly like a foreign-pid claim.
#[test]
fn c1501_schedule_same_pid_foreign_token_recovers_without_resend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = jan15_10am();
    let id = seed_daily_due(&root, t0);
    let firing_at = t0 - 3_600_000;
    let mail_id = format!("{:013}-000000-def456", firing_at);
    // Same pid as this test process, foreign owner token.
    inject_firing_claim(&root, &id, &mail_id, firing_at, std::process::id() as i64);
    let real_id = write_production_schedule_letter(&root, &mail_id, firing_at, &id);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let deliver = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        calls_c.fetch_add(1, Ordering::SeqCst);
        Ok(ScheduleDeliveryResult::default())
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "stale firing must never resend");
    assert!(outcome.triggered.is_empty(), "{outcome:?}");
    assert!(outcome.errors.is_empty(), "{outcome:?}");

    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "same-pid foreign-token claim recovered: {task}");
    assert_eq!(task["lastStatus"], json!("ok"), "{task}");
    assert_eq!(task["lastMailId"], json!(real_id), "{task}");
}

#[test]
fn c1490_schedule_recovery_missing_books_missed_never_resends() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = jan15_10am();
    let id = seed_daily_due(&root, t0);
    inject_foreign_firing(&root, &id, "1768000000000-000002-lostmail1", t0 - 3_600_000);
    // No mailbox trace of the claimed mail id.

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let deliver = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        calls_c.fetch_add(1, Ordering::SeqCst);
        Ok(ScheduleDeliveryResult::default())
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "missed firing is never resent");
    assert!(outcome.errors.is_empty(), "{outcome:?}");

    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "claim cleared: {task}");
    assert_eq!(task["lastStatus"], json!("missed"));
    let next = task["nextRunAt"].as_str().expect("nextRunAt still computed");
    assert!(next > iso_of(t0).as_str(), "{next}");
    assert_eq!(task["enabled"], json!(true));

    // The following tick is not due, so still no delivery.
    let outcome2 = tick_project_schedules(&root, &deliver, t0 + 60_000);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "{outcome2:?}");
}

#[test]
fn c1490_schedule_upsert_and_toggle_clear_firing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = jan15_10am();
    let id = seed_daily_due(&root, t0);

    // Edit clears the claim.
    inject_foreign_firing(&root, &id, "1768000000000-000003-editmail1", t0 - 1_000);
    upsert_schedule(
        &root,
        &json!({
            "id": id,
            "name": "每日简报改",
            "to": "leader",
            "message": "改后的消息",
            "trigger": {"kind": "daily", "hour": 9, "minute": 30}
        }),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0,
        },
    )
    .expect("edit");
    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "edit must clear firing: {task}");

    // Disable clears the claim.
    inject_foreign_firing(&root, &id, "1768000000000-000004-editmail2", t0 - 1_000);
    toggle_schedule(
        &root,
        &id,
        false,
        ToggleOptions {
            now_ms: t0,
            allowed_recipients: None,
        },
    )
    .expect("disable");
    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "disable must clear firing: {task}");
    assert_eq!(task["enabled"], json!(false));

    // Enable clears the claim too.
    inject_foreign_firing(&root, &id, "1768000000000-000005-editmail3", t0 - 1_000);
    toggle_schedule(
        &root,
        &id,
        true,
        ToggleOptions {
            now_ms: t0,
            allowed_recipients: None,
        },
    )
    .expect("enable");
    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "enable must clear firing: {task}");
    assert_eq!(task["enabled"], json!(true));
}

#[test]
fn c1490_schedule_tick_claim_carries_owner_pid_token_and_mail_id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = jan15_10am();
    let id = seed_daily_due(&root, t0);
    let seen_firing: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let seen_c = Arc::clone(&seen_firing);
    let deliver = move |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        *seen_c.lock().expect("seen") = d.task.get("firing").cloned();
        let mail_id = d
            .task
            .pointer("/firing/mailId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(ScheduleDeliveryResult {
            mail_id: Some(mail_id),
        })
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(outcome.triggered, vec![id.clone()], "{outcome:?}");
    let firing = seen_firing.lock().expect("seen").clone().expect("claim in delivery");
    assert_eq!(firing["pid"], json!(std::process::id() as i64));
    let token = firing["ownerToken"].as_str().expect("ownerToken");
    assert!(!token.is_empty());
    let mail_id = firing["mailId"].as_str().expect("mailId");
    assert!(!mail_id.is_empty());
    assert_eq!(firing["idempotencyKey"], json!(mail_id));
    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert_eq!(task["lastMailId"], json!(mail_id), "booking uses the pre-generated id");
    assert!(task.get("firing").is_none());
}

// ---------------------------------------------------------------------------
// §IV watchdog ordering + double-key map + health probe line-end
// ---------------------------------------------------------------------------

/// §IV.4: a probe line ending exactly at `restart=ok`/`restart=fail`
/// (no trailing space) used to slice one past the end and panic.
#[test]
fn c1490_health_probe_line_ending_at_restart_value() {
    let ok = describe_health_probe_line(
        "probe stuck=true fails=3 restart=ok",
        "7320",
    )
    .expect("ok line described");
    assert!(ok.contains("已自动重启"), "{ok}");
    let fail = describe_health_probe_line(
        "probe stuck=true fails=2 restart=fail",
        "7320",
    )
    .expect("fail line described");
    assert!(fail.contains("重启失败"), "{fail}");
    // Trailing-space form still works (regression guard).
    let spaced = describe_health_probe_line(
        "probe stuck=true fails=1 restart=ok retry=1",
        "7320",
    )
    .expect("spaced line described");
    assert!(spaced.contains("已自动重启"), "{spaced}");
}

/// §IV.1: `transition_to_rotating_blocked` writes the lock before
/// setting the label; a label failure leaves the lock blocked and
/// retries cleanly next round (ledgered exactly once).
#[test]
fn c1490_transition_blocked_lock_before_label_and_label_retry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    std::fs::create_dir_all(&root).expect("root");
    let member = RosterMember::new(
        "leader", "leader", "claude", "t-leader", "sess-leader", "—", "—", "local", "在岗", "",
    );
    let send = |_to: &str, _args: &[String]| None;
    write_lock(
        &root,
        "leader",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "startedAt": T0}),
    );
    let mut deps = WatchdogDeps::new(
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    );
    // Setter observes the lock file at label time + records the
    // blocked flag it finds; first call refuses.
    let observed: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_c = Arc::clone(&observed);
    let root_c = root.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);
    deps.set_lifecycle = Some(Arc::new(move |_term: &str, value: &str| {
        assert_eq!(value, "rotating_blocked");
        let blocked = rotate_lock::read_rotate_lock(&root_c, "leader")
            .and_then(|l| l.get("blocked").and_then(Value::as_bool))
            .unwrap_or(false);
        observed_c.lock().expect("observed").push(blocked);
        attempts_c.fetch_add(1, Ordering::SeqCst) > 0
    }));
    let mut st = json!({});
    let mut ledger = WatchdogLedger::default();
    transition_to_rotating_blocked(
        &member, &mut st, &mut ledger, "deadlock", &root, T0, &deps, &send,
    );
    // Label refused: lock already blocked, machine state untouched,
    // nothing ledgered yet.
    assert_ne!(st.get("rotateBlocked"), Some(&Value::Bool(true)), "{st}");
    assert!(ledger.events.is_empty(), "{:?}", ledger.events);
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)), "lock first: {lock}");

    // Next round: label lands, booked exactly once, and the setter
    // again observed the lock already blocked (order proof).
    transition_to_rotating_blocked(
        &member, &mut st, &mut ledger, "deadlock", &root, T0, &deps, &send,
    );
    assert_eq!(st.get("rotateBlocked"), Some(&Value::Bool(true)));
    assert_eq!(observed.lock().expect("observed").clone(), vec![true, true]);
    assert_eq!(
        ledger
            .events
            .iter()
            .filter(|e| e.contains("会话新生阻塞"))
            .count(),
        1
    );
}

/// §IV.3: the core seat-state map registers each record under both
/// its terminal address and its roster terminal name.
#[test]
fn c1490_core_seat_map_double_key_terminal_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let env: HashMap<String, String> = HashMap::new();
    let fetcher = |_root: &Path, _ms: i64| {
        Some(vec![json!({
            "seat": "leader",
            "terminal": "addr-1:0.0",
            "terminalName": "t-leader",
            "state": "working"
        })])
    };
    let map = fetch_core_seat_state_map(
        Some(&root),
        Some(&env),
        None,
        Some(&fetcher),
    )
    .expect("core map");
    assert!(map.by_terminal.contains_key("addr-1:0.0"), "address key");
    assert!(map.by_terminal.contains_key("t-leader"), "terminalName key");
    assert_eq!(
        map.by_terminal.get("addr-1:0.0"),
        map.by_terminal.get("t-leader"),
        "both keys point at the same record"
    );
    assert_eq!(
        map.lookup("leader", "t-leader").and_then(|v| v.get("state")).and_then(Value::as_str),
        Some("working")
    );
}

fn wd_live_obs(rotating: bool) -> TerminalObservation {
    let mut labels = BTreeMap::new();
    if rotating {
        labels.insert("codinghub.lifecycle".to_string(), "rotating".to_string());
    }
    TerminalObservation {
        error: false,
        not_found: false,
        state: Some("live".to_string()),
        status_present: true,
        status_state: Some("idle".to_string()),
        status_msg: String::new(),
        status_app: None,
        status_ms: None,
        labels,
        fg_pid: Some(4242),
        pid: Some(4242),
        cwd: None,
        argv: Vec::new(),
        fg_argv: vec!["claude".to_string()],
        address: None,
        name: None,
        screen: Some("hello screen".to_string()),
    }
}

/// §IV.2: a preparing-timeout retry is persisted (retryCount +
/// phaseStartedAt) BEFORE the heal launch runs — the healer
/// already observes the incremented count in the lock.
#[test]
fn c1490_preparing_retry_persists_count_before_heal_launch() {
    let now: i64 = 1_767_243_600_000;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    write_roster(
        &root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n",
    );
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("work").join("runtime")).expect("runtime dir");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    write_lock(
        &root,
        "leader",
        json!({
            "phase": "preparing",
            "phaseStartedAt": now - 3_600_000,
            "startedAt": now - 3_600_000,
            "retryCount": 0,
            "mode": "auto",
            "pid": std::process::id() as i64,
            "oldNativeId": "sess-leader",
            "hcTerm": "t-leader",
            "engine": "claude"
        }),
    );

    let mut deps = WatchdogDeps::new(
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    );
    deps.get_observation = Some(Arc::new(|_member: &RosterMember| wd_live_obs(true)));
    deps.needs_heal = Some(Arc::new(|_, _, _| false));
    deps.extract_native_id = Some(Arc::new(|_, _| None));
    deps.send_typed_fn = Some(Arc::new(|_to: &str, _args: &[String]| {
        Some("knock-1".to_string())
    }));
    // The healer reads the lock mid-launch: count must already be 1.
    let seen_counts: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_c = Arc::clone(&seen_counts);
    let root_c = root.clone();
    deps.heal = Some(Arc::new(move |req: &HealRequest| {
        assert!(req.allow_rotating_retry);
        let count = rotate_lock::read_rotate_lock(&root_c, "leader")
            .and_then(|l| l.get("retryCount").and_then(Value::as_i64))
            .unwrap_or(-1);
        let started = rotate_lock::read_rotate_lock(&root_c, "leader")
            .and_then(|l| l.get("phaseStartedAt").and_then(Value::as_i64))
            .unwrap_or(-1);
        seen_c.lock().expect("seen").push(count);
        assert_eq!(started, now, "phase clock reset before launch");
        HealOutcome {
            ok: false,
            ..Default::default()
        }
    }));

    let mut env = env_map(&[
        ("CODINGHUB_STATE_FOR_WATCHDOG", "legacy"),
        ("HOME", &dir.path().join("home").to_string_lossy()),
    ]);
    env.insert("WATCHDOG_NOW_MS".to_string(), now.to_string());
    let roster_parsed = roster::parse_roster(&root).expect("roster");
    let mut ctx = WatchdogTickContext {
        root: root.clone(),
        roster: roster_parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    };
    let _outcome = watchdog_tick(&mut ctx, &deps);
    assert_eq!(
        seen_counts.lock().expect("seen").clone(),
        vec![1],
        "heal must observe the already-persisted retryCount=1"
    );
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(lock.get("retryCount").and_then(Value::as_i64), Some(1));
    assert_eq!(lock.get("phaseStartedAt").and_then(Value::as_i64), Some(now));
}

// ---------------------------------------------------------------------------
// §V capture/backfill separation
// ---------------------------------------------------------------------------

fn make_sqlite(db_path: &Path, script: &str) -> bool {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("sqlite parent");
    }
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(db_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success()) && db_path.exists()
}

fn opencode_db_script(cwd_s: &str, real_cwd_s: &str) -> String {
    format!(
        "import sqlite3,sys\n\
         con=sqlite3.connect(sys.argv[1])\n\
         con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER, directory TEXT, time_updated INTEGER)\")\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-real-target',NULL,NULL,?,100)\", ('{real_cwd_s}',))\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-other-dir',NULL,NULL,'/elsewhere',999)\")\n\
         con.commit()\ncon.close()\n"
    )
    .replace("{cwd_s}", cwd_s)
}

/// §V.1: watchdog roster backfill must never adopt the
/// same-directory most-recent session (the strict default misses;
/// roster stays `?`), while the capture variant may use it.
#[test]
fn c1490_backfill_never_guesses_cwd_latest_but_capture_may() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let seat_home = dir.path().join("seat-home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let real_cwd = std::fs::canonicalize(&cwd).expect("real cwd");
    let db_path = seat_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    if !make_sqlite(&db_path, &opencode_db_script("", &real_cwd.to_string_lossy())) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    // Fake proc tree: pid 4242, HOME=<seat_home>, cwd -> proj-work.
    let proc_root = dir.path().join("proc");
    let pid_dir = proc_root.join("4242");
    std::fs::create_dir_all(&pid_dir).expect("pid dir");
    write_bytes(
        &pid_dir.join("environ"),
        format!("HOME={}\0PATH=/usr/bin\0", seat_home.to_string_lossy()).as_bytes(),
    );
    std::os::unix::fs::symlink(&cwd, pid_dir.join("cwd")).expect("cwd symlink");

    // Strict default used by backfill: miss, never the cwd guess.
    let req = LookupNativeIdRequest {
        engine: Some("opencode".to_string()),
        pid: 4242,
        fg_pid: None,
        term_pid: None,
        fg_argv: Vec::new(),
        proc_root: proc_root.clone(),
    };
    let strict = lookup_native_id_default(&req).expect("strict lookup");
    assert_eq!(strict.native_id.as_deref(), Some("?"), "backfill lookup must not guess: {strict:?}");
    let capture = codinghub_lifecycle::watchdog::lookup_native_id_for_capture(&req)
        .expect("capture lookup");
    assert_eq!(capture.native_id.as_deref(), Some("ses-real-target"), "{capture:?}");

    // End-to-end backfill: roster `?` stays `?`.
    write_roster(
        &root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | opencode | t-leader | ? | — | — | local | 在岗 | |\n",
    );
    let mut member = RosterMember::new(
        "leader", "leader", "opencode", "t-leader", "?", "—", "—", "local", "在岗", "",
    );
    let live = TerminalObservation {
        fg_pid: Some(4242),
        pid: Some(4242),
        cwd: Some(cwd.to_string_lossy().to_string()),
        ..wd_live_obs(false)
    };
    let mut deps = WatchdogDeps::new(
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    );
    deps.needs_heal = Some(Arc::new(|_, _, _| false));
    let env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &dir.path().join("home").to_string_lossy()),
    ]);
    let outcome = try_backfill_native_id(BackfillParams {
        root: root.clone(),
        member: &mut member,
        live: &live,
        roster_seat_envs: None,
        roster: None,
        proc_root: proc_root.clone(),
        on_log: None,
        ledger: None,
        now_ms: T0,
        deps: &deps,
        env: Some(&env),
        rotate_settings: None,
    });
    assert!(!outcome.updated, "backfill must not guess: {outcome:?}");
    let roster_text = std::fs::read_to_string(root.join("ledger").join("roster.md"))
        .expect("roster text");
    assert!(roster_text.contains("| ? |"), "roster untouched: {roster_text}");
}

fn capture_deps(home: &Path, obs: RotateTermObs) -> RotateDeps {
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(home, &calls, obs);
    deps.extract_id_from_argv = Some(Arc::new(|_, _| None));
    deps
}

/// §V.3: kimi `session_` prefix is stripped for old/exclude
/// comparisons and the accepted id comes back bare.
#[test]
fn c1490_kimi_prefix_unifies_old_exclude_and_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let mut obs = obs_old();
    obs.fg_argv = String::new();
    obs.cwd = Some(dir.path().to_string_lossy().to_string());
    let bare_new = "11111111-2222-3333-4444-555555555555";
    let found: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(Some(format!("session_{bare_new}"))));
    let found_c = Arc::clone(&found);
    let mut deps = capture_deps(&home, obs);
    deps.lookup_native_id = Some(Arc::new(move |_, _| NativeIdLookupOutcome {
        native_id: found_c.lock().expect("found").clone(),
        how: Some("strict".to_string()),
    }));
    deps.list_engine_session_ids = Some(Arc::new(|_, _| Vec::new()));

    // Prefixed lookup result vs bare old id: accepted, returned bare.
    let out = capture_new_native_id(
        &deps,
        "t-leader",
        "kimi",
        Some("99999999-8888-7777-6666-555555555555"),
        dir.path(),
        &noop_log(),
        None,
    );
    assert!(out.ok, "{out:?}");
    assert_eq!(out.id.as_deref(), Some(bare_new), "kimi result is bare: {out:?}");

    // Bare lookup result vs prefixed snapshot entry: excluded.
    *found.lock().expect("found") = Some(bare_new.to_string());
    let exclude: HashSet<String> = HashSet::from([format!("session_{bare_new}")]);
    let out2 = capture_new_native_id(
        &deps,
        "t-leader",
        "kimi",
        Some("99999999-8888-7777-6666-555555555555"),
        dir.path(),
        &noop_log(),
        Some(&exclude),
    );
    assert!(!out2.ok, "prefixed snapshot twin must exclude: {out2:?}");
}

/// §V.4: opencode directory comparison goes through safe_realpath
/// (symlinked cwd matches rows stored under the real path), for
/// both listing and by-cwd lookup; a cwd-less listing (the
/// snapshot shape) returns the full history.
#[test]
fn c1490_opencode_realpath_listing_and_full_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    let host_home = dir.path().join("host-home");
    std::fs::create_dir_all(&seat_home).expect("seat home");
    std::fs::create_dir_all(&host_home).expect("host home");
    let real_dir = dir.path().join("real-proj");
    std::fs::create_dir_all(&real_dir).expect("real dir");
    let link_dir = dir.path().join("link-proj");
    std::os::unix::fs::symlink(&real_dir, &link_dir).expect("link dir");
    let real_s = std::fs::canonicalize(&real_dir)
        .expect("canonical")
        .to_string_lossy()
        .to_string();
    let db_path = seat_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    if !make_sqlite(&db_path, &opencode_db_script("", &real_s)) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&host_home, &calls, obs_old());
    let list_ctx = |cwd: Option<PathBuf>| ListSessionsCtx {
        pid: None,
        fg_pid: None,
        term_pid: None,
        cwd,
        fg_argv: String::new(),
        home: Some(seat_home.clone()),
        proc_root: None,
        native_id: None,
    };
    // Listing through the symlink spelling still finds the row.
    let listed = list_engine_session_ids_default("opencode", &list_ctx(Some(link_dir.clone())), &deps);
    assert!(listed.iter().any(|i| i == "ses-real-target"), "realpath listing: {listed:?}");
    assert!(!listed.iter().any(|i| i == "ses-other-dir"), "cwd filter kept: {listed:?}");
    // By-cwd lookup through the symlink spelling hits the same row.
    let lookup_ctx = LookupNativeIdCtx {
        pid: None,
        fg_pid: None,
        term_pid: None,
        cwd: Some(link_dir.clone()),
        fg_argv: String::new(),
        home: Some(seat_home.clone()),
        proc_root: None,
    };
    let hit = lookup_native_id_by_cwd_default("opencode", &lookup_ctx, &deps);
    assert_eq!(hit.native_id.as_deref(), Some("ses-real-target"), "{hit:?}");
    // Full listing (snapshot shape): every history row, no dir filter.
    let full = list_engine_session_ids_default("opencode", &list_ctx(None), &deps);
    assert!(full.iter().any(|i| i == "ses-real-target"), "{full:?}");
    assert!(full.iter().any(|i| i == "ses-other-dir"), "snapshot grabs full history: {full:?}");
}

/// §V.5 + C1501 §II.1: with more than one new opencode session
/// in the same directory, capture refuses to guess — through
/// the *production main wiring* (`RotateDeps::new`'s capture
/// lookup → `lookup_native_id_for_capture`'s
/// same-directory-most-recent sqlite route, which blind-picks
/// the newest row), not a stubbed miss that bypasses the main
/// lookup. The sole-exit multi-candidate check vetoes the
/// main-lookup hit against the real listing. Real sqlite store
/// with two new sessions (`ses-cand-a`/`ses-cand-b`) beside the
/// old one in the same directory.
#[test]
fn c1490_capture_by_cwd_multi_candidate_refuses_to_guess() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seat_home = dir.path().join("seat-home");
    std::fs::create_dir_all(&seat_home).expect("seat home");
    let cwd = dir.path().join("proj-work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let real_s = std::fs::canonicalize(&cwd)
        .expect("canonical")
        .to_string_lossy()
        .to_string();
    let db_path = seat_home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    let script = format!(
        "import sqlite3,sys\n\
         con=sqlite3.connect(sys.argv[1])\n\
         con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER, directory TEXT, time_updated INTEGER)\")\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-old',NULL,NULL,?,50)\", ('{real_s}',))\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-cand-a',NULL,NULL,?,100)\", ('{real_s}',))\n\
         con.execute(\"INSERT INTO session_v2 VALUES ('ses-cand-b',NULL,NULL,?,200)\", ('{real_s}',))\n\
         con.commit()\ncon.close()\n"
    );
    if !make_sqlite(&db_path, &script) {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
        return;
    }
    // Fake proc tree: pid 4242, HOME=<seat_home>, cwd -> proj-work
    // (the production main lookup reads both from /proc).
    let proc_root = dir.path().join("proc");
    let pid_dir = proc_root.join("4242");
    std::fs::create_dir_all(&pid_dir).expect("pid dir");
    write_bytes(
        &pid_dir.join("environ"),
        format!("HOME={}\0PATH=/usr/bin\0", seat_home.to_string_lossy()).as_bytes(),
    );
    std::os::unix::fs::symlink(&cwd, pid_dir.join("cwd")).expect("cwd symlink");

    // Precondition: the production main lookup (capture wiring)
    // really does return a hit here — the newest of the two new
    // sessions — so the refusal below can only come from the
    // sole-exit multi-candidate check, not from a miss.
    let req = LookupNativeIdRequest {
        engine: Some("opencode".to_string()),
        pid: 4242,
        fg_pid: None,
        term_pid: None,
        fg_argv: Vec::new(),
        proc_root: proc_root.clone(),
    };
    let main_lookup = codinghub_lifecycle::watchdog::lookup_native_id_for_capture(&req)
        .expect("production capture lookup");
    assert_eq!(
        main_lookup.native_id.as_deref(),
        Some("ses-cand-b"),
        "main lookup blind-picks the newest same-directory row: {main_lookup:?}"
    );

    let mut obs = obs_old();
    obs.fg_argv = String::new();
    obs.pid = Some(4242);
    obs.fg_pid = Some(4242);
    obs.cwd = Some(cwd.to_string_lossy().to_string());
    obs.labels.insert(
        "agent_panel.account_home".to_string(),
        seat_home.to_string_lossy().to_string(),
    );
    // Production wiring end to end: capture_deps rides
    // RotateDeps::new, whose lookup_native_id is the capture
    // lookup above and whose listing is the real default —
    // neither is stubbed to miss.
    let mut deps = capture_deps(&seat_home, obs);
    deps.proc_root = Some(proc_root.clone());

    let out = capture_new_native_id(
        &deps,
        "t-leader",
        "opencode",
        Some("ses-old"),
        &cwd,
        &noop_log(),
        None,
    );
    assert!(!out.ok, "multi-candidate same-directory must refuse: {out:?}");
    assert!(out.id.is_none(), "{out:?}");
    assert!(
        out.reason
            .as_deref()
            .unwrap_or_default()
            .contains("ambiguous"),
        "{out:?}"
    );
}

// ---------------------------------------------------------------------------
// §VI rotate.active lock-centric
// ---------------------------------------------------------------------------

/// §VI: has-lock-without-roster-terminal lists (member with empty
/// term + orphan dir with no member); label-only without lock
/// never lists.
#[test]
fn c1490_rotate_active_lock_centric_orphans_and_label_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::create_dir_all(&home).expect("home");
    write_roster(
        &root,
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | — | sess-sup | — | — | local | 在岗 | |\n| observer | observer | claude | t-observer | sess-obs | — | — | local | 在岗 | |\n",
    );
    write_lock(
        &root,
        "leader",
        json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0}),
    );
    write_lock(
        &root,
        "supervisor",
        json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "engine": "codex", "startedAt": T0}),
    );
    write_lock(
        &root,
        "architect",
        json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": T0, "blocked": true}),
    );

    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    // Leader obs carries NO lifecycle label; observer obs carries
    // a rotating label but observer holds no lock.
    let leader_obs = RotateTermObs {
        labels: BTreeMap::new(),
        ..obs_old()
    };
    let observer_obs = obs_old();
    deps.hc_get = Some(Arc::new(move |term: &str| {
        if term == "t-observer" {
            observer_obs.clone()
        } else {
            leader_obs.clone()
        }
    }));
    let registry = dir.path().join("registry.json");
    write_file(
        &registry,
        &format!(
            "{{\"version\":2,\"projects\":[{{\"dir\":\"{}\"}}]}}",
            root.to_string_lossy()
        ),
    );
    let (io, mail): (Arc<dyn TerminalIo>, Arc<dyn MailSender>) = (
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
    );
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        io,
        mail,
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry)
    .with_rotate_deps(deps);
    let active = service
        .rotate_active(Some(&human_caller(Some(root.clone()))), &RotateActionParams::default())
        .expect("rotate active");
    let roles: Vec<String> = active
        .active
        .iter()
        .filter_map(|i| i.role.clone().flatten())
        .collect();
    assert!(roles.iter().any(|r| r == "leader"), "lock lists even without label: {roles:?}");
    assert!(
        roles.iter().any(|r| r == "supervisor"),
        "lock without roster terminal must list: {roles:?}"
    );
    assert!(
        roles.iter().any(|r| r == "architect"),
        "orphan lock dir without roster member must list: {roles:?}"
    );
    assert!(
        !roles.iter().any(|r| r == "observer"),
        "label-only without lock must not list: {roles:?}"
    );
    let sup_item = active
        .active
        .iter()
        .find(|i| i.role.clone().flatten().as_deref() == Some("supervisor"))
        .expect("supervisor item");
    assert_eq!(sup_item.hc_term.clone().flatten(), None, "no roster terminal: {sup_item:?}");
    let arch_item = active
        .active
        .iter()
        .find(|i| i.role.clone().flatten().as_deref() == Some("architect"))
        .expect("architect item");
    assert_eq!(
        arch_item.lifecycle.clone().flatten().as_deref(),
        Some("rotating_blocked"),
        "orphan blocked lock state: {arch_item:?}"
    );
}

// ---------------------------------------------------------------------------
// Six-engine end-to-end capture (full capture_new_native_id flow)
// ---------------------------------------------------------------------------

fn e2e_capture(
    engine: &str,
    new_id: &str,
    via_argv: Option<String>,
    via_lookup: Option<String>,
) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let mut obs = obs_old();
    obs.fg_argv = via_argv.unwrap_or_default();
    obs.cwd = Some(dir.path().to_string_lossy().to_string());
    let mut deps = capture_deps(&home, obs);
    if let Some(look_id) = via_lookup {
        deps.lookup_native_id = Some(Arc::new(move |_, _| NativeIdLookupOutcome {
            native_id: Some(look_id.clone()),
            how: Some("strict pid".to_string()),
        }));
    }
    let new_owned = new_id.to_string();
    deps.list_engine_session_ids = Some(Arc::new(move |_, _| {
        vec![
            "sess-old".to_string(),
            "sess-hist".to_string(),
            new_owned.clone(),
        ]
    }));
    let exclude: HashSet<String> = HashSet::from(["sess-hist".to_string()]);
    let out = capture_new_native_id(
        &deps,
        "t-leader",
        engine,
        Some("sess-old"),
        dir.path(),
        &noop_log(),
        Some(&exclude),
    );
    assert!(out.ok, "{engine}: {out:?}");
    out.id.expect("captured id")
}

#[test]
fn c1490_e2e_claude_capture_new_session() {
    let got = e2e_capture(
        "claude",
        "sess-claude-new",
        Some("claude --resume sess-claude-new".to_string()),
        None,
    );
    assert_eq!(got, "sess-claude-new");
}

#[test]
fn c1490_e2e_codex_capture_new_session() {
    let got = e2e_capture(
        "codex",
        "sess-codex-new",
        Some("codex resume sess-codex-new".to_string()),
        None,
    );
    assert_eq!(got, "sess-codex-new");
}

#[test]
fn c1490_e2e_agy_capture_new_session() {
    let got = e2e_capture(
        "agy",
        "sess-agy-new",
        None,
        Some("sess-agy-new".to_string()),
    );
    assert_eq!(got, "sess-agy-new");
}

#[test]
fn c1490_e2e_opencode_capture_new_session() {
    let got = e2e_capture(
        "opencode",
        "ses-opencode-new",
        None,
        Some("ses-opencode-new".to_string()),
    );
    assert_eq!(got, "ses-opencode-new");
}

#[test]
fn c1490_e2e_pi_capture_new_session() {
    let got = e2e_capture(
        "pi",
        "sess-pi-new",
        None,
        Some("sess-pi-new".to_string()),
    );
    assert_eq!(got, "sess-pi-new");
}

#[test]
fn c1490_e2e_kimi_capture_new_session() {
    // Kimi lookup surfaces the prefixed form; capture returns bare.
    let bare = "22222222-3333-4444-5555-666666666666";
    let got = e2e_capture(
        "kimi",
        bare,
        None,
        Some(format!("session_{bare}")),
    );
    assert_eq!(got, bare);
}

fn s221_deps(home: &Path, calls: &CallLog, status: &str, screen: String, lang: Option<&str>) -> RotateDeps {
    let mut obs = obs_old(); obs.status = Some(json!({ "state": status })); let mut deps = base_deps(home, calls, obs);
    deps.hc_read = Some(Arc::new(move |_| screen.clone())); deps.spawn_detached_worker_fn = Some(Arc::new(|_| Ok(0)));
    if let Some(l) = lang { deps.env.insert("CODINGHUB_LANG".into(), l.into()); } deps
}
fn s221_proj(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let (r, h) = (dir.path().join("proj"), dir.path().join("home")); std::fs::create_dir_all(&r).unwrap(); std::fs::create_dir_all(&h).unwrap();
    write_roster(&r, &ROSTER_AGY.replace("| agy |", "| claude |")); (r, h)
}
struct S221ErrReadIo;
impl TerminalIo for S221ErrReadIo {
    fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(vec![]) } fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> { Ok(None) }
    fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Err(CoreRpcError::new("read_err", "boom", 1)) } fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Ok(Default::default()) } fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
}
struct S221BgTransport(String);
impl codinghub_mail::steps::screen::ScreenTransport for S221BgTransport {
    fn run_hc(&self, a: &[String], _: u64) -> codinghub_mail::hc::HcResult { codinghub_mail::hc::HcResult { status: 0, out: match a.first().map(String::as_str) { Some("read") => json!({"text": self.0, "complete": true}).to_string(), Some("get") => json!({"state": "live", "address": "t-leader", "status": {"state": "idle"}}).to_string(), _ => String::new() }, err: String::new(), error: None } }
    fn is_circuit_open(&self, _: &str) -> bool { false } fn sleep_ms(&self, _: u64) {} fn now_ms(&self) -> i64 { T0 } fn is_cancelled(&self) -> bool { false }
    fn paste_no_enter(&self, _: &str, t: &str) -> codinghub_mail::pty_lock::PasteOutcome { codinghub_mail::pty_lock::PasteOutcome { ok: true, skipped: false, reason: None, error: None, bytes: t.len(), cols: 80, rows: 24 } }
}
#[test]
fn s221_force_folded_draft_positive_negative_and_errata() {
    for (m, skip_wait, lang) in [("[Pasted text #1 +24 lines]", false, None), ("[Image #3]", true, Some("en")), ("[Pasted Content 1699 chars]", false, None), ("[Image #1]", true, Some("en")), ("[Pasted text #1 +25 lines]", false, None), ("[paste #1 +25 lines]", false, None), ("[...Truncated text #3]", true, Some("en"))] {
        let d = tempfile::tempdir().unwrap(); let (r, h) = s221_proj(&d); let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let err = cmd_force(&params_for(&r, "leader", RotateCaller::human(), CmdOpts { skip_wait, ..Default::default() }), &s221_deps(&h, &calls, "idle", format!("────────────\n❯ {m}\n────────────\n"), lang), &noop_log()).expect_err("must block");
        assert_eq!((err.code, err.wire_code.as_deref()), (6, Some("folded_draft_unrecoverable")), "m={m}");
        assert!(rotate_lock::read_rotate_lock(&r, "leader").is_none() && calls.lock().unwrap().iter().all(|c| !c.starts_with("hc:interrupt") && !c.starts_with("hc:label") && !c.starts_with("hc:send")) && !err.message.contains("Ctrl+C"));
        let ls: Vec<&str> = err.message.split('\n').collect();
        assert!(ls.len() == 2 && ls[0].contains("✗ 无法换会话：leader（终端 t-leader）") && ls[0].contains("Ctrl+U") && !ls[0].contains("hc kill") && !ls[0].contains("关闭会话") && ls[1].contains("Cannot rotate session: leader (terminal t-leader)") && ls[1].contains("press Ctrl+U to clear") && !ls[1].contains("hc kill") && !ls[1].contains("Close session"));
    }
    let folded = "────────────\n❯ [Pasted text #1 +24 lines]\n────────────\n".to_string();
    for (name, st, scr, re) in [("busy", "working", folded.clone(), false), ("modal", "idle", format!("{folded}\nTry new model\nPress enter to confirm\n"), false), ("read_err", "idle", folded.clone(), true), ("empty", "idle", "────────────\n❯\u{00a0}\n────────────\n".to_string(), false), ("plain", "idle", "────────────\n❯ unfinished draft\n────────────\n".to_string(), false), ("old_err", "error", folded.clone(), false)] {
        let d = tempfile::tempdir().unwrap(); let (r, h) = s221_proj(&d); let mut deps = s221_deps(&h, &Arc::new(Mutex::new(Vec::new())), st, scr, None);
        if re { deps.hc_read = None; deps.terminal_io = Arc::new(S221ErrReadIo); }
        if let Err(err) = cmd_force(&params_for(&r, "leader", RotateCaller::human(), CmdOpts::default()), &deps, &noop_log()) { assert_ne!(err.wire_code.as_deref(), Some("folded_draft_unrecoverable"), "{name}"); }
    }
    let d = tempfile::tempdir().unwrap(); let (r, h) = s221_proj(&d);
    assert!(codinghub_lifecycle::rotate::blue_green::stash_old_draft_with_transport(&S221BgTransport(folded.clone()), &r, "leader", "t-leader", "claude").unwrap().as_deref().is_some_and(|s| s.contains("[Pasted text #1 +24 lines]")));
    if let Err(err) = cmd_exec(&params_for(&r, "leader", RotateCaller::human(), CmdOpts { hard_fallback: true, ..Default::default() }), &s221_deps(&h, &Arc::new(Mutex::new(Vec::new())), "idle", folded.clone(), None), &noop_log()) { assert_ne!(err.wire_code.as_deref(), Some("folded_draft_unrecoverable")); }
    let d2 = tempfile::tempdir().unwrap(); let (r2, h2) = s221_proj(&d2); let _g = rotate_lock::try_acquire_rotate_flock(&r2, "leader").unwrap().expect("flock");
    let mut ch = std::process::Command::new("sleep").arg("30").spawn().unwrap(); let orig = json!({"pid": ch.id() as i64, "phase": "executing", "role": "leader", "seat": "leader"}); write_lock(&r2, "leader", orig.clone());
    let e2 = cmd_force(&params_for(&r2, "leader", RotateCaller::human(), CmdOpts::default()), &s221_deps(&h2, &Arc::new(Mutex::new(Vec::new())), "idle", folded.clone(), None), &noop_log()).expect_err("must block before flock");
    assert!(e2.code == 6 && e2.wire_code.as_deref() == Some("folded_draft_unrecoverable") && ch.try_wait().unwrap().is_none() && rotate_lock::read_rotate_lock(&r2, "leader") == Some(orig));
    let _ = ch.kill(); let _ = ch.wait();
    // Already rotating_blocked seat must NOT be blocked by folded-draft check.
    let d3 = tempfile::tempdir().unwrap(); let (r3, h3) = s221_proj(&d3);
    write_lock(&r3, "leader", json!({"pid": 999999, "phase": "rotate_failed", "blocked": true, "role": "leader", "seat": "leader"}));
    if let Err(e3) = cmd_force(&params_for(&r3, "leader", RotateCaller::human(), CmdOpts::default()), &s221_deps(&h3, &Arc::new(Mutex::new(Vec::new())), "idle", folded, None), &noop_log()) { assert_ne!(e3.wire_code.as_deref(), Some("folded_draft_unrecoverable")); }
}
