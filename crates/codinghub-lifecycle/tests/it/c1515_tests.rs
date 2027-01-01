//! C1515 regression tests: nine high-risk rotate/schedule paths that
//! already had implementations but no dedicated guards.
//!
//! Everything runs against fakes inside `tempfile` dirs: terminal
//! observations, `/proc`, signals, clock and mail delivery are all
//! injected closures — no real process, terminal or host config is
//! touched.

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_complete, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::surgery::{
    BuildRelaunchParams, ExecSurgeryOutcome, ExecSurgeryParams, ImplicitSeatProfileParams,
    ResolvedProfile, build_offline_profile_env_spec, build_relaunch_command, exec_surgery,
    resolve_implicit_seat_profile, stop_native_direct_via_keep, stop_old_foreground,
};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, RotateCaller, RotateDeps,
    RotateTermObs, StorageInfo, StopOutcome,
    lock::{TerminateOpts, flush_inbox_queue, terminate_rotate_lock_owner},
};
use codinghub_lifecycle::schedules::{
    ScheduleDelivery, ScheduleDeliveryResult, UpsertOptions, delete_schedule,
    schedules_file_path, tick_project_schedules, toggle_schedule, upsert_schedule, ToggleOptions,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct StubTerminalIo;

impl TerminalIo for StubTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_terminal(&self, _term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        Ok(None)
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen".to_string()))
    }
    fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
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
}

#[derive(Default)]
struct StubMailSender;

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "mail-test".to_string(),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, _to: &str) -> Result<(), MailSendError> {
        Ok(())
    }
}

type CallLog = Arc<Mutex<Vec<String>>>;

const SECRET_TOKEN: &str = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAA";
const NEW_ID: &str = "sess-new-9999";

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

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

fn write_roster(root: &Path, text: &str) {
    write_file(&root.join("ledger").join("roster.md"), text);
}

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(1_700_000_000_000));
    Arc::new(move || base.fetch_add(3, Ordering::SeqCst))
}

fn calls_with(calls: &CallLog, needle: &str) -> bool {
    calls
        .lock()
        .expect("calls")
        .iter()
        .any(|c| c.contains(needle))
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

fn obs_new_claude() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: Some(json!({ "state": "idle", "app": "claude" })),
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_655),
        fg_argv: "claude".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn obs_new_codex() -> RotateTermObs {
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: Some(json!({ "state": "idle", "app": "codex" })),
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_655),
        fg_argv: "codex".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let mut deps = RotateDeps::new(
        Arc::new(StubTerminalIo),
        Arc::new(StubMailSender),
    );
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
        ("HC_BIN", "fake-hc"),
        ("ROTATE_POLL_MS", "1"),
        ("XDG_RUNTIME_DIR", &home.to_string_lossy()),
    ]);
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_hc
            .lock()
            .expect("calls")
            .push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    deps.hc_get = Some(Arc::new(move |_term: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_term: &str| "────────────────────\n❯ \n────────────────────\n".to_string()));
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

/// Full fake deps for a direct `exec_surgery` run: old observation
/// twice, then the new-engine observation; stop/deliver/lookup are
/// instant fakes.
fn happy_exec_deps(
    home: &Path,
    calls: &CallLog,
    new_obs: RotateTermObs,
    stop_counter: &Arc<AtomicUsize>,
) -> RotateDeps {
    let mut deps = base_deps(home, calls, obs_old());
    let seq = Arc::new(AtomicUsize::new(0));
    let old = obs_old();
    deps.hc_get = Some(Arc::new(move |_term: &str| {
        if seq.fetch_add(1, Ordering::SeqCst) < 2 {
            old.clone()
        } else {
            new_obs.clone()
        }
    }));
    let stop_counter = Arc::clone(stop_counter);
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_counter.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            new_pid: Some(987_655),
            ..Default::default()
        }
    }));
    deps.list_engine_session_ids =
        Some(Arc::new(|_e: &str, _ctx| vec!["sess-leader".to_string()]));
    deps.measure_session_storage = Some(Arc::new(|_e: &str, _ctx| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
    deps.lookup_native_id = Some(Arc::new(
        |_e: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            NativeIdLookupOutcome {
                native_id: Some(NEW_ID.to_string()),
                how: Some("fake-lookup".to_string()),
            }
        },
    ));
    deps.deliver_system_now = Some(Arc::new(
        |_root: &Path, _role: &str, _text: &str, _opts, _deps| DeliverOutcome {
            ok: true,
            id: Some("m-first".to_string()),
            ..Default::default()
        },
    ));
    deps
}

