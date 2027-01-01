//! C1448 regression tests: detached-worker spawn discipline and
//! lock identity (§1), `codinghub-mail` delegation smoke (§2 is
//! covered by the existing suites plus the oversize/queue paths
//! here), the six write-failure-before/after-stop cases (§3), and
//! the ten §4 fixes. All state lives in `tempfile` isolation;
//! terminals/mail are fakes except the panel-socket oversize test
//! which serves a real local unix socket.

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_exec, cmd_prepare, pi_cleanup_default, require_writing_instruction,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use codinghub_lifecycle::rotate::prepare::{
    resolve_rotate_context, wait_force_input_box_ready, write_reused_pending_handoff,
};
use codinghub_lifecycle::rotate::surgery::{
    capture_new_native_id, delete_old_native_session_via_panel, exec_surgery,
    extract_id_from_argv_default, finalize_captured_session, get_engine_spec,
    is_target_engine_running, require_first_sentence, rollback_via_heal_member,
    ExecSurgeryParams, FinalizeCapturedParams,
};
use codinghub_lifecycle::rotate::worker::cleanup_owned_lock_on_abort;
use codinghub_lifecycle::rotate::{
    DeliverOutcome, DetachedWorkerReq, HcResult, LogFn, NativeIdLookupOutcome, PanelDeleteOutcome,
    PiCleanupCtx, RollbackReq, RotateCaller, RotateDeps, RotateTermObs, StorageInfo, StopOutcome,
    detached_worker_args,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;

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

fn stub_gateways() -> (Arc<dyn TerminalIo>, Arc<dyn MailSender>) {
    (Arc::new(StubTerminalIo), Arc::new(StubMailSender))
}

type CallLog = Arc<Mutex<Vec<String>>>;

const NEW_ID: &str = "sess-new-9999";
const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";
const ROSTER_AGY: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | agy | t-leader | sess-old-agy1 | — | — | local | 在岗 | |\n";
const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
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
    Arc::new(move || base.fetch_add(1, Ordering::SeqCst))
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

fn obs_new() -> RotateTermObs {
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

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs, hc_bin: bool) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let (terminal_io, mail_sender) = stub_gateways();
    let mut deps = RotateDeps::new(terminal_io, mail_sender);
    let mut env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
        ("ROTATE_POLL_MS", "1"),
        ("XDG_RUNTIME_DIR", &home.to_string_lossy()),
    ]);
    if hc_bin {
        env.insert("HC_BIN".to_string(), "fake-hc".to_string());
    }
    deps.env = env;
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_hc.lock().expect("calls").push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    deps.hc_get = Some(Arc::new(move |_term: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_term: &str| "────────────\n❯ \n────────────\n".to_string()));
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
    let (roster, member) = resolve_rotate_context(root, role).expect("resolve rotate context");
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

fn calls_with(calls: &CallLog, needle: &str) -> bool {
    calls.lock().expect("calls").iter().any(|c| c.contains(needle))
}

fn self_caller() -> RotateCaller {
    RotateCaller {
        role: "leader".to_string(),
        in_hc: true,
        position: Some("leader".to_string()),
        is_subcli: false,
        is_external: false,
    }
}

