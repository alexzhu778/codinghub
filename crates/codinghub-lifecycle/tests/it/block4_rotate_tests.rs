//! Stage 185 M2 block-4 integration tests: `rotate.mjs` port failure
//! safety at every step (prepare permission/state gates, exec QC
//! reject keeps lock+pending+old process untouched, pre-stop
//! failures clear the lock, complete computes cleanup gates before
//! unlocking, cancel permission split), redaction of archived
//! handoff documents through the unified subcli redactor, archive
//! search ordering/limits, run-session script command rewriting,
//! the full exec-surgery happy path against fakes, and the RPC
//! fail-closed caller gates (`None` -> exit 4, subcli -> exit 2).
//! Everything writes only into `tempfile` isolation dirs (tempfile
//! honours `$TMPDIR`); terminal observations, `/proc`, signals and
//! mail delivery are fakes — no real process, terminal or host
//! config is touched.

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_cancel, cmd_complete, cmd_exec, cmd_force, cmd_prepare,
    resolve_rotate_context,
};
use codinghub_lifecycle::rotate::search::search_archive;
use codinghub_lifecycle::rotate::surgery::{
    get_session_arg_spec, rewrite_run_session_script, strip_session_args,
};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, RotateCaller, RotateDeps,
    RotateTermObs, StorageInfo, StopOutcome,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{LifecycleService, MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{RotateActionParams, RotateSearchParams};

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
struct StubMailSender {
    kicks: Arc<Mutex<Vec<String>>>,
}

impl MailSender for StubMailSender {
    fn send_mail(&self, _req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        Ok(OutboundMailResult {
            mail_id: "mail-test".to_string(),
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

struct StubSeatStateSource;

impl codinghub_lifecycle::SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &std::path::Path,
    ) -> Result<Vec<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(
        &self,
        _project_root: &std::path::Path,
        _role: &str,
    ) -> Result<Option<serde_json::Value>, codinghub_rpc_types::CoreRpcError> {
        Ok(None)
    }
}

fn stub_gateways() -> (Arc<dyn TerminalIo>, Arc<dyn MailSender>) {
    (
        Arc::new(StubTerminalIo),
        Arc::new(StubMailSender::default()),
    )
}
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

fn verified_caller(seat: Option<&str>, position: Option<&str>, is_subcli: bool) -> VerifiedCaller {
    VerifiedCaller {
        seat: seat.map(str::to_string),
        position: position.map(str::to_string),
        is_host_human: seat.is_none() && position.is_none(),
        is_subcli,
        subcli_job: if is_subcli {
            Some("job-x".to_string())
        } else {
            None
        },
        subcli_name: None,
        hc_term: if seat.is_some() {
            Some("t1".to_string())
        } else {
            None
        },
        cwd: PathBuf::from("/tmp/ch185-caller-cwd"),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

fn human_caller() -> VerifiedCaller {
    verified_caller(None, None, false)
}

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

fn advancing_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(1_700_000_000_000));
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

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let (terminal_io, mail_sender) = stub_gateways();
    let mut deps = RotateDeps::new(terminal_io, mail_sender);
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

fn params_for(
    root: &Path,
    role: &str,
    caller: RotateCaller,
    opts: CmdOpts,
) -> CmdParams {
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

fn calls_with(calls: &CallLog, needle: &str) -> bool {
    calls
        .lock()
        .expect("calls")
        .iter()
        .any(|c| c.contains(needle))
}

#[test]
fn rpc_caller_gate_fail_closed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (terminal_io, mail_sender) = stub_gateways();
    let service = LifecycleService::new(
        dir.path().to_path_buf(),
        dir.path().join("rotate-settings.json"),
        terminal_io,
        mail_sender,
        Arc::new(StubSeatStateSource),
    );
    let params = RotateActionParams {
        role: Some("leader".to_string()),
        ..Default::default()
    };
    let err = service
        .rotate_prepare(None, &params)
        .expect_err("missing caller must fail closed");
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    assert_eq!(err.exit_code, 4);

    let sub = verified_caller(Some("leader"), Some("leader"), true);
    let err2 = service
        .rotate_prepare(Some(&sub), &params)
        .expect_err("subcli caller must be refused");
    assert_eq!(err2.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err2.exit_code, 2);

    // The raw dispatcher honours the same gate before routing.
    let err3 = service
        .dispatch_json(
            "rotate.search",
            None,
            json!({ "role": "leader", "query": "x" }),
        )
        .expect_err("dispatcher missing caller");
    assert_eq!(err3.exit_code, 4);
    let err4 = service
        .dispatch_json(
            "rotate.exec",
            Some(&sub),
            json!({ "role": "leader" }),
        )
        .expect_err("dispatcher subcli caller");
    assert_eq!(err4.exit_code, 2);
}

#[test]
fn prepare_happy_path_writes_lock_and_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let deps = base_deps(&home, &calls, obs);
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let outcome = cmd_prepare(&params, &deps, &noop_log()).expect("prepare succeeds");
    assert_eq!(outcome.exit_code, 0);
    let lock = rotate_lock::read_rotate_lock(dir.path(), "leader").expect("lock written");
    assert_eq!(lock.get("phase").and_then(Value::as_str), Some("preparing"));
    assert_eq!(lock.get("mode").and_then(Value::as_str), Some("auto"));
    assert!(calls_with(&calls, "hc:label t-leader codinghub.lifecycle=rotating"));
}

#[test]
fn prepare_permission_denied_leaves_no_lock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let deps = base_deps(&home, &calls, obs);
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "supervisor".to_string(),
            in_hc: true,
            position: Some("supervisor".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("foreign prepare denied");
    assert_eq!(err.code, 4);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
}

#[test]
fn unauthorized_invalid_engine_never_clears_target_lock_or_label() {
    // Regression (M2 audit): authorization (`can_intervene`) must run
    // before `precheck_profile_exists` / `validate_cmd_opts` in
    // cmd_prepare/cmd_exec/cmd_force. A foreign seat armed with an
    // invalid `--engine` must get exit 4 and must never trigger the
    // validate path's `clear_lock_and_label` against the target seat.
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    // obs_old carries the `codinghub.lifecycle=rotating` label.
    let deps = base_deps(&home, &calls, obs_old());
    write_lock(
        dir.path(),
        "leader",
        json!({ "phase": "preparing", "pid": std::process::id(), "mode": "auto" }),
    );
    let lock_file = codinghub_lifecycle::rotate::handoff::get_handoff_dir(dir.path(), "leader")
        .expect("handoff dir")
        .join(codinghub_lifecycle::rotate::ROTATE_LOCK_FILENAME);
    let lock_before = std::fs::read(&lock_file).expect("target rotate lock exists");
    let foreign = RotateCaller {
        role: "supervisor".to_string(),
        in_hc: true,
        position: Some("supervisor".to_string()),
        is_subcli: false,
        is_external: false,
    };
    let invalid_opts = || CmdOpts {
        engine: Some("invalid_eng".to_string()),
        ..Default::default()
    };

    let params = params_for(dir.path(), "leader", foreign.clone(), invalid_opts());
    let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("foreign prepare denied");
    assert_eq!(err.code, 4, "prepare must fail closed on permission: {err:?}");
    assert_eq!(
        std::fs::read(&lock_file).expect("lock after prepare"),
        lock_before,
        "unauthorized prepare must not clear the target lock"
    );

    let params = params_for(dir.path(), "leader", foreign.clone(), invalid_opts());
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("foreign exec denied");
    assert_eq!(err.code, 4, "exec must fail closed on permission: {err:?}");
    assert_eq!(
        std::fs::read(&lock_file).expect("lock after exec"),
        lock_before,
        "unauthorized exec must not clear the target lock"
    );

    let params = params_for(dir.path(), "leader", foreign, invalid_opts());
    let err = cmd_force(&params, &deps, &noop_log()).expect_err("foreign force denied");
    assert_eq!(err.code, 4, "force must fail closed on permission: {err:?}");
    assert_eq!(
        std::fs::read(&lock_file).expect("lock after force"),
        lock_before,
        "unauthorized force must not clear the target lock"
    );

    // Lifecycle label untouched: no `hc label` call at all (the clear
    // path would issue `hc:label t-leader codinghub.lifecycle=`).
    assert!(
        !calls_with(&calls, "hc:label"),
        "unauthorized calls must not touch the lifecycle label: {:?}",
        calls.lock().expect("calls")
    );
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_some());
}

#[test]
fn prepare_without_hc_backend_fails_closed_and_clears_lock() {
    // No hc runner injected: the lifecycle label write must fail, the
    // freshly written lock must be deleted again, and no label may be
    // reported as set. Engine `agy` skips the implicit-profile gate so
    // the label failure is the step under test.
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let roster_agy = ROSTER_TWO.replace("| leader | leader | claude |", "| leader | leader | agy |");
    write_roster(dir.path(), &roster_agy);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let mut deps = base_deps(&home, &calls, obs);
    deps.hc = None;
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("label write must fail");
    assert_eq!(err.code, 7);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
}

#[test]
fn exec_qc_reject_keeps_lock_pending_and_processes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old());
    write_lock(
        dir.path(),
        "leader",
        json!({ "phase": "preparing", "pid": std::process::id(), "mode": "auto" }),
    );
    let self_caller = RotateCaller {
        role: "leader".to_string(),
        in_hc: true,
        position: Some("leader".to_string()),
        is_subcli: false,
        is_external: false,
    };

    // Missing pending file: QC reject (exit 6), nothing touched.
    let params = params_for(dir.path(), "leader", self_caller.clone(), CmdOpts::default());
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("qc reject without pending");
    assert_eq!(err.code, 6);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_some());
    assert!(!calls_with(&calls, "hc:send"));

    // Junk pending file: still QC reject, bytes untouched.
    let pending = pending_path(dir.path(), "leader");
    write_file(&pending, "garbage\n");
    let params = params_for(dir.path(), "leader", self_caller, CmdOpts::default());
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("qc reject with junk pending");
    assert_eq!(err.code, 6);
    assert_eq!(std::fs::read_to_string(&pending).expect("pending read"), "garbage\n");
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_some());
    assert!(!calls_with(&calls, "hc:send"));
    assert!(!calls_with(&calls, "interrupt"));
}