fn exec_lock_json() -> Value {
    json!({
        "phase": "preparing",
        "pid": std::process::id(),
        "mode": "auto",
        "oldNativeId": "sess-leader",
        "hcTerm": "t-leader",
        "engine": "claude",
        "startedAt": 1_700_000_000_000_i64,
    })
}

/// Runs one direct `exec_surgery` case in a fresh temp project.
fn run_exec_case<F>(
    new_obs: RotateTermObs,
    target: Option<Value>,
    resolved_profile: Option<ResolvedProfile>,
    pending_extra: &str,
    configure: F,
) -> (
    tempfile::TempDir,
    ExecSurgeryOutcome,
    CallLog,
    Arc<AtomicUsize>,
)
where
    F: FnOnce(&mut RotateDeps),
{
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let stop_counter = Arc::new(AtomicUsize::new(0));
    let mut deps = happy_exec_deps(&home, &calls, new_obs, &stop_counter);
    configure(&mut deps);
    let lock = exec_lock_json();
    rotate_lock::write_rotate_lock(&root, "leader", &lock).expect("write lock");
    let pending =
        codinghub_lifecycle::rotate::handoff::pending_handoff_path(&root, "leader")
            .expect("pending path");
    write_file(&pending, &format!("{VALID_PENDING}{pending_extra}"));
    let (roster, member) = resolve_rotate_context(&root, "leader").expect("context");
    let outcome = exec_surgery(
        &ExecSurgeryParams {
            root: root.clone(),
            member,
            lock,
            hard_fallback: false,
            full_access: true,
            target,
            mode: Some("M".to_string()),
            roster: Some(roster),
            resolved_profile,
            detached_worker: false,
        },
        &deps,
        &noop_log(),
    );
    (dir, outcome, calls, stop_counter)
}

fn params_for(root: &Path, role: &str, caller: RotateCaller) -> CmdParams {
    let (roster, member) = resolve_rotate_context(root, role).expect("resolve rotate context");
    CmdParams {
        root: root.to_path_buf(),
        roster,
        member,
        caller,
        opts: CmdOpts::default(),
        worker_nonce: None,
    }
}

fn self_caller(role: &str) -> RotateCaller {
    RotateCaller {
        role: role.to_string(),
        in_hc: true,
        position: Some(role.to_string()),
        is_subcli: false,
        is_external: false,
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Cancel-rotate pid identity guard
// ---------------------------------------------------------------------------

#[test]
fn c1515_1_terminate_rotate_lock_owner_pid_mismatch_sends_no_signal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proc_root = dir.path().join("proc");
    let pid = 990_001_i64;
    let pid_dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&pid_dir).expect("fake proc pid dir");
    // cmdline names the rotate worker, so only the recorded
    // startTime can tell lock-owner from a PID-reused stranger.
    std::fs::write(pid_dir.join("cmdline"), b"node scripts/rotate.mjs\0").expect("cmdline");
    // /proc/<pid>/stat: field 22 (index 19 after comm) is 222222.
    std::fs::write(
        pid_dir.join("stat"),
        "990001 (node) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 222222\n",
    )
    .expect("stat");

    let signals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mk_opts = |signals: Arc<Mutex<Vec<String>>>| TerminateOpts {
        proc_root: Some(proc_root.clone()),
        signal_pid: Some(Arc::new(move |p: i64, sig: &str| {
            signals
                .lock()
                .expect("signals")
                .push(format!("{sig}:{p}"));
            true
        })),
        is_alive: Some(Arc::new(|_p: i64, _r: &Path| true)),
        sleep_fn: Some(Arc::new(|_ms: i64| {})),
        kill_timeout_ms: 0,
        kill_poll_ms: 20,
    };

    // Lock startTime 111111 != live 222222: PID was reused, the
    // stranger must never be signalled.
    let stale_lock = json!({ "pid": pid, "phase": "switching", "startTime": "111111" });
    let outcome = terminate_rotate_lock_owner(&stale_lock, &mk_opts(Arc::clone(&signals)));
    assert!(!outcome.killed, "{outcome:?}");
    assert_eq!(outcome.reason, "pid_mismatch", "{outcome:?}");
    assert!(
        signals.lock().expect("signals").is_empty(),
        "pid-mismatched owner must receive zero signals: {:?}",
        signals.lock().expect("signals")
    );

    // Positive control: matching startTime reaches SIGTERM.
    let live_lock = json!({ "pid": pid, "phase": "switching", "startTime": "222222" });
    let outcome2 = terminate_rotate_lock_owner(&live_lock, &mk_opts(Arc::clone(&signals)));
    assert!(outcome2.killed, "{outcome2:?}");
    assert_eq!(outcome2.reason, "sigterm_sent", "{outcome2:?}");
    assert_eq!(
        *signals.lock().expect("signals"),
        vec![format!("SIGTERM:{pid}")]
    );
}