/// Surgery-ready deps mirroring the block4 happy-path fakes.
fn surgery_deps(
    home: &Path,
    calls: &CallLog,
    old_obs: RotateTermObs,
    new_obs: RotateTermObs,
    stop_calls: Arc<AtomicUsize>,
) -> RotateDeps {
    let mut deps = base_deps(home, calls, old_obs.clone(), true);
    let seq = Arc::new(AtomicUsize::new(0));
    let old_c = old_obs.clone();
    let new_c = new_obs;
    deps.hc_get = Some(Arc::new(move |_term: &str| {
        if seq.fetch_add(1, Ordering::SeqCst) < 2 {
            old_c.clone()
        } else {
            new_c.clone()
        }
    }));
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_calls.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            new_pid: Some(987_655),
            ..Default::default()
        }
    }));
    deps.list_engine_session_ids = Some(Arc::new(|_engine: &str, _ctx| {
        vec!["sess-leader".to_string()]
    }));
    deps.measure_session_storage = Some(Arc::new(|_engine: &str, _ctx| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
    deps.lookup_native_id = Some(Arc::new(
        |_engine: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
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

// ---------------------------------------------------------------------------
// §3 step 1: prepare dirs/lock/label failures abort before "已挂起"
// ---------------------------------------------------------------------------

#[test]
fn s3_step1_prepare_dir_failure_aborts_not_hung() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(dir.path(), ROSTER_TWO);
    // Block handoff-dir creation: role path exists as a regular file.
    let handoff_role = dir.path().join("work").join("handoffs").join("leader");
    write_file(&handoff_role, "not a dir");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let deps = base_deps(&home, &calls, obs, true);
    let params = params_for(dir.path(), "leader", self_caller(), CmdOpts::default());
    let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("prepare must abort");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("交接目录创建失败"), "{}", err.message);
    assert!(!calls_with(&calls, "codinghub.lifecycle=rotating"));
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
}

// ---------------------------------------------------------------------------
// §3 step 2: archive/LATEST/transcript write failure stops pre-stop
// ---------------------------------------------------------------------------

#[test]
fn s3_step2_latest_write_failure_aborts_before_stop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(root, ROSTER_TWO);
    let handoff_dir =
        codinghub_lifecycle::rotate::handoff::get_handoff_dir(root, "leader").expect("dir");
    std::fs::create_dir_all(handoff_dir.join("LATEST.md")).expect("LATEST.md as dir");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let deps = surgery_deps(&home, &calls, obs_old(), obs_new(), Arc::clone(&stop_calls));
    write_lock(root, "leader", exec_lock_json());
    let pending = pending_path(root, "leader");
    write_file(&pending, VALID_PENDING);
    let params = params_for(
        root,
        "leader",
        self_caller(),
        CmdOpts {
            inline: true,
            ..Default::default()
        },
    );
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("LATEST write must abort");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("LATEST"), "{}", err.message);
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "old process untouched");
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_none(), "lock cleared");
    assert!(pending.exists(), "pending retained");
}

// ---------------------------------------------------------------------------
// §3 step 3: finalize writeback failure keeps pending + blocked
// ---------------------------------------------------------------------------

#[test]
fn s3_step3_finalize_failure_keeps_pending_and_blocked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    // Roster without the leader row: roster new-id writeback fails.
    let roster_no_leader = "mode: M\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";
    write_roster(root, roster_no_leader);
    let handoff_dir =
        codinghub_lifecycle::rotate::handoff::get_handoff_dir(root, "leader").expect("dir");
    std::fs::create_dir_all(&handoff_dir).expect("handoff dir");
    write_file(
        &handoff_dir.join("LATEST.md"),
        "---\nnew_session_id: ''\n---\nbody\n",
    );
    let pending = pending_path(root, "leader");
    write_file(&pending, VALID_PENDING);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old(), true);
    let outcome = finalize_captured_session(
        &FinalizeCapturedParams {
            root: root.to_path_buf(),
            role: "leader".to_string(),
            term: "t-leader".to_string(),
            engine: "claude".to_string(),
            launch_engine: "claude".to_string(),
            handoff_dir: handoff_dir.clone(),
            old_id8: "sess-lea".to_string(),
            new_id: NEW_ID.to_string(),
            ..Default::default()
        },
        &deps,
        &noop_log(),
    );
    assert!(!outcome.ok, "finalize must report failure");
    assert_eq!(outcome.exit_code, 7);
    assert!(
        outcome
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("roster"),
        "{:?}",
        outcome.reason
    );
    assert!(pending.exists(), "pending handoff retained on blocked finalize");
    let lock = rotate_lock::read_rotate_lock(root, "leader").expect("blocked lock");
    assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)));
    assert!(calls_with(&calls, "codinghub.lifecycle=rotating_blocked"));
}

// ---------------------------------------------------------------------------
// §3 step 4: reused-archive write failure falls through to hard cost
// ---------------------------------------------------------------------------

#[test]
fn s3_step4_reuse_write_failure_returns_err_for_hard_fallback() {
    let dir = tempfile::tempdir().expect("tempdir");
    let pending_as_dir = dir.path().join("pending-as-dir");
    std::fs::create_dir_all(&pending_as_dir).expect("pending dir");
    let err = write_reused_pending_handoff(&pending_as_dir, "reused body\n")
        .expect_err("reuse write onto a directory must fail");
    assert!(!err.is_empty());
    let pending_file = dir.path().join("ok").join(".pending-handoff.md");
    write_reused_pending_handoff(&pending_file, "reused body\n").expect("normal write");
    assert_eq!(
        std::fs::read_to_string(&pending_file).expect("read back"),
        "reused body\n"
    );
}