#[test]
fn exec_not_rotating_clears_lock_and_label() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut obs = obs_old();
    obs.labels.clear();
    let deps = base_deps(&home, &calls, obs);
    write_lock(
        dir.path(),
        "leader",
        json!({ "phase": "preparing", "pid": std::process::id(), "mode": "auto" }),
    );
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let err = cmd_exec(&params, &deps, &noop_log()).expect_err("not rotating");
    assert_eq!(err.code, 5);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
    assert!(calls_with(&calls, "hc:label t-leader codinghub.lifecycle="));
}

#[test]
fn exec_surgery_happy_path_finalizes_and_redacts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(root, ROSTER_TWO);

    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let seq = Arc::new(AtomicUsize::new(0));
    let old = obs_old();
    let new = obs_new();
    let mut deps = base_deps(&home, &calls, old.clone());
    deps.hc_get = Some(Arc::new(move |_term: &str| {
        let n = seq.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            old.clone()
        } else {
            new.clone()
        }
    }));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let stop_counter = Arc::clone(&stop_calls);
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_counter.fetch_add(1, Ordering::SeqCst);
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
    deps.lookup_native_id = Some(Arc::new(|_engine: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
        NativeIdLookupOutcome {
            native_id: Some(NEW_ID.to_string()),
            how: Some("fake-lookup".to_string()),
        }
    }));
    deps.deliver_system_now = Some(Arc::new(
        |_root: &Path, _role: &str, _text: &str, _opts, _deps| DeliverOutcome {
            ok: true,
            id: Some("m-first".to_string()),
            ..Default::default()
        },
    ));

    write_lock(
        root,
        "leader",
        json!({
            "phase": "preparing",
            "pid": std::process::id(),
            "mode": "auto",
            "oldNativeId": "sess-leader",
            "hcTerm": "t-leader",
            "engine": "claude",
            "startedAt": 1_700_000_000_000_i64,
        }),
    );
    let pending = pending_path(root, "leader");
    write_file(
        &pending,
        &format!("{VALID_PENDING}\n凭据备忘：{SECRET_TOKEN}\n"),
    );

    let params = params_for(
        root,
        "leader",
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts {
            inline: true,
            ..Default::default()
        },
    );
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("exec surgery succeeds");
    assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

    // Finalized lock points at the new session; pending draft consumed.
    let lock = rotate_lock::read_rotate_lock(root, "leader").expect("finalized lock");
    assert_eq!(lock.get("phase").and_then(Value::as_str), Some("awaiting_new"));
    assert_eq!(lock.get("newNativeId").and_then(Value::as_str), Some(NEW_ID));
    assert!(!pending.exists(), "pending deleted only after capture");

    // Roster rewritten to the new native id.
    let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
    assert!(roster_text.contains(NEW_ID), "roster contains new id");

    // Archived documents exist and never carry the raw secret.
    let handoff_dir = codinghub_lifecycle::rotate::handoff::get_handoff_dir(root, "leader")
        .expect("handoff dir");
    let latest = std::fs::read_to_string(handoff_dir.join("LATEST.md")).expect("LATEST.md");
    assert!(!latest.contains(SECRET_TOKEN), "LATEST must be redacted");
    assert!(latest.contains("[密钥已删除]"), "LATEST carries redaction marker");
    let archive_dir = handoff_dir.join("archive");
    let mut any_snapshot = false;
    for entry in std::fs::read_dir(&archive_dir).expect("archive dir").flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with("-handoff.md") {
            any_snapshot = true;
            let text = std::fs::read_to_string(entry.path()).expect("snapshot");
            assert!(!text.contains(SECRET_TOKEN), "snapshot must be redacted");
        }
    }
    assert!(any_snapshot, "handoff snapshot archived");
}