// ---------------------------------------------------------------------------
// 2. Stop-old signal order + native_direct keep failure
// ---------------------------------------------------------------------------

#[test]
fn c1515_2a_stop_old_signals_children_before_wrapper_never_main_shell() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());

    let main_shell = 1000_i64;
    let wrapper = 2000_i64;
    let alive: Arc<Mutex<HashSet<i64>>> = Arc::new(Mutex::new(HashSet::from([
        main_shell, wrapper, 3000, 3001,
    ])));
    let signals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let alive_sig = Arc::clone(&alive);
    let signals_sig = Arc::clone(&signals);
    deps.signal_pid = Some(Arc::new(move |pid: i64, sig: &str| {
        signals_sig
            .lock()
            .expect("signals")
            .push(format!("{sig}:{pid}"));
        alive_sig.lock().expect("alive").remove(&pid);
        true
    }));
    let alive_probe = Arc::clone(&alive);
    deps.is_pid_alive = Some(Arc::new(move |pid: i64, _root: &Path| {
        alive_probe.lock().expect("alive").contains(&pid)
    }));
    deps.list_descendant_pids = Some(Arc::new(move |pid: i64, _root: &Path| {
        if pid == wrapper {
            vec![3001, 3000]
        } else {
            Vec::new()
        }
    }));
    // After the first SIGTERM round the pane is back at the main
    // shell (pid == fg_pid == main_shell).
    deps.hc_get = Some(Arc::new(move |_term: &str| RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: None,
        labels: BTreeMap::new(),
        pid: Some(main_shell),
        fg_pid: Some(main_shell),
        fg_argv: "bash".to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }));

    let outcome = stop_old_foreground(
        &deps,
        "t-leader",
        Some(wrapper),
        Some(main_shell),
        &noop_log(),
        Some("bash"),
    );
    assert!(outcome.ok, "stop_old must succeed");
    assert_eq!(
        *signals.lock().expect("signals"),
        vec![
            "SIGTERM:3001".to_string(),
            "SIGTERM:3000".to_string(),
            "SIGTERM:2000".to_string(),
        ],
        "descendant engines must be signalled before their wrapper, \
         and the main shell must never be signalled"
    );
}

#[test]
fn c1515_2b_native_direct_keep_failure_sends_zero_signals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    // `hc keep` fails both ways: the TerminalIo stub's set_keep
    // returns Err by default, and no hc runner is wired.
    deps.hc = None;
    let signals: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let signals_sig = Arc::clone(&signals);
    deps.signal_pid = Some(Arc::new(move |pid: i64, sig: &str| {
        signals_sig
            .lock()
            .expect("signals")
            .push(format!("{sig}:{pid}"));
        true
    }));

    let outcome = stop_native_direct_via_keep(&deps, "t-leader", 5555, &noop_log());
    assert!(!outcome.ok, "keep failure must fail the stop");
    assert_eq!(outcome.pre_stop_fail, Some(true));
    assert_eq!(outcome.code.as_deref(), Some("native_direct_pane"));
    assert!(
        signals.lock().expect("signals").is_empty(),
        "keep failure must send zero signals, got {:?}",
        signals.lock().expect("signals")
    );
}

// ---------------------------------------------------------------------------
// 3. Exec: target profile goes stale mid-flight
// ---------------------------------------------------------------------------

#[test]
fn c1515_3_exec_stale_target_profile_clears_lock_label_exit2_no_native_launch() {
    let (dir, outcome, calls, stop_counter) = run_exec_case(
        obs_new_claude(),
        Some(json!({ "profile": "no-such-profile-c1515" })),
        None,
        "",
        |_deps| {},
    );
    let root = dir.path();
    assert!(!outcome.ok, "{outcome:?}");
    assert_eq!(outcome.exit_code, 2, "{outcome:?}");
    assert_eq!(
        outcome.code.as_deref(),
        Some("profile_not_found"),
        "{outcome:?}"
    );
    assert_eq!(outcome.pre_stop_fail, Some(true), "{outcome:?}");
    assert!(
        rotate_lock::read_rotate_lock(root, "leader").is_none(),
        "pre-stop profile failure must clear the rotate lock"
    );
    assert!(
        calls_with(&calls, "hc:label t-leader codinghub.lifecycle="),
        "lifecycle label must be cleared: {:?}",
        calls.lock().expect("calls")
    );
    assert_eq!(
        stop_counter.load(Ordering::SeqCst),
        0,
        "old engine must not be stopped (and no native relaunch) on profile failure"
    );
    assert!(
        !calls_with(&calls, "hc:send"),
        "no launch keys may be sent on profile failure: {:?}",
        calls.lock().expect("calls")
    );
}