// ---------------------------------------------------------------------------
// §3 step 5: first-sentence / writing-instruction render failures
// ---------------------------------------------------------------------------

#[test]
fn s3_step5_render_failure_guards_abort() {
    let err = require_first_sentence(Err("boom".to_string())).expect_err("err propagates");
    assert!(err.contains("first_sentence_render_failed"), "{err}");
    let err = require_first_sentence(Ok("   ".to_string())).expect_err("empty rejected");
    assert!(err.contains("first_sentence_render_empty"), "{err}");
    assert_eq!(
        require_first_sentence(Ok("hello".to_string())).expect("ok"),
        "hello"
    );
    let err = require_writing_instruction(Err("boom".to_string())).expect_err("err propagates");
    assert!(err.contains("渲染失败"), "{err}");
    assert!(require_writing_instruction(Ok(String::new())).is_err());
    assert_eq!(
        require_writing_instruction(Ok("do write".to_string())).expect("ok"),
        "do write"
    );
}

// ---------------------------------------------------------------------------
// §3 step 6: inject files not landed -> launch without inject
// ---------------------------------------------------------------------------

#[test]
fn s3_step6_inject_not_landed_launches_without_inject() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = surgery_deps(&home, &calls, obs_old(), obs_new(), Arc::clone(&stop_calls));
    deps.mail_inject = Some(Some(codinghub_engines::MailInjectPlan {
        ok: true,
        engine: "claude".to_string(),
        launch_path: "claude".to_string(),
        channels: vec!["pty".to_string()],
        argv: vec!["--inject-marker".to_string()],
        env: BTreeMap::from([("INJECTED".to_string(), "1".to_string())]),
        files: vec![codinghub_engines::MailInjectFile {
            path: "../evil-echo".to_string(),
            content: "x".to_string(),
            mode: 0o644,
        }],
        strip_flags: Vec::new(),
        restart_argv: Vec::new(),
    }));
    write_lock(root, "leader", exec_lock_json());
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let params = params_for(
        root,
        "leader",
        self_caller(),
        CmdOpts {
            inline: true,
            ..Default::default()
        },
    );
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("surgery succeeds without inject");
    assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
    assert!(calls_with(&calls, "hc:send"), "launch command sent");
    assert!(
        !calls_with(&calls, "--inject-marker"),
        "inject argv must not be launched when files did not land: {:?}",
        calls.lock().expect("calls")
    );
}

// ---------------------------------------------------------------------------
// §1 detached worker: spawn failure, spawn success lock identity
// ---------------------------------------------------------------------------

#[test]
fn s1_detached_spawn_failure_errors_and_clears_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = surgery_deps(&home, &calls, obs_old(), obs_new(), Arc::clone(&stop_calls));
    deps.spawn_detached_worker_fn = Some(Arc::new(|_req: &DetachedWorkerReq| {
        Err("boom-spawn".to_string())
    }));
    write_lock(root, "leader", exec_lock_json());
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let params = params_for(root, "leader", self_caller(), CmdOpts::default());
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("spawn failure is fatal");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("后台手术进程拉起失败"), "{}", err.message);
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "never fell back to inline");
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_none(), "lock cleared");
    assert!(calls_with(&calls, "codinghub.lifecycle="), "label cleared");
}