#[test]
fn force_bad_profile_fails_before_touching_old_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let stop_counter = Arc::clone(&stop_calls);
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_counter.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            ..Default::default()
        }
    }));
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller::human(),
        CmdOpts {
            profile: Some("no-such-profile-xyz".to_string()),
            ..Default::default()
        },
    );
    let err = cmd_force(&params, &deps, &noop_log()).expect_err("bad profile rejected");
    assert_eq!(err.code, 2);
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
    assert!(!calls_with(&calls, "hc:send"));
}

#[test]
fn cancel_clears_everything_and_permission_split() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let deps = base_deps(&home, &calls, obs_old());
    write_lock(
        dir.path(),
        "leader",
        json!({ "phase": "switching", "pid": 987_651, "mode": "auto" }),
    );
    let pending = pending_path(dir.path(), "leader");
    write_file(&pending, VALID_PENDING);

    // Foreign seat (supervisor) may not cancel leader in M mode while
    // merely rotating (not blocked) — lock and pending survive.
    let denied = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "supervisor".to_string(),
            in_hc: true,
            position: Some("supervisor".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let err = cmd_cancel(&denied, &deps, &noop_log()).expect_err("cancel denied");
    assert_eq!(err.code, 4);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_some());
    assert!(pending.exists());

    // Host human cancels: lock + pending gone, keep released.
    let allowed = params_for(dir.path(), "leader", RotateCaller::human(), CmdOpts::default());
    let outcome = cmd_cancel(&allowed, &deps, &noop_log()).expect("human cancel succeeds");
    assert_eq!(outcome.exit_code, 0);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
    assert!(!pending.exists());
    assert!(calls_with(&calls, "hc:keep t-leader --off"));
}