// ---------------------------------------------------------------------------
// 4. Cross-engine first sentence undelivered: exit 7 + roster sync
// ---------------------------------------------------------------------------

#[test]
fn c1515_4_cross_engine_first_sentence_undelivered_exit7_roster_synced_blocked() {
    let deliver_calls = Arc::new(AtomicUsize::new(0));
    let deliver_counter = Arc::clone(&deliver_calls);
    let (dir, outcome, _calls, stop_counter) = run_exec_case(
        obs_new_codex(),
        Some(json!({ "engine": "codex" })),
        None,
        "",
        move |deps| {
            deps.env.remove("HC_BIN");
            deps.first_sentence_wait_ms = Some(0);
            let counter = Arc::clone(&deliver_counter);
            deps.deliver_system_now = Some(Arc::new(
                move |_root: &Path, _role: &str, _text: &str, _opts, _deps| {
                    counter.fetch_add(1, Ordering::SeqCst);
                    DeliverOutcome {
                        ok: false,
                        id: None,
                        reason: Some("courier_hold".to_string()),
                        ..Default::default()
                    }
                },
            ));
        },
    );
    let root = dir.path();
    assert_eq!(stop_counter.load(Ordering::SeqCst), 1, "old session stopped");
    assert_eq!(deliver_calls.load(Ordering::SeqCst), 1, "first sentence attempted");
    assert!(!outcome.ok, "{outcome:?}");
    assert_eq!(outcome.exit_code, 7, "{outcome:?}");
    assert_eq!(outcome.blocked, Some(true), "{outcome:?}");

    // sync_engine_on_exit7: roster engine already follows the new
    // engine even though the first sentence never landed.
    let parsed = codinghub_project::roster::parse_roster(root).expect("roster");
    let leader = parsed
        .members
        .iter()
        .find(|m| m.role == "leader")
        .expect("leader row");
    assert_eq!(
        leader.engine.as_deref(),
        Some("codex"),
        "roster engine must be synced on exit7: {parsed:?}"
    );

    // finalize_failed_surgery (session_mutated): lock immediately
    // blocked, not left in a plain switching state.
    let lock = rotate_lock::read_rotate_lock(root, "leader").expect("blocked lock retained");
    assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)), "{lock:?}");
    let reason = lock
        .get("blockedReason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        reason.contains("first_sentence_undelivered"),
        "blockedReason should name the undelivered first sentence, got {reason:?} ({lock:?})"
    );
    assert!(
        calls_with(&_calls, "codinghub.lifecycle=rotating_blocked"),
        "label must land on rotating_blocked: {:?}",
        _calls.lock().expect("calls")
    );
}

// ---------------------------------------------------------------------------
// 5. Switching-phase self --complete
// ---------------------------------------------------------------------------