#[test]
fn s1_detached_spawn_success_records_pid_and_starttime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = surgery_deps(&home, &calls, obs_old(), obs_new(), Arc::clone(&stop_calls));
    deps.proc_root = Some(PathBuf::from("/proc"));
    let children: Arc<Mutex<Vec<std::process::Child>>> = Arc::new(Mutex::new(Vec::new()));
    let children_c = Arc::clone(&children);
    deps.spawn_detached_worker_fn = Some(Arc::new(move |req: &DetachedWorkerReq| {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let pid = child.id() as i64;
        children_c.lock().expect("children").push(child);
        // C1490 §I.5 + C1501 §I.1/§I.2: fake worker reports
        // adoption for this launch's nonce and stamps its own
        // identity (the real worker's pid is the spawn pid; the
        // launcher never writes it back).
        let _ = rotate_lock::mark_worker_adopted(
            &req.root,
            &req.role,
            req.worker_nonce.as_deref().unwrap_or(""),
            codinghub_lifecycle::traits::now_ms(),
        );
        let mut id_patch = json!({"pid": pid});
        if let Some(st) = rotate_lock::proc_start_time(pid, Path::new("/proc")) {
            id_patch["startTime"] = json!(st);
        }
        let _ = rotate_lock::write_rotate_lock(&req.root, &req.role, &id_patch);
        Ok(pid)
    }));
    write_lock(root, "leader", exec_lock_json());
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let params = params_for(root, "leader", self_caller(), CmdOpts::default());
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("detached spawn succeeds");
    assert_eq!(outcome.exit_code, 0);
    let stdout = outcome.stdout.expect("stdout");
    assert!(stdout.contains("已脱离拉起（pid="), "{stdout}");
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "surgery not run inline");
    let lock = rotate_lock::read_rotate_lock(root, "leader").expect("lock present");
    let child_pid = lock.get("pid").and_then(Value::as_i64).expect("worker pid");
    assert!(child_pid > 0);
    assert!(stdout.contains(&format!("pid={child_pid}")), "{stdout}");
    let recorded_start = lock
        .get("startTime")
        .and_then(Value::as_str)
        .expect("startTime recorded");
    let live_start = rotate_lock::proc_start_time(child_pid, Path::new("/proc"))
        .expect("live proc starttime");
    assert_eq!(recorded_start, live_start);
    for child in children.lock().expect("children").iter_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn s1_lock_pid_match_worker_and_starttime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proc = dir.path().join("proc");
    let pid = 424242_i64;
    let pdir = proc.join(pid.to_string());
    std::fs::create_dir_all(&pdir).expect("pid dir");
    std::fs::write(
        pdir.join("cmdline"),
        b"codinghub-core rotate-worker leader --detached-worker\0",
    )
    .expect("cmdline");
    let stat = format!("{} (codinghub-core) S {}99999 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1\n", pid, "1 ".repeat(18));
    std::fs::write(pdir.join("stat"), stat).expect("stat");
    assert!(rotate_lock::is_rotate_lock_pid_match(pid, &proc), "worker recognised");
    assert!(rotate_lock::is_rotate_lock_pid_match_at(pid, &proc, Some("99999")));
    assert!(
        !rotate_lock::is_rotate_lock_pid_match_at(pid, &proc, Some("11111")),
        "starttime mismatch means PID reuse"
    );
    // Legacy rotate.mjs cmdline still matches.
    std::fs::write(pdir.join("cmdline"), b"node /x/scripts/rotate.mjs leader --exec\0")
        .expect("cmdline2");
    assert!(rotate_lock::is_rotate_lock_pid_match(pid, &proc));
}

#[test]
fn s1_detached_worker_args_pass_through() {
    let req = DetachedWorkerReq {
        root: PathBuf::from("/tmp/proj-x"),
        role: "leader".to_string(),
        engine: Some("codex".to_string()),
        model: Some("gpt-x".to_string()),
        effort: Some("high".to_string()),
        profile: Some("native".to_string()),
        hard_fallback: true,
        watchdog_internal: false,
        worker_nonce: Some("nonce-xyz-123".to_string()),
        lock_fd: None,
    };
    let args = detached_worker_args(&req);
    assert_eq!(args[0], "rotate-worker");
    assert!(args.contains(&"leader".to_string()));
    assert!(args.contains(&"--project-root".to_string()));
    assert!(args.contains(&"/tmp/proj-x".to_string()));
    assert!(args.contains(&"--engine".to_string()) && args.contains(&"codex".to_string()));
    assert!(args.contains(&"--model".to_string()) && args.contains(&"gpt-x".to_string()));
    assert!(args.contains(&"--effort".to_string()) && args.contains(&"high".to_string()));
    assert!(args.contains(&"--profile".to_string()) && args.contains(&"native".to_string()));
    assert!(args.contains(&"--hard-fallback".to_string()));
    // C1480 §2: the one-time nonce rides along as --worker-nonce.
    let nonce_at = args.iter().position(|a| a == "--worker-nonce").expect("worker nonce arg");
    assert_eq!(args[nonce_at + 1], "nonce-xyz-123");
    assert_eq!(args.last().map(|s| s.as_str()), Some("--detached-worker"));
}