#[test]
fn complete_unlocks_but_skips_deletion_when_gates_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    write_roster(dir.path(), ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let deleted = Arc::new(AtomicUsize::new(0));
    let delete_counter = Arc::clone(&deleted);
    deps.delete_old_session = Some(Arc::new(move |_engine: &str, _id: &str| {
        delete_counter.fetch_add(1, Ordering::SeqCst);
        codinghub_lifecycle::rotate::PanelDeleteOutcome {
            ok: true,
            reason: None,
            response: None,
        }
    }));
    write_lock(
        dir.path(),
        "leader",
        json!({
            "phase": "awaiting_new",
            "pid": std::process::id(),
            "mode": "auto",
            "oldNativeId": "sess-leader",
            "newNativeId": NEW_ID,
            "engine": "claude",
        }),
    );
    let params = params_for(
        dir.path(),
        "leader",
        RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        },
        CmdOpts::default(),
    );
    let outcome = cmd_complete(&params, &deps, &noop_log()).expect("complete unlocks");
    assert_eq!(outcome.exit_code, 0);
    assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none());
    assert!(calls_with(&calls, "hc:label t-leader codinghub.lifecycle="));
    // No LATEST snapshot on disk => gate 5 fails => old session kept.
    assert_eq!(deleted.load(Ordering::SeqCst), 0);
}

#[test]
fn search_archive_ordering_and_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let archive = root
        .join("work/handoffs/leader/archive");
    write_file(
        &archive.join("INDEX.md"),
        "| 2026-01-01-a | claude | abc | needle in index |\n",
    );
    write_file(
        &archive.join("2026-01-01-old-handoff.md"),
        "first line\nNEEDLE upper\nthird needle line\n",
    );
    write_file(
        &archive.join("2026-01-02-new-handoff.md"),
        "alpha\nbeta needle newest file\n",
    );

    let result = search_archive(root, "leader", "needle", 20);
    let hits = &result.hits;
    assert_eq!(hits.len(), 4);
    // INDEX first, then archive files newest-first, lines bottom-up.
    assert_eq!(hits[0].file, "INDEX.md");
    assert_eq!(hits[1].file, "2026-01-02-new-handoff.md");
    assert_eq!(hits[2].file, "2026-01-01-old-handoff.md");
    assert_eq!(hits[2].line, 3);
    assert_eq!(hits[3].line, 2);
    assert!(hits[1].snippet.contains("needle"));

    let limited = search_archive(root, "leader", "needle", 2);
    assert_eq!(limited.hits.len(), 2);
    assert_eq!(limited.limit, Some(2));
}