#[test]
fn c1515_5_switching_self_complete_new_pid_changed_unlocks() {
    // Scenario A: newPid/oldFgPid differ (no newNativeId recorded)
    // -> the new session itself may complete.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_new_claude();
        obs.fg_pid = Some(987_655);
        let deps = base_deps(&home, &calls, obs);
        rotate_lock::write_rotate_lock(
            root,
            "leader",
            &json!({
                "phase": "switching",
                "pid": std::process::id(),
                "mode": "auto",
                "engine": "claude",
                "oldNativeId": "sess-leader",
                "oldFgPid": 987_654,
                "newPid": 987_655,
            }),
        )
        .expect("write lock");
        let params = params_for(root, "leader", self_caller("leader"));
        let outcome = cmd_complete(&params, &deps, &noop_log()).expect("switching self-complete");
        assert_eq!(outcome.exit_code, 0);
        assert!(
            rotate_lock::read_rotate_lock(root, "leader").is_none(),
            "self-complete must clear the lock"
        );
        assert!(
            calls_with(&calls, "hc:label t-leader codinghub.lifecycle="),
            "lifecycle label must be cleared: {:?}",
            calls.lock().expect("calls")
        );
    }
    // Scenario B (negative control): pids unchanged and no new id
    // -> self-complete refused, lock retained.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_old();
        obs.fg_pid = Some(987_654);
        let deps = base_deps(&home, &calls, obs);
        rotate_lock::write_rotate_lock(
            root,
            "leader",
            &json!({
                "phase": "switching",
                "pid": std::process::id(),
                "mode": "auto",
                "engine": "claude",
                "oldNativeId": "sess-leader",
                "oldFgPid": 987_654,
                "newPid": 987_654,
            }),
        )
        .expect("write lock");
        let params = params_for(root, "leader", self_caller("leader"));
        let err = cmd_complete(&params, &deps, &noop_log())
            .expect_err("unchanged pids must refuse self-complete");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(
            rotate_lock::read_rotate_lock(root, "leader").is_some(),
            "refused complete must retain the lock"
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Handoff redaction failure is fail-closed
// ---------------------------------------------------------------------------

#[test]
fn c1515_6_redact_failure_writes_no_archive_or_latest_and_leaks_no_secret() {
    let (dir, outcome, _calls, _stop_counter) = run_exec_case(
        obs_new_claude(),
        None,
        None,
        &format!("\n凭据备忘：{SECRET_TOKEN}\n"),
        |deps| {
            // Simulate the redact stage failing (the Err branch of
            // `redact_for_archive`): every archive write must be
            // skipped instead of persisting unredacted text.
            deps.redact = Some(Arc::new(|_text: &str| {
                Err("rule4 redact failed".to_string())
            }));
        },
    );
    let root = dir.path();
    let handoff_dir =
        codinghub_lifecycle::rotate::handoff::get_handoff_dir(root, "leader").expect("handoff dir");
    assert!(
        !handoff_dir.join("LATEST.md").exists(),
        "LATEST.md must not be written when redaction fails"
    );
    let mut files = Vec::new();
    collect_files(&handoff_dir, &mut files);
    for file in &files {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        assert!(
            !name.ends_with("-handoff.md") && !name.ends_with("-transcript.md"),
            "archive snapshot/transcript must not be written on redact failure: {file:?}"
        );
        if let Ok(text) = std::fs::read_to_string(file) {
            assert!(
                !text.contains(SECRET_TOKEN),
                "secret must never reach disk under the handoff dir: {file:?}"
            );
        }
    }
    // The surgery itself still finalizes the captured session
    // (hard-fallback style continue), it just persists nothing.
    assert_eq!(
        outcome.new_native_id.as_deref(),
        Some(NEW_ID),
        "capture still completes without persisting unredacted drafts: {outcome:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. Legacy .inbox migration into the mail office
// ---------------------------------------------------------------------------

#[test]
fn c1515_7_flush_inbox_queue_migrates_good_keeps_bad_never_direct() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let inbox = root.join("work/handoffs/leader/.inbox");
    std::fs::create_dir_all(&inbox).expect("inbox dir");
    write_file(
        &inbox.join("good.json"),
        &json!({
            "from": "leader",
            "to": "leader",
            "signed": "[from: leader] c1515 inbox migration",
            "ts": 1_700_000_004_000_i64,
        })
        .to_string(),
    );
    write_file(&inbox.join("bad.json"), "{not json");
    // Valid JSON but unsigned: also retained in place.
    write_file(
        &inbox.join("unsigned.json"),
        &json!({ "from": "leader", "to": "leader", "ts": 1_700_000_005_000_i64 }).to_string(),
    );

    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let logs_clone = Arc::clone(&logs);
    let on_log: LogFn = Arc::new(move |name: &str, detail: &str| {
        logs_clone
            .lock()
            .expect("logs")
            .push(format!("{name}:{detail}"));
    });
    let outcome = flush_inbox_queue(root, "leader", "t-leader", Some(&on_log));
    assert_eq!(outcome.flushed, 1, "{outcome:?}");
    assert_eq!(outcome.corrupt, 2, "{outcome:?}");
    assert_eq!(outcome.failed, 0, "{outcome:?}");
    assert_eq!(outcome.remaining, 0, "{outcome:?}");

    assert!(!inbox.join("good.json").exists(), "good letter migrated away");
    assert!(inbox.join("bad.json").exists(), "corrupt letter retained");
    assert!(inbox.join("unsigned.json").exists(), "unsigned letter retained");

    let queue = rotate_lock::list_queue(root, "leader");
    assert_eq!(queue.len(), 1, "exactly the good letter queued: {queue:?}");
    assert_eq!(
        queue[0].get("state").and_then(Value::as_str),
        Some("queued"),
        "migrated letter must wait in the office queue, never direct-delivered: {queue:?}"
    );
    assert!(
        logs.lock()
            .expect("logs")
            .iter()
            .any(|l| l.contains(".inbox 迁移入邮局")),
        "migration must be logged: {:?}",
        logs.lock().expect("logs")
    );
}

// ---------------------------------------------------------------------------
// 8. Schedule tick vs concurrent delete/modify
// ---------------------------------------------------------------------------

fn now_jan15_10am() -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis()
}

fn task_input(overrides: Value) -> Value {
    let mut base = json!({
        "name": "每日简报",
        "to": "leader",
        "message": "请处理今日简报",
        "trigger": {"kind": "daily", "hour": 9, "minute": 30}
    });
    if let (Value::Object(base_obj), Value::Object(over)) = (&mut base, overrides) {
        for (k, v) in over {
            base_obj.insert(k, v);
        }
    }
    base
}

fn seed_due_daily(root: &Path, name: &str, t0: i64) -> String {
    let created = upsert_schedule(
        root,
        &task_input(json!({ "name": name })),
        UpsertOptions {
            allowed_recipients: None,
            now_ms: t0 - 86_400_000,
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

#[test]
fn c1515_8a_delete_during_delivery_never_resurrected_or_redelivered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let id = seed_due_daily(&root, "victim", t0);
    let deliver_count = Arc::new(AtomicUsize::new(0));
    let root_del = root.clone();
    let id_del = id.clone();
    let counter = Arc::clone(&deliver_count);
    let deliver = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        counter.fetch_add(1, Ordering::SeqCst);
        // Concurrent delete lands while this firing is in flight.
        let _ = delete_schedule(&root_del, &id_del);
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-del".to_string()),
        })
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(deliver_count.load(Ordering::SeqCst), 1, "delivered once");
    assert_eq!(outcome.triggered, vec![id.clone()], "{outcome:?}");
    assert!(
        read_disk_tasks(&root).is_empty(),
        "deleted task must never be resurrected by post-delivery bookkeeping: {:?}",
        read_disk_tasks(&root)
    );
    let plain_counter = Arc::clone(&deliver_count);
    let plain = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        plain_counter.fetch_add(1, Ordering::SeqCst);
        Ok(ScheduleDeliveryResult::default())
    };
    let outcome2 = tick_project_schedules(&root, &plain, t0 + 60_000);
    assert!(outcome2.triggered.is_empty(), "{outcome2:?}");
    assert_eq!(
        deliver_count.load(Ordering::SeqCst),
        1,
        "deleted task must never be redelivered"
    );
}