#[test]
fn s1_worker_cleanup_abort_lock_ownership() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old(), true);
    // Foreign pid: cleanup must not touch the lock.
    write_lock(
        root,
        "leader",
        json!({ "phase": "switching", "pid": 987_651, "mode": "auto" }),
    );
    assert!(!cleanup_owned_lock_on_abort(root, "leader", "t-leader", &deps, "SIGTERM"));
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_some());
    // Own pid: untouched session cleanup clears lock + label.
    write_lock(
        root,
        "leader",
        json!({ "phase": "switching", "pid": std::process::id(), "mode": "auto" }),
    );
    assert!(cleanup_owned_lock_on_abort(root, "leader", "t-leader", &deps, "SIGTERM"));
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_none());
}

// ---------------------------------------------------------------------------
// §4.1 default rollback wiring
// ---------------------------------------------------------------------------

#[test]
fn s4_01_rollback_wired_via_heal_member() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (terminal_io, mail_sender) = stub_gateways();
    let deps = RotateDeps::new(terminal_io.clone(), mail_sender);
    let rollback = deps.rollback_old_session.clone().expect("rollback wired by default");
    let req = RollbackReq {
        root: dir.path().to_path_buf(),
        role: "leader".to_string(),
        term: "t-leader".to_string(),
        old_engine: "claude".to_string(),
        old_native_id: Some("sess-old".to_string()),
        target_engine: "claude".to_string(),
        reason: "fg_not_started".to_string(),
    };
    let direct = rollback_via_heal_member(
        &req,
        &terminal_io,
        &deps.env.clone(),
    );
    assert!(!direct.ok);
    let reason = direct.reason.expect("reason");
    assert!(!reason.contains("not_configured"), "{reason}");
    let via_deps = rollback(&req);
    assert!(!via_deps.ok);
    assert!(
        !via_deps.reason.as_deref().unwrap_or_default().contains("not_configured"),
        "{:?}",
        via_deps.reason
    );
}

// ---------------------------------------------------------------------------
// §4.2 agy has in-place /new disabled and uses stop/relaunch
// ---------------------------------------------------------------------------

#[test]
fn s4_02_same_engine_default_prefers_in_place_new() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("home");
    write_roster(root, ROSTER_AGY);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut old_obs = obs_old();
    old_obs.fg_argv = "agy --resume sess-old-agy1".to_string();
    old_obs.labels = BTreeMap::from([
        (
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        ),
        // Isolate agy settings/model probing to the temp home so
        // the host's real agy default model cannot leak in.
        (
            "codinghub.agy_home".to_string(),
            home.to_string_lossy().to_string(),
        ),
    ]);
    let mut new_obs = obs_new();
    new_obs.fg_argv = "agy".to_string();
    let stop_calls = Arc::new(AtomicUsize::new(0));
    // No HC_BIN in env: the in-place eligibility gate runs; agy is now
    // ineligible (unsupported_engine), so surgery must stop and relaunch.
    let mut deps = surgery_deps(&home, &calls, old_obs, new_obs, Arc::clone(&stop_calls));
    deps.env.remove("HC_BIN");
    deps.enable_mail_inject = Some(false);
    deps.hc_read = Some(Arc::new(|_| "────────────────────\n> \n────────────────────\n".to_string()));
    let delivered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let delivered_c = Arc::clone(&delivered);
    deps.deliver_raw_command = Some(Arc::new(move |text: &str| {
        delivered_c.lock().expect("delivered").push(text.to_string());
        codinghub_lifecycle::rotate::RawDeliverOutcome {
            outcome: "queued".to_string(),
            reason: None,
        }
    }));
    deps.lookup_native_id = Some(Arc::new(
        |_e: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            NativeIdLookupOutcome {
                native_id: Some("sess-new-agy1".to_string()),
                how: Some("fake-lookup".to_string()),
            }
        },
    ));
    deps.list_engine_session_ids = Some(Arc::new(|_e: &str, _ctx| {
        vec!["sess-old-agy1".to_string()]
    }));
    deps.registry_path = Some(home.join("projects.json"));
    let (roster, member) = resolve_rotate_context(root, "leader").expect("context");
    write_file(&pending_path(root, "leader"), VALID_PENDING);
    let log_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_sink = Arc::clone(&log_lines);
    let collect_log: LogFn = Arc::new(move |name: &str, detail: &str| {
        log_sink
            .lock()
            .expect("logs")
            .push(format!("{name}: {detail}"));
    });
    let outcome = exec_surgery(
        &ExecSurgeryParams {
            root: root.to_path_buf(),
            member: member.clone(),
            lock: json!({
                "phase": "preparing",
                "pid": std::process::id(),
                "mode": "auto",
                "oldNativeId": "sess-old-agy1",
                "hcTerm": "t-leader",
                "engine": "agy",
                "startedAt": 1_700_000_000_000_i64,
            }),
            hard_fallback: false,
            full_access: true,
            target: None,
            mode: Some("M".to_string()),
            roster: Some(roster),
            resolved_profile: None,
            detached_worker: false,
        },
        &deps,
        &collect_log,
    );
    let logs_text = log_lines.lock().expect("logs").join("\n");
    assert!(outcome.ok, "stop/relaunch surgery ok: {outcome:?}\n{logs_text}");
    assert_eq!(outcome.new_native_id.as_deref(), Some("sess-new-agy1"));
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "same-engine agy uses blue-green without stop_engine\n{logs_text}");
    assert!(
        !delivered.lock().expect("delivered").iter().any(|t| t.contains("/new")),
        "in-place /new must not be sent for agy"
    );
    let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
    assert!(roster_text.contains("sess-new-agy1"), "roster rewritten");
}