#[test]
fn run_session_script_rewriting_and_arg_stripping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("run-session.sh");
    write_file(
        &script,
        "#!/bin/sh\nexec claude --resume sess-old-id --model old-model\n",
    );
    let outcome = rewrite_run_session_script(
        "claude",
        &script,
        Some("sess-new-id"),
        &["--model".to_string(), "new-model".to_string()],
        false,
        None,
    );
    assert!(outcome.ok, "rewrite ok: {:?}", outcome.reason);
    let text = std::fs::read_to_string(&script).expect("script read");
    assert!(text.contains("sess-new-id"));
    assert!(!text.contains("sess-old-id"));
    assert!(text.contains("new-model") && !text.contains("old-model"));

    // Pure arg algebra: claude's session flag is `--resume`.
    let spec = get_session_arg_spec("claude").expect("claude session arg spec");
    assert_eq!(spec.kind, "flag");
    let stripped = strip_session_args(
        "claude",
        &[
            "claude".to_string(),
            "--resume".to_string(),
            "sess-old".to_string(),
            "--foo".to_string(),
        ],
    );
    assert!(!stripped.iter().any(|a| a == "--resume" || a == "sess-old"));
    assert!(stripped.iter().any(|a| a == "--foo"));
}

#[test]
fn redact_reexports_unified_module() {
    let text = format!("key {SECRET_TOKEN} end");
    let redacted = codinghub_lifecycle::rotate::redact_secrets_js(&text);
    assert!(!redacted.contains(SECRET_TOKEN));
    assert!(redacted.contains("[密钥已删除]"));
    // The rotate-local clean path goes through the same module.
    let (terminal_io, mail_sender) = stub_gateways();
    let via_deps = RotateDeps::new(terminal_io, mail_sender);
    let again = via_deps.redact_with(&text).expect("redact_with");
    assert_eq!(again, redacted);
}

#[test]
fn trigger_and_active_and_capabilities_rpc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    write_roster(root, ROSTER_TWO);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(&home, &calls, obs_old());
    let leader_obs = obs_old();
    deps.hc_get = Some(Arc::new(move |term: &str| {
        if term == "t-leader" {
            leader_obs.clone()
        } else {
            RotateTermObs::default()
        }
    }));
    let snapshot = root.join("capabilities-snapshot.json");
    write_file(
        &snapshot,
        "{\"updatedAt\": 12345, \"agents\": [{\"id\": \"claude\"}]}",
    );
    deps.capabilities_snapshot_path = Some(snapshot);
    let (terminal_io, mail_sender) = stub_gateways();
    let service = LifecycleService::new(
        root.to_path_buf(),
        root.join("rotate-settings.json"),
        terminal_io,
        mail_sender,
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(root.join("registry.json"))
    .with_rotate_deps(deps);
    let human = human_caller();

    // Capabilities fall back to the snapshot file.
    let caps = service
        .rotate_capabilities(Some(&human))
        .expect("capabilities");
    assert_eq!(caps.ok, Some(true));
    assert_eq!(caps.agents.len(), 1);

    // Active lists the rotating leader.
    write_lock(
        root,
        "leader",
        json!({
            "phase": "switching",
            "pid": std::process::id(),
            "mode": "auto",
            "engine": "claude",
            "startedAt": 1_700_000_000_000_i64,
        }),
    );
    let active = service
        .rotate_active(Some(&human), &RotateActionParams::default())
        .expect("active");
    assert_eq!(active.active.len(), 1);
    assert_eq!(
        active.active[0].role.clone().flatten().as_deref(),
        Some("leader")
    );

    // Trigger with mode=cancel routes to cmdCancel and clears the lock.
    let trigger_params = codinghub_rpc_types::RotateTriggerParams {
        role: Some("leader".to_string()),
        mode: Some("cancel".to_string()),
        ..Default::default()
    };
    let result = service
        .rotate_trigger(Some(&human), &trigger_params)
        .expect("trigger cancel");
    assert_eq!(result.get("ok").and_then(Value::as_bool), Some(true));
    assert!(rotate_lock::read_rotate_lock(root, "leader").is_none());

    // Search rides the same gate + dispatcher.
    let search_params = RotateSearchParams {
        role: Some("leader".to_string()),
        query: Some(Some("nothing-here".to_string())),
        ..Default::default()
    };
    let found = service
        .rotate_search(Some(&human), &search_params)
        .expect("search");
    assert!(found.hits.is_empty());
}