#[test]
fn c1515_8b_earlier_delivery_disables_later_task_claim_recheck_skips_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let first_id = seed_due_daily(&root, "first", t0);
    let second_id = seed_due_daily(&root, "second", t0);
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let root_del = root.clone();
    let second_del = second_id.clone();
    let seen_del = Arc::clone(&seen);
    let deliver = move |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        let id = d.task["id"].as_str().unwrap_or_default().to_string();
        seen_del.lock().expect("seen").push(id);
        if d.task["name"].as_str() == Some("first") {
            // While delivering the first task, disable the second —
            // the tick must re-read before claiming it.
            let _ = toggle_schedule(
                &root_del,
                &second_del,
                false,
                ToggleOptions {
                    allowed_recipients: None,
                    now_ms: t0,
                },
            );
        }
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-x".to_string()),
        })
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    let seen_ids = seen.lock().expect("seen").clone();
    assert_eq!(
        seen_ids,
        vec![first_id.clone()],
        "disabled-later task must not be claimed or delivered from the stale snapshot"
    );
    assert_eq!(outcome.triggered, vec![first_id], "{outcome:?}");
    let tasks = read_disk_tasks(&root);
    let second = tasks
        .iter()
        .find(|t| t["id"] == second_id)
        .expect("second retained (disabled, not deleted)");
    assert_eq!(second["enabled"], json!(false), "{second:?}");
    assert_eq!(second["runCount"], json!(0), "{second:?}");
}

#[test]
fn c1515_8c_modify_during_delivery_merge_respects_latest_trigger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let id = seed_due_daily(&root, "mutable", t0);
    let sentinel_next = "2027-01-15T10:00:00.000Z";
    let root_del = root.clone();
    let deliver = move |_d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        // Concurrent edit lands while this firing is in flight:
        // retitle, switch trigger kind, push nextRunAt out a year.
        let path = schedules_file_path(&root_del);
        let mut store: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("store")).expect("json");
        if let Some(tasks) = store["tasks"].as_array_mut() {
            for task in tasks.iter_mut() {
                task["name"] = json!("modified-mid-delivery");
                task["trigger"] = json!({ "kind": "once_delay", "delayMinutes": 100000 });
                task["nextRunAt"] = json!(sentinel_next);
            }
        }
        std::fs::write(&path, serde_json::to_string(&store).expect("ser")).expect("rewrite");
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-mod".to_string()),
        })
    };
    let outcome = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(outcome.triggered, vec![id.clone()], "{outcome:?}");
    let tasks = read_disk_tasks(&root);
    let task = tasks
        .iter()
        .find(|t| t["id"] == id)
        .expect("task retained");
    assert_eq!(task["name"], json!("modified-mid-delivery"), "{task:?}");
    assert_eq!(
        task["trigger"]["kind"],
        json!("once_delay"),
        "concurrent trigger edit must survive bookkeeping: {task:?}"
    );
    assert_eq!(
        task["nextRunAt"],
        json!(sentinel_next),
        "bookkeeping must not recompute nextRunAt from the stale snapshot kind: {task:?}"
    );
    assert_eq!(task["enabled"], json!(true), "{task:?}");
    assert_eq!(task["runCount"], json!(1), "{task:?}");
    assert!(
        task.get("firing").is_none(),
        "claim released after booking: {task:?}"
    );
}