// ---------------------------------------------------------------------------
// §4.3 codex resume, status_app, capture list fallback
// ---------------------------------------------------------------------------

#[test]
fn s4_03_codex_resume_status_app_and_list_fallback() {
    assert_eq!(
        extract_id_from_argv_default("codex", "codex resume sess-abc-123").as_deref(),
        Some("sess-abc-123")
    );
    let snap = TerminalSnapshot {
        role: "leader".to_string(),
        name: Some("t-leader".to_string()),
        hc_term: "t-leader".to_string(),
        address: None,
        engine: "codex".to_string(),
        native_id: None,
        live: true,
        state: Some("idle".to_string()),
        status_app: Some("codex".to_string()),
        fg_pid: Some(111),
        pid: None,
        argv: vec!["bash".to_string()],
        fg_argv: vec!["bash".to_string()],
        cwd: None,
        labels: BTreeMap::new(),
        env: BTreeMap::new(),
    };
    let obs = RotateTermObs::from_terminal_snapshot(&snap);
    assert_eq!(obs.status_app().as_deref(), Some("codex"));
    assert!(
        is_target_engine_running(&obs, get_engine_spec("codex")),
        "status.app identifies the new engine"
    );

    // Capture: argv/lookup miss, session listing fallback finds it.
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut cap_obs = obs_old();
    cap_obs.fg_argv = "codex".to_string();
    let mut deps = base_deps(&home, &calls, cap_obs, true);
    deps.extract_id_from_argv = Some(Arc::new(|_e: &str, _a: &str| None));
    deps.lookup_native_id = None;
    deps.list_engine_session_ids = Some(Arc::new(|_e: &str, _ctx| {
        vec!["sess-leader".to_string(), NEW_ID.to_string()]
    }));
    let exclude: HashSet<String> = HashSet::from(["sess-leader".to_string()]);
    let captured = capture_new_native_id(
        &deps,
        "t-leader",
        "codex",
        Some("sess-leader"),
        dir.path(),
        &noop_log(),
        Some(&exclude),
    );
    assert!(captured.ok, "list fallback capture: {captured:?}");
    assert_eq!(captured.id.as_deref(), Some(NEW_ID));
}

// ---------------------------------------------------------------------------
// §4.4 force input-box wait uses real screen recognition
// ---------------------------------------------------------------------------

#[test]
fn s4_04_force_input_box_real_recognition() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.status = None;
    let mut deps = base_deps(&home, &calls, obs.clone(), true);
    deps.hc_read = Some(Arc::new(|_t: &str| "──────────────\n❯ \n──────────────\n".to_string()));
    let ready = wait_force_input_box_ready(&deps, "t-leader", "claude");
    assert!(ready.settled, "ready prompt settles: {ready:?}");
    let mut deps2 = base_deps(&home, &calls, obs.clone(), true);
    deps2.hc_read = Some(Arc::new(|_t: &str| "some output\nstill running\n".to_string()));
    assert!(!wait_force_input_box_ready(&deps2, "t-leader", "claude").settled, "plain text is not an input box");
    let mut d3 = base_deps(&home, &calls, obs, true); d3.hc_read = Some(Arc::new(|_| "──────────────\n❯ hello\n──────────────\n".into())); assert!(wait_force_input_box_ready(&d3, "t-leader", "claude").settled);
    let mut og = obs_old(); og.state = Some("dead".into()); og.status = None;
    let mut d4 = base_deps(&home, &calls, og, true); d4.hc_read = Some(Arc::new(|_| "──────────────\n❯ \n──────────────\n".into())); assert!(!wait_force_input_box_ready(&d4, "t-leader", "claude").settled);
}

// ---------------------------------------------------------------------------
// §4.5 invalid target params exit 2 before surgery
// ---------------------------------------------------------------------------

#[test]
fn s4_05_invalid_target_params_exit2() {
    let cases: Vec<CmdOpts> = vec![
        CmdOpts {
            engine: Some("bogus-engine".to_string()),
            ..Default::default()
        },
        CmdOpts {
            model: Some("bad model!".to_string()),
            ..Default::default()
        },
        CmdOpts {
            effort: Some("boguslevel".to_string()),
            ..Default::default()
        },
        CmdOpts {
            profile: Some("bad profile!".to_string()),
            ..Default::default()
        },
    ];
    for opts in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
        write_roster(dir.path(), ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_old();
        obs.labels.clear();
        let deps = base_deps(&home, &calls, obs, true);
        let params = params_for(dir.path(), "leader", self_caller(), opts);
        let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("invalid params");
        assert_eq!(err.code, 2, "{err:?}");
        assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
        assert!(!calls_with(&calls, "codinghub.lifecycle=rotating"));
    }
}

// ---------------------------------------------------------------------------
// §4.6 subcli/external refused, position is not a seat name
// ---------------------------------------------------------------------------

#[test]
fn s4_06_subcli_external_refused_position_not_seat() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let deps = base_deps(&home, &calls, obs, true);
    for marked in [
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: true,
            is_external: false,
        },
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: true,
        },
    ] {
        let params = params_for(dir.path(), "leader", marked, CmdOpts::default());
        let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("marked caller refused");
        assert_eq!(err.code, 4, "{err:?}");
    }
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());

    let verified = codinghub_rpc_types::caller::VerifiedCaller {
        seat: None,
        position: Some("leader".to_string()),
        is_host_human: false,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::from("/tmp"),
        project_root: None,
        is_external: true,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    };
    let mapped = RotateCaller::from_verified(&verified);
    assert_eq!(mapped.role, "unknown", "position must not become the seat name");
    assert_eq!(mapped.position.as_deref(), Some("leader"));
    assert!(mapped.is_external);
    assert!(mapped.is_refused());
}

// ---------------------------------------------------------------------------
// §4.7 pi cleanup exact matching, symlink skipping
// ---------------------------------------------------------------------------

#[test]
fn s4_07_pi_cleanup_exact_and_symlink_safe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sessions = dir.path().join("sessions");
    let proj = sessions.join("proj-a");
    let sid = "sesspi123";
    // Exact session file + companion dir (to be removed).
    let stem = format!("20250101_{sid}");
    write_file(&proj.join(format!("{stem}.jsonl")), "{}\n");
    write_file(&proj.join(&stem).join("forks").join("x.txt"), "x");
    // Decoy: name merely contains the id (must survive).
    let decoy = format!("xx{sid}yy");
    write_file(&proj.join(&decoy).join("keep.txt"), "keep");
    // Header-matched session file (stem differs, header id == sid).
    write_file(
        &proj.join("otherstem.jsonl"),
        "{\"type\":\"session\",\"id\":\"sesspi123\"}\n{}\n",
    );
    write_file(&proj.join("otherstem").join("keep.txt"), "x");
    // Symlink companion (must be skipped, target intact).
    let link_target = dir.path().join("link-target");
    write_file(&link_target.join("keep.txt"), "keep");
    std::os::unix::fs::symlink(&link_target, proj.join(format!("link_{sid}"))).expect("symlink");
    // Subagent artifacts: exact parentSessionId removed, near-match kept.
    let arts = proj.join("subagent-artifacts");
    write_file(
        &arts.join("a1_meta.json"),
        "{\"parentSessionId\":\"sesspi123\"}",
    );
    write_file(&arts.join("a1_input.md"), "in");
    write_file(&arts.join("a1.jsonl"), "{}\n");
    write_file(
        &arts.join("a2_meta.json"),
        "{\"parentSessionId\":\"xsesspi123x\"}",
    );
    write_file(&arts.join("a2_input.md"), "keep");
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old(), true);
    let outcome = pi_cleanup_default(
        sid,
        &PiCleanupCtx {
            sessions_dir: Some(sessions.clone()),
            ..Default::default()
        },
        &deps,
    );
    assert!(
        outcome.errors.is_empty(),
        "cleanup errors: {:?}",
        outcome.errors
    );
    assert!(!proj.join(&stem).exists(), "exact companion dir removed");
    assert!(!proj.join("otherstem").exists(), "header-matched companion removed");
    assert!(proj.join(&decoy).join("keep.txt").exists(), "contains-only decoy kept");
    assert!(
        link_target.join("keep.txt").exists(),
        "symlink target untouched"
    );
    assert!(proj.join(format!("{stem}.jsonl")).exists(), "session file itself kept");
    assert!(!arts.join("a1_meta.json").exists(), "exact-parent artifacts removed");
    assert!(!arts.join("a1_input.md").exists());
    assert!(arts.join("a2_meta.json").exists(), "near-match parent kept");
    assert!(arts.join("a2_input.md").exists());
}