// ---------------------------------------------------------------------------
// 9. Account environment matrix + implicit seat profile
// ---------------------------------------------------------------------------

fn relaunch_cmd(
    engine: &str,
    launch: Option<&str>,
    profile: ResolvedProfile,
    fg_argv: &str,
) -> String {
    let outcome = build_relaunch_command(&BuildRelaunchParams {
        engine: engine.to_string(),
        launch_engine: launch.map(str::to_string),
        cross_engine: false,
        explicit_agent_choice: false,
        iso1: None,
        fg_argv: fg_argv.to_string(),
        labels: BTreeMap::new(),
        full_access: true,
        disable_native: false,
        extra_args: Vec::new(),
        host_home: Some(PathBuf::from("/fake/host-home")),
        shims_dir: None,
        agy_default_home: Some(Some(PathBuf::from("/fake/host-home"))),
        mail_inject: None,
        profile_resolved: Some(profile),
        pane_launcher_path: None,
        env: HashMap::new(),
        ..Default::default()
    });
    assert!(outcome.ok, "{outcome:?}");
    outcome.cmd.expect("cmd")
}

#[test]
fn c1515_9a_account_env_matrix_api_replica_native_agy() {
    // --- api_replica (claude + codex): config-dir only, never HOME.
    let spec = build_offline_profile_env_spec(
        "claude",
        "api_replica",
        Some("/fake/account-api"),
    );
    assert_eq!(
        spec.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some("/fake/account-api"),
        "{spec:?}"
    );
    assert!(!spec.env.contains_key("HOME"), "{spec:?}");
    assert!(!spec.unset_env.contains(&"CLAUDE_CONFIG_DIR".to_string()), "{spec:?}");
    assert!(spec.unset_env.contains(&"CODEX_HOME".to_string()), "{spec:?}");
    let spec_codex =
        build_offline_profile_env_spec("codex", "api_replica", Some("/fake/account-api"));
    assert_eq!(
        spec_codex.env.get("CODEX_HOME").map(String::as_str),
        Some("/fake/account-api"),
        "{spec_codex:?}"
    );
    assert!(!spec_codex.env.contains_key("HOME"), "{spec_codex:?}");

    // Even if an upstream resolved profile smuggles a HOME entry,
    // the relaunch command builder must drop it.
    let mut api_env = BTreeMap::new();
    api_env.insert(
        "CLAUDE_CONFIG_DIR".to_string(),
        "/fake/account-api".to_string(),
    );
    api_env.insert("HOME".to_string(), "/evil-home".to_string());
    let cmd = relaunch_cmd(
        "claude",
        None,
        ResolvedProfile {
            ok: true,
            kind: "api_replica".to_string(),
            account_home: Some("/fake/account-api".to_string()),
            env: api_env,
            unset_env: vec!["CODEX_HOME".to_string()],
            ..Default::default()
        },
        "claude --resume sess-leader",
    );
    assert!(
        cmd.contains("CLAUDE_CONFIG_DIR='/fake/account-api'"),
        "api_replica writes CLAUDE_CONFIG_DIR: {cmd}"
    );
    assert!(!cmd.contains("/evil-home"), "smuggled HOME dropped: {cmd}");
    assert!(!cmd.contains("HOME="), "api_replica never writes HOME: {cmd}");

    // --- native: every non-agy config dir is unset, none assigned.
    let native_spec =
        build_offline_profile_env_spec("claude", "native", Some("/fake/should-ignore"));
    assert_eq!(
        native_spec.unset_env,
        vec![
            "CLAUDE_CONFIG_DIR".to_string(),
            "CODEX_HOME".to_string(),
            "KIMI_CODE_HOME".to_string(),
            "GROK_HOME".to_string(),
        ],
        "{native_spec:?}"
    );
    assert!(!native_spec.env.contains_key("CLAUDE_CONFIG_DIR"), "{native_spec:?}");
    assert!(!native_spec.env.contains_key("CODEX_HOME"), "{native_spec:?}");
    let native_cmd = relaunch_cmd(
        "claude",
        None,
        ResolvedProfile {
            ok: true,
            kind: "native".to_string(),
            ..Default::default()
        },
        "claude --resume sess-leader",
    );
    for var in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "KIMI_CODE_HOME", "GROK_HOME"] {
        assert!(
            native_cmd.contains(&format!("-u {var}")),
            "native clears {var}: {native_cmd}"
        );
        assert!(
            !native_cmd.contains(&format!("{var}=")),
            "native never assigns {var}: {native_cmd}"
        );
    }
    assert!(
        native_cmd.contains("-u EDITOR"),
        "native sanitize list applies: {native_cmd}"
    );

    // --- agy account_home: HOME is the config dir.
    let agy_spec =
        build_offline_profile_env_spec("agy", "account_home", Some("/fake/agy-home"));
    assert_eq!(
        agy_spec.env.get("HOME").map(String::as_str),
        Some("/fake/agy-home"),
        "{agy_spec:?}"
    );
    let agy_cmd = relaunch_cmd(
        "agy",
        None,
        ResolvedProfile {
            ok: true,
            kind: "account_home".to_string(),
            account_home: Some("/fake/agy-home".to_string()),
            ..Default::default()
        },
        "agy --conversation sess-old-xyz",
    );
    assert!(
        agy_cmd.contains("HOME='/fake/agy-home'"),
        "agy account_home writes HOME: {agy_cmd}"
    );
}