// ---------------------------------------------------------------------------
// §4.8 panel oversized response counts as failure
// ---------------------------------------------------------------------------

#[test]
fn s4_08_panel_oversize_response_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("panel.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind panel sock");
    let server = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let body = "x".repeat(70_000);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.flush();
    });
    let home = dir.path().join("home");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old(), true);
    let env = env_map(&[("AGENT_PANEL_UNIX_SOCKET", &sock_path.to_string_lossy())]);
    let outcome: PanelDeleteOutcome =
        delete_old_native_session_via_panel("claude", "sess-old-1", &deps, &env);
    let _ = server.join();
    assert!(!outcome.ok, "oversized panel response must fail: {outcome:?}");
    assert!(
        outcome
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("panel_response_too_large"),
        "{:?}",
        outcome.reason
    );
}

// ---------------------------------------------------------------------------
// §4.9/§4.10 first-sentence command, lossy transcript, git timeout,
// dynamic engines loading
// ---------------------------------------------------------------------------

#[test]
fn s4_09_first_sentence_uses_codinghub_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = codinghub_lifecycle::rotate::handoff::build_first_sentence(
        "leader",
        dir.path(),
        "sess-old",
        false,
        None,
        &codinghub_lifecycle::rotate::handoff::FirstSentenceOpts::default(),
    )
    .expect("render first sentence");
    assert!(text.contains("codinghub rotate leader --complete"), "{text}");
    assert!(!text.contains("rotate.mjs"), "{text}");
    assert!(!text.contains("node "), "{text}");
}

#[test]
fn s4_10_lossy_transcript_git_timeout_dynamic_engines() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().expect("tempdir");
    // Lossy transcript: invalid bytes become replacement chars,
    // valid turns still clean through.
    let transcript = dir.path().join("transcript.jsonl");
    {
        let mut f = std::fs::File::create(&transcript).expect("create");
        f.write_all(b"{\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"hello lossy world\"}\n")
            .expect("write line");
        f.write_all(b"\xff\xfe not utf8 at all\n").expect("write bad bytes");
    }
    let cleaned = codinghub_lifecycle::rotate::handoff::clean_transcript_to_markdown(
        "agy",
        &transcript,
        &codinghub_lifecycle::rotate::handoff::CleanTranscriptOpts::default(),
    )
    .expect("lossy transcript still cleans");
    assert!(cleaned.contains("hello lossy world"), "{cleaned}");

    // Git timeout: a 1ns budget must time out instead of hanging.
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo dir");
    let timed_out = codinghub_lifecycle::rotate::handoff::git_run_with_timeout(
        &repo,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        std::time::Duration::from_nanos(1),
    );
    assert!(timed_out.is_none(), "git must respect the timeout budget");

    // Dynamic engines: explicit runtime override loads, and the
    // rotate catalog resolves through the dynamic loader.
    let engines_file = dir.path().join("engines.json");
    write_file(&engines_file, "{\"engines\":{\"myengine\":{\"seat\":true}}}");
    let (raw, _path) = codinghub_engines::load_raw_engines_json(Some(&engines_file), None, None)
        .expect("dynamic engines load");
    assert!(raw.pointer("/engines/myengine/seat") == Some(&Value::Bool(true)));
    assert!(
        codinghub_lifecycle::rotate::bundled_engines().contains_key("claude"),
        "bundled catalog via dynamic loader"
    );
}