#[test]
fn c1515_9b_implicit_seat_profile_applicability_matrix() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let host_home = root.join("host-home");
    std::fs::create_dir_all(&host_home).expect("host home");
    let api_dir = root.join("account-api");
    std::fs::create_dir_all(&api_dir).expect("api dir");
    let acc_dir = root.join("my-acc");
    std::fs::create_dir_all(&acc_dir).expect("acc dir");
    let missing_dir = root.join("missing-acc");

    let labels_for = |account_home: &Path| {
        BTreeMap::from([(
            "agent_panel.account_home".to_string(),
            account_home.to_string_lossy().to_string(),
        )])
    };
    let base_params = |engine: &str, account_home: &Path| ImplicitSeatProfileParams {
        engine: engine.to_string(),
        launch_engine: None,
        cross_engine: false,
        explicit_profile: String::new(),
        labels: labels_for(account_home),
        proc_config_dir: None,
        persisted_seat_env: None,
        host_home: Some(host_home.clone()),
        dir_exists: None,
        env: HashMap::new(),
    };

    // Cross-engine: implicit resolution stands down entirely,
    // even when the seat dir is missing.
    let mut p = base_params("claude", &missing_dir);
    p.cross_engine = true;
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok && out.profile.is_none(), "cross stands down: {out:?}");

    // Mismatched launch engine stands down.
    let mut p = base_params("claude", &missing_dir);
    p.launch_engine = Some("codex".to_string());
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok && out.profile.is_none(), "launch mismatch stands down: {out:?}");

    // Explicit profile wins over implicit resolution.
    let mut p = base_params("claude", &missing_dir);
    p.explicit_profile = "some-explicit-profile".to_string();
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok && out.profile.is_none(), "explicit stands down: {out:?}");

    // agy is not an implicit-profile engine.
    let p = base_params("agy", &missing_dir);
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok && out.profile.is_none(), "agy stands down: {out:?}");

    // Same engine, seat dir missing: fail-closed account_home_missing.
    let p = base_params("claude", &missing_dir);
    let out = resolve_implicit_seat_profile(&p);
    assert!(!out.ok, "missing seat dir must fail: {out:?}");
    assert_eq!(out.code.as_deref(), Some("account_home_missing"), "{out:?}");
    assert_eq!(
        out.account_home.as_deref(),
        Some(missing_dir.to_string_lossy().as_ref()),
        "{out:?}"
    );
    assert!(out.profile.is_none(), "{out:?}");

    // Existing account-api dir -> api_replica profile.
    let p = base_params("claude", &api_dir);
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok, "{out:?}");
    let profile = out.profile.expect("api profile");
    assert_eq!(profile.kind, "api_replica", "{profile:?}");
    assert_eq!(
        profile.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(api_dir.to_string_lossy().as_ref()),
        "{profile:?}"
    );
    assert!(!profile.env.contains_key("HOME"), "{profile:?}");

    // Existing plain account dir -> account_home profile.
    let p = base_params("claude", &acc_dir);
    let out = resolve_implicit_seat_profile(&p);
    assert!(out.ok, "{out:?}");
    let profile = out.profile.expect("account profile");
    assert_eq!(profile.kind, "account_home", "{profile:?}");
}
