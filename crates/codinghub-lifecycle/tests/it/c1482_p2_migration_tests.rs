//! C1482 §6 非邮局 P2 断会话合并补测（P2-L1～P2-L8，共 8 条）。
//!
//! 每条对应 scratch/test-migration.md §6.1 一节「还缺」子段的真实行为
//! 断言；已由既有 block 测试覆盖的子段按 §6「不重补」注记不在此重写。
//! 全部状态只写 tempfile 隔离目录；终端/时钟/信号/邮件均为假件，无真
//! 进程、真终端或宿主机配置被触碰（L8 的真 bash 子进程只执行本测试
//! 生成的环境前缀 + 临时目录下的 dump 脚本）。

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_adopt, cmd_cancel, cmd_complete, cmd_exec, cmd_force, cmd_prepare,
    require_writing_instruction, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::surgery::{
    BuildRelaunchParams, ExecSurgeryParams, InstanceScript, build_relaunch_command,
    capture_new_native_id, exec_surgery,
    get_engine_spec, get_rotate_spec,
    get_session_arg_spec, is_target_engine_running, rebuild_agy_launch_command,
    rewrite_run_session_script, strip_session_args, wait_engine_foreground,
};
use codinghub_lifecycle::rotate::{
    DeliverOutcome, HcResult, LogFn, NativeIdLookupOutcome, PanelDeleteOutcome, PasteOutcome,
    RollbackOutcome, RotateCaller, RotateDeps, RotateTermObs, RollbackReq, StorageInfo,
    StopOutcome,
};
use codinghub_lifecycle::revive::{
    HealContext, ReviveMemberObs, RuntimeOverride, apply_host_account_environment,
    heal_member, rebuild_agy_launch_command as revive_rebuild_agy_launch_command,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    TerminalObservation, WatchdogDeps, WatchdogTickContext, describe_health_probe_line,
    match_half_dead_screen_default, read_health_probe_events, resolve_effective_state_for_watchdog,
    send_typed_with_context, sha1_hex, watchdog_tick, ResolveEffectiveParams, ReapedJob,
    SendTypedContext, WatchdogLedger,
};
use codinghub_lifecycle::{LifecycleService, MailSender, SeatStateSource, TerminalIo};
use codinghub_project::roster::RosterMember;
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{CoreRpcError, ReviveParams};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

type CallLog = Arc<Mutex<Vec<String>>>;

const SECRET_TOKEN: &str = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAA";
const NEW_ID: &str = "sess-new-9999";
const T0: i64 = 1_767_243_600_000;

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";
const ROSTER_PI_LEADER: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | pi | t-leader | sess-leader | — | — | local | 在岗 | |\n";
const ROSTER_AGY_LEADER: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | agy | t-leader | sess-agy1 | — | — | local | 在岗 | |\n";
const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

// ---------------------------------------------------------------------------
// Fakes & fixture helpers
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct FakeTermIo {
    calls: CallLog,
    snapshots: Arc<Mutex<Vec<TerminalSnapshot>>>,
    screens: Arc<Mutex<HashMap<String, String>>>,
    starts: Arc<Mutex<Vec<String>>>,
}

impl FakeTermIo {
    fn with_snapshots(snaps: Vec<TerminalSnapshot>) -> Self {
        Self {
            snapshots: Arc::new(Mutex::new(snaps)),
            ..Default::default()
        }
    }
    fn log(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }
    fn count(&self, needle: &str) -> usize {
        self.log().iter().filter(|c| c.contains(needle)).count()
    }
    fn clear(&self) {
        self.calls.lock().expect("calls").clear();
    }
    fn set_screens(&self, pairs: &[(&str, &str)]) {
        let mut m = self.screens.lock().expect("screens");
        for (k, v) in pairs {
            m.insert(k.to_string(), v.to_string());
        }
    }
}

impl TerminalIo for FakeTermIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        self.calls.lock().expect("calls").push("list".to_string());
        Ok(self.snapshots.lock().expect("snaps").clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("get:{term}"));
        Ok(self
            .snapshots
            .lock()
            .expect("snaps")
            .iter()
            .find(|s| {
                s.hc_term == term
                    || s.address.as_deref() == Some(term)
                    || s.name.as_deref() == Some(term)
                    || s.role == term
            })
            .cloned())
    }
    fn read_terminal(&self, term: &str) -> Result<String, CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("read:{term}"));
        match self.screens.lock().expect("screens").get(term) {
            Some(t) => Ok(t.clone()),
            None => Err(CoreRpcError::internal("no screen".to_string())),
        }
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("write:{term}:{text}"));
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.calls.lock().expect("calls").push(format!("keys:{term}:{key}")); Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.starts
            .lock()
            .expect("starts")
            .push(format!("start:{}:{}", req.role, req.engine.clone().unwrap_or_default()));
        let started = TerminalSnapshot {
            role: req.role.clone(),
            name: Some(req.role.clone()),
            hc_term: req.role.clone(),
            address: Some("a-new".to_string()),
            engine: req.engine.clone().unwrap_or_default(),
            native_id: None,
            live: true,
            state: Some("idle".to_string()),
            status_app: None,
            fg_pid: Some(556),
            pid: Some(556),
            argv: Vec::new(),
            fg_argv: Vec::new(),
            cwd: req.cwd.clone(),
            labels: req.labels.clone(),
            env: BTreeMap::new(),
        };
        Ok(TerminalStartOutcome {
            terminal: Some(started),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("stop:{term}"));
        Ok(())
    }
}

#[derive(Default, Clone)]
struct FakeMail {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: Arc<Mutex<Vec<String>>>,
}

impl MailSender for FakeMail {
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
struct FakeSeatSource {
    records: Arc<Mutex<Vec<Value>>>,
}

impl FakeSeatSource {
    fn with_records(records: Vec<Value>) -> Self {
        Self {
            records: Arc::new(Mutex::new(records)),
        }
    }
}

impl SeatStateSource for FakeSeatSource {
    fn list_seat_states(&self, _project_root: &Path) -> Result<Vec<Value>, CoreRpcError> {
        Ok(self.records.lock().expect("records").clone())
    }
    fn get_seat_state(
        &self,
        _project_root: &Path,
        role: &str,
    ) -> Result<Option<Value>, CoreRpcError> {
        let g = self.records.lock().expect("records");
        Ok(g.iter()
            .find(|r| {
                r.get("seat").and_then(Value::as_str) == Some(role)
                    || r.get("terminal").and_then(Value::as_str) == Some(role)
                    || r.get("role").and_then(Value::as_str) == Some(role)
                    || r.get("name").and_then(Value::as_str) == Some(role)
                    || r.get("address").and_then(Value::as_str) == Some(role)
            })
            .cloned())
    }
}

fn stub_gateways() -> (Arc<dyn TerminalIo>, Arc<dyn MailSender>, FakeMail) {
    let mail = FakeMail::default();
    (
        Arc::new(FakeTermIo::default()),
        Arc::new(mail.clone()),
        mail,
    )
}

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn test_env(home: &Path) -> HashMap<String, String> {
    env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
    ])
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

fn collect_log() -> (LogFn, Arc<Mutex<Vec<String>>>) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    (
        Arc::new(move |name: &str, detail: &str| {
            sink.lock()
                .expect("logs")
                .push(format!("{name}: {detail}"));
        }),
        lines,
    )
}

fn advancing_clock(step: i64) -> Arc<dyn Fn() -> i64 + Send + Sync> {
    let base = Arc::new(AtomicI64::new(1_700_000_000_000));
    Arc::new(move || base.fetch_add(step, Ordering::SeqCst))
}

fn verified_caller(seat: Option<&str>, position: Option<&str>) -> VerifiedCaller {
    VerifiedCaller {
        seat: seat.map(str::to_string),
        position: position.map(str::to_string),
        is_host_human: seat.is_none() && position.is_none(),
        is_subcli: false,
        subcli_job: None,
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

fn self_caller(role: &str) -> RotateCaller {
    RotateCaller {
        role: role.to_string(),
        in_hc: true,
        position: Some(role.to_string()),
        is_subcli: false,
        is_external: false,
    }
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
    calls
        .lock()
        .expect("calls")
        .iter()
        .any(|c| c.contains(needle))
}

fn snap(
    role: &str,
    hc_term: &str,
    engine: &str,
    live: bool,
    state: Option<&str>,
    fg_argv: &[&str],
) -> TerminalSnapshot {
    TerminalSnapshot {
        role: role.to_string(),
        name: Some(hc_term.to_string()),
        hc_term: hc_term.to_string(),
        address: Some(format!("addr-{hc_term}")),
        engine: engine.to_string(),
        native_id: None,
        live,
        state: state.map(str::to_string),
        status_app: None,
        fg_pid: Some(424242),
        pid: Some(424242),
        argv: fg_argv.iter().map(|s| s.to_string()).collect(),
        fg_argv: fg_argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        labels: BTreeMap::new(),
        env: BTreeMap::new(),
    }
}

fn set_mtime_ms(path: &Path, ms: i64) {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) * 1_000_000) as u32;
    let when = std::time::UNIX_EPOCH + std::time::Duration::new(secs as u64, nanos);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for mtime");
    f.set_modified(when).expect("set_modified");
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

fn obs_idle(engine: &str, app: &str, fg: &str) -> RotateTermObs {
    let _ = engine;
    RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        status: Some(json!({ "state": "idle", "app": app })),
        labels: BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]),
        pid: Some(987_654),
        fg_pid: Some(987_655),
        fg_argv: fg.to_string(),
        argv: String::new(),
        cwd: Some("/tmp/ch185-fake-cwd".to_string()),
        ..Default::default()
    }
}

fn base_deps(home: &Path, calls: &CallLog, obs: RotateTermObs) -> RotateDeps {
    let calls_hc = Arc::clone(calls);
    let (terminal_io, mail_sender, _) = stub_gateways();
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
    deps.now_fn = Some(advancing_clock(3));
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

/// Full fake deps for `exec_surgery` happy/failure scenarios, with an
/// event recorder proving deliver-vs-lookup ordering.
fn surgery_case_deps(
    home: &Path,
    calls: &CallLog,
    old_obs: RotateTermObs,
    events: Arc<Mutex<Vec<String>>>,
) -> RotateDeps {
    let mut deps = base_deps(home, calls, old_obs);
    let ev = Arc::clone(&events);
    deps.lookup_native_id = Some(Arc::new(
        move |_e: &str, _ctx: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            ev.lock().expect("events").push("lookup".to_string());
            NativeIdLookupOutcome {
                native_id: Some(NEW_ID.to_string()),
                how: Some("fake-lookup".to_string()),
            }
        },
    ));
    let ev2 = Arc::clone(&events);
    deps.deliver_system_now = Some(Arc::new(
        move |_root: &Path, _role: &str, _text: &str, _opts, _deps| {
            ev2.lock().expect("events").push("deliver".to_string());
            DeliverOutcome {
                ok: true,
                id: Some("m-first".to_string()),
                ..Default::default()
            }
        },
    ));
    deps.list_engine_session_ids = Some(Arc::new(|_e: &str, _ctx| {
        vec!["sess-leader".to_string()]
    }));
    deps.measure_session_storage = Some(Arc::new(|_e: &str, _ctx| StorageInfo::default()));
    deps.resolve_transcript_path = Some(Arc::new(|_e: &str, _id: &str, _ctx| None));
    deps
}

fn exec_lock_json(engine: &str, old_id: &str) -> Value {
    json!({
        "phase": "preparing",
        "pid": std::process::id(),
        "mode": "auto",
        "oldNativeId": old_id,
        "hcTerm": "t-leader",
        "engine": engine,
        "startedAt": 1_700_000_000_000_i64,
    })
}

/// Runs one direct `exec_surgery` case in a fresh temp project.
/// `hc_get` sequence and extra deps hooks are installed by `configure`.
#[allow(clippy::type_complexity)]
fn run_surgery_case<F>(
    roster: &str,
    engine: &str,
    old_id: &str,
    configure: F,
) -> (
    tempfile::TempDir,
    codinghub_lifecycle::rotate::surgery::ExecSurgeryOutcome,
    CallLog,
    Arc<Mutex<Vec<String>>>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
)
where
    F: FnOnce(&mut RotateDeps, &CallLog, Arc<AtomicUsize>, Arc<AtomicUsize>),
{
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    write_roster(&root, roster);
    let (roster_parsed, member) =
        resolve_rotate_context(&root, "leader").expect("context");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let rollback_calls = Arc::new(AtomicUsize::new(0));
    let mut deps = surgery_case_deps(&home, &calls, obs_old(), Arc::clone(&events));
    let stop_c = Arc::clone(&stop_calls);
    deps.stop_engine = Some(Arc::new(move |_term: &str, _fg_pid: Option<i64>| {
        stop_c.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            new_pid: Some(987_655),
            ..Default::default()
        }
    }));
    configure(&mut deps, &calls, Arc::clone(&stop_calls), Arc::clone(&rollback_calls));
    write_file(&pending_path(&root, "leader"), VALID_PENDING);
    let (log, _lines) = collect_log();
    let outcome = exec_surgery(
        &ExecSurgeryParams {
            root: root.clone(),
            member: member.clone(),
            lock: exec_lock_json(engine, old_id),
            hard_fallback: false,
            full_access: true,
            target: None,
            mode: Some("M".to_string()),
            roster: Some(roster_parsed),
            resolved_profile: None,
            detached_worker: false,
        },
        &deps,
        &log,
    );
    (dir, outcome, calls, events, stop_calls, rollback_calls)
}

fn relaunch_params(
    engine: &str,
    launch: Option<&str>,
    cross: bool,
    explicit: bool,
    fg: &str,
    labels: BTreeMap<String, String>,
) -> BuildRelaunchParams {
    BuildRelaunchParams {
        engine: engine.to_string(),
        launch_engine: launch.map(str::to_string),
        cross_engine: cross,
        explicit_agent_choice: explicit,
        fg_argv: fg.to_string(),
        labels,
        host_home: Some(PathBuf::from("/fake/host-home")),
        agy_default_home: Some(Some(PathBuf::from("/fake/agy-pointer"))),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// P2-L1 rotate/revive/watchdog 值校验与服务链（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l1_rotate_prepare_values_profile_revive_watchdog_chain() {
    // 动态引擎清单（--help 同源）：omp/opencode 可选，zcode/kimi 不在席位名单（D-141）。
    let choices = codinghub_lifecycle::rotate::cli_engine_choices();
    for e in ["omp", "opencode", "claude", "codex", "agy", "pi"] {
        assert!(choices.iter().any(|c| c == e), "choices missing {e}: {choices:?}");
    }
    for bad in ["zcode", "kimi"] {
        assert!(!choices.iter().any(|c| c == bad), "{bad} must not be a seat choice");
    }
    let panel = codinghub_lifecycle::rotate::panel_delete_agents();
    assert!(panel.contains("agy") && panel.contains("antigravity"), "{panel:?}");

    // omp / opencode 通过值校验并落 preparing 锁（跨引擎不走隐含 profile 门）。
    for engine in ["omp", "opencode"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_old();
        obs.labels.clear();
        let deps = base_deps(&home, &calls, obs);
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts {
                engine: Some(engine.to_string()),
                ..Default::default()
            },
        );
        let outcome = cmd_prepare(&params, &deps, &noop_log())
            .unwrap_or_else(|e| panic!("prepare --engine {engine} must pass values: {e:?}"));
        assert_eq!(outcome.exit_code, 0);
        let lock = rotate_lock::read_rotate_lock(root, "leader").expect("lock");
        assert_eq!(lock.get("phase").and_then(Value::as_str), Some("preparing"));
        assert_eq!(
            lock.get("target")
                .and_then(|t| t.get("engine"))
                .and_then(Value::as_str),
            Some(engine)
        );
        assert!(calls_with(&calls, "hc:label t-leader codinghub.lifecycle=rotating"));
    }

    // zcode / kimi（D-141）退出 2 且清已有锁+标签，不停旧、不发送。
    for bad_eng in ["zcode", "kimi"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_old();
        obs.labels.clear();
        let deps = base_deps(&home, &calls, obs);
        write_lock(
            root,
            "leader",
            json!({"phase": "preparing", "pid": std::process::id(), "mode": "auto"}),
        );
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts {
                engine: Some(bad_eng.to_string()),
                ..Default::default()
            },
        );
        let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("non-seat rejected");
        assert_eq!(err.code, 2, "{err:?}");
        assert!(err.message.contains("--engine 仅支持"), "{}", err.message);
        assert!(err.message.contains(bad_eng), "{}", err.message);
        assert!(rotate_lock::read_rotate_lock(root, "leader").is_none(), "invalid engine clears lock");
        assert!(
            calls_with(&calls, "hc:label t-leader codinghub.lifecycle="),
            "label cleared: {:?}",
            calls.lock().expect("calls")
        );
        assert!(!calls_with(&calls, "hc:send"), "old session untouched");
    }

    // 未命中 profile 退出 2 且零触碰（无锁、无标签调用）。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let deps = base_deps(&home, &calls, obs_old());
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts {
                profile: Some("no-such-profile-xyz".to_string()),
                ..Default::default()
            },
        );
        let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("profile missing");
        assert_eq!(err.code, 2, "{err:?}");
        assert_eq!(err.wire_code.as_deref(), Some("profile_not_found"), "{err:?}");
        assert!(rotate_lock::read_rotate_lock(root, "leader").is_none(), "no lock landed");
        assert!(
            !calls_with(&calls, "hc:label"),
            "profile precheck touches nothing: {:?}",
            calls.lock().expect("calls")
        );
    }

    // revive 在 rotating 中拒止（exit 4 结果形），不启动终端。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_roster(&root, ROSTER_TWO);
        std::fs::create_dir_all(&home).expect("home");
        let mut rotating = snap("leader", "t-leader", "claude", true, Some("live"), &["claude"]);
        rotating.name = None; // name=null 未命名终端观察
        rotating.labels = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]);
        let fake = Arc::new(FakeTermIo::with_snapshots(vec![rotating]));
        let service = LifecycleService::new(
            root.clone(),
            root.join("rotate-settings.json"),
            fake.clone() as Arc<dyn TerminalIo>,
            Arc::new(FakeMail::default()),
            Arc::new(FakeSeatSource::default()),
        )
        .with_watchdog_env(test_env(&home));
        let mut params = ReviveParams {
            name: Some("leader".to_string()),
            ..Default::default()
        };
        params.extra.insert("recycle".to_string(), json!(true));
        let result = service
            .seat_revive(Some(&verified_caller(None, None)), &params)
            .expect("rotating revive is a result, not an RPC error");
        assert_eq!(result.exit_code, Some(4), "{result:?}");
        assert_eq!(result.code.clone().flatten().as_deref(), Some("rotating"), "{result:?}");
        assert_eq!(fake.count("start:"), 0, "rotating seat must not launch: {:?}", fake.log());
        assert_eq!(fake.count("write:"), 0, "rotating seat must not be written");

        // watchdog ticker 门：关时 tick 零写盘，开时落账本。
        let (good, _) = collect_log();
        let _ = &good;
        let before = service.tick_watchdog(&root, false).expect("gated tick");
        assert_eq!(before.healed, 0);
        assert!(!before.ledger_path.exists(), "disabled ticker must not write: {}", before.ledger_path.display());
        service.loop_switches().set_watchdog_ticker_enabled(true);
        std::fs::create_dir_all(root.join("work/status")).expect("status dir");
        std::fs::create_dir_all(root.join("proc")).expect("proc dir");
        let after = service.tick_watchdog(&root, false).expect("enabled tick");
        assert!(after.save_error.is_none(), "{:?}", after.save_error);
        assert!(after.ledger_path.exists(), "enabled tick persists ledger");
    }
}

// ---------------------------------------------------------------------------
// P2-L2a 跨引擎 execSurgery 重生 + 旗标剥离 + 脚本 rewrite 幂等（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l2_cross_engine_and_relaunch_baseline() {
    // claude -> pi 端到端（cmd_exec 内联手术链）；同时验证 claude -> kimi 按 D-141 退出 2 拒止。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut deps = surgery_case_deps(&home, &calls, obs_old(), Arc::clone(&events));
        let seq = Arc::new(AtomicUsize::new(0));
        let old = obs_old();
        let new = obs_idle("pi", "pi", "pi");
        deps.hc_get = Some(Arc::new(move |_t: &str| {
            if seq.fetch_add(1, Ordering::SeqCst) < 2 { old.clone() } else { new.clone() }
        }));
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&stop_calls);
        deps.stop_engine = Some(Arc::new(move |_t: &str, _p: Option<i64>| {
            sc.fetch_add(1, Ordering::SeqCst);
            StopOutcome { ok: true, new_pid: Some(987_655), ..Default::default() }
        }));
        write_lock(root, "leader", exec_lock_json("claude", "sess-leader"));
        write_file(&pending_path(root, "leader"), VALID_PENDING);
        let rejected = cmd_exec(&params_for(root, "leader", self_caller("leader"), CmdOpts { engine: Some("kimi".to_string()), inline: true, ..Default::default() }), &deps, &noop_log()).expect_err("claude->kimi rejected");
        assert_eq!(rejected.code, 2, "{rejected:?}");
        write_lock(root, "leader", exec_lock_json("claude", "sess-leader"));
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts {
                engine: Some("pi".to_string()),
                inline: true,
                ..Default::default()
            },
        );
        let outcome = cmd_exec(&params, &deps, &noop_log()).expect("claude->pi surgery");
        assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
        assert!(roster_text.contains(NEW_ID), "{roster_text}");
        assert!(
            roster_text.contains("| leader | leader | pi |"),
            "roster engine column rewritten to pi: {roster_text}"
        );
    }
    // pi -> claude 端到端。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_PI_LEADER);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut deps = surgery_case_deps(&home, &calls, obs_old(), Arc::clone(&events));
        let seq = Arc::new(AtomicUsize::new(0));
        let old = obs_old();
        let new = obs_idle("claude", "claude-code", "claude");
        deps.hc_get = Some(Arc::new(move |_t: &str| {
            if seq.fetch_add(1, Ordering::SeqCst) < 2 { old.clone() } else { new.clone() }
        }));
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&stop_calls);
        deps.stop_engine = Some(Arc::new(move |_t: &str, _p: Option<i64>| {
            sc.fetch_add(1, Ordering::SeqCst);
            StopOutcome { ok: true, new_pid: Some(987_655), ..Default::default() }
        }));
        write_lock(root, "leader", exec_lock_json("pi", "sess-leader"));
        write_file(&pending_path(root, "leader"), VALID_PENDING);
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts {
                engine: Some("claude".to_string()),
                inline: true,
                ..Default::default()
            },
        );
        let outcome = cmd_exec(&params, &deps, &noop_log()).expect("pi->claude surgery");
        assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
        assert!(roster_text.contains(NEW_ID), "{roster_text}");
    }
    // agy 标签沿用矩阵（build_relaunch 纯构造）：原 Agent 重生沿用标签，
    // 换指定 Agent（即使同为 agy）改用默认账号指针。
    {
        let labels = BTreeMap::from([(
            "codinghub.agy_home".to_string(),
            "/fake/agy-label".to_string(),
        )]);
        let same = build_relaunch_command(&relaunch_params(
            "agy", None, false, false, "agy --conversation sess-old-xyz", labels.clone(),
        ));
        assert!(same.ok, "{same:?}");
        let cmd = same.cmd.expect("cmd");
        assert!(cmd.contains("HOME='/fake/agy-label'"), "label reused: {cmd}");
        assert!(cmd.contains("AGY_SHIM_BYPASS=1"), "{cmd}");
        assert!(!cmd.contains("sess-old-xyz"), "session arg stripped: {cmd}");

        let explicit = build_relaunch_command(&relaunch_params(
            "agy", Some("agy"), false, true, "agy --conversation sess-old-xyz", labels,
        ));
        assert!(explicit.ok, "{explicit:?}");
        let cmd2 = explicit.cmd.expect("cmd2");
        assert!(cmd2.contains("HOME='/fake/agy-pointer'"), "explicit choice uses pointer: {cmd2}");
        assert!(!cmd2.contains("/fake/agy-label"), "explicit choice drops old label: {cmd2}");
    }
    // 隔离脚本 rewrite 连跑两次结果一致（幂等）。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("run-session.sh");
        write_file(
            &script,
            "#!/bin/sh\nexec claude --resume sess-old-id --model old-model\n",
        );
        let args = ["--model".to_string(), "new-model".to_string()];
        let first = rewrite_run_session_script("claude", &script, Some("sess-new-id"), &args, false, None);
        assert!(first.ok, "{first:?}");
        let text1 = std::fs::read_to_string(&script).expect("read1");
        let second = rewrite_run_session_script("claude", &script, Some("sess-new-id"), &args, false, None);
        assert!(second.ok, "{second:?}");
        let text2 = std::fs::read_to_string(&script).expect("read2");
        assert_eq!(text1, text2, "rewrite must be idempotent");
        assert_eq!(text2.matches("sess-new-id").count(), 1, "{text2}");
        assert!(!text2.contains("sess-old-id") && !text2.contains("old-model"), "{text2}");
    }
    // 旗标剥离矩阵：各引擎 session flag/子命令与别名。
    let strip_cases: &[(&str, &[&str], &[&str])] = &[
        ("claude", &["claude", "--resume", "old-1", "--foo"], &["claude", "--foo"]),
        ("claude", &["claude", "--session-id", "old-1", "--foo"], &["claude", "--foo"]),
        ("agy", &["agy", "--conversation", "old-1", "--foo"], &["agy", "--foo"]),
        ("pi", &["pi", "--session", "old-1", "--foo"], &["pi", "--foo"]),
        ("kimi", &["kimi", "--session", "old-1", "--foo"], &["kimi", "--foo"]),
        ("codex", &["codex", "resume", "old-1", "--model", "m1", "--foo"], &["codex", "--model", "m1", "--foo"]),
    ];
    for (engine, input, expected) in strip_cases {
        let toks: Vec<String> = input.iter().map(|s| s.to_string()).collect();
        let got = strip_session_args(engine, &toks);
        let want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
        assert_eq!(got, want, "strip {engine}");
        assert!(get_session_arg_spec(engine).is_some(), "{engine} spec");
    }
    p2_l2b_inner();
    // P2-L2b buildRelaunch 30 格基线 + 重生运行时配置（§6.1）同 fn 内联段。
    fn p2_l2b_inner() {
    // 五引擎 × 三形态（同引擎 fg 重建 / 跨引擎全新启动 / iso1 实例脚本）。
    let engines = ["claude", "codex", "pi", "kimi", "agy"];
    let mut cells = 0usize;
    for engine in engines {
        // 同引擎：fg 里的 session 与 model/effort 旗标被剥离后重建启动。
        let fg_flag = match engine {
            "claude" => "--resume",
            "agy" => "--conversation",
            "codex" => "resume",
            _ => "--session",
        };
        let fg = if engine == "codex" {
            "codex resume sess-old-xyz --model old-model --foo".to_string()
        } else {
            format!("{engine} {fg_flag} sess-old-xyz --model old-model --foo")
        };
        let same = build_relaunch_command(&{
            let mut p = relaunch_params(engine, None, false, false, &fg, BTreeMap::new());
            p.agy_default_home = Some(Some(PathBuf::from("/fake/host-home")));
            p
        });
        assert!(same.ok, "same {engine}: {same:?}");
        let cmd = same.cmd.clone().expect("cmd");
        assert!(!cmd.contains("sess-old-xyz"), "same {engine} strips session: {cmd}");
        assert!(!cmd.contains("old-model"), "same {engine} strips model: {cmd}");
        assert!(cmd.contains(engine), "same {engine} launches itself: {cmd}");
        cells += 1;

        // 跨引擎：从 claude 全新启动目标引擎，hostHome 注入 HOME。
        let cross = build_relaunch_command(&relaunch_params(
            "claude",
            Some(engine),
            true,
            true,
            "claude --resume sess-old-xyz",
            BTreeMap::new(),
        ));
        assert!(cross.ok, "cross->{engine}: {cross:?}");
        let cmd = cross.cmd.clone().expect("cross cmd");
        assert!(!cmd.contains("sess-old-xyz"), "cross {engine}: {cmd}");
        assert!(cmd.contains(engine), "cross launches {engine}: {cmd}");
        if engine == "claude" {
            assert!(cmd.contains("promptSuggestionEnabled"), "claude cross suggestion off: {cmd}");
        }
        cells += 1;

        // iso1 实例脚本：!hasProfile 时脚本胜出。
        let iso = build_relaunch_command(&BuildRelaunchParams {
            engine: engine.to_string(),
            launch_engine: Some(engine.to_string()),
            iso1: Some(InstanceScript {
                script_path: PathBuf::from("/fake/inst/run-session.sh"),
                instance_dir: PathBuf::from("/fake/inst"),
            }),
            fg_argv: format!("{engine} old"),
            host_home: Some(PathBuf::from("/fake/host-home")),
            ..Default::default()
        });
        assert!(iso.ok, "iso1 {engine}: {iso:?}");
        let cmd = iso.cmd.clone().expect("iso cmd");
        assert!(cmd.contains("bash '/fake/inst/run-session.sh'"), "iso1 {engine}: {cmd}");
        if engine == "claude" {
            assert!(cmd.contains("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false"), "iso claude: {cmd}");
        }
        cells += 1;
    }
    assert_eq!(cells, 15, "5 engines x 3 shapes baseline cells");

    // extraArgs 追加且未知引擎无 fg 时失败。
    let extra = build_relaunch_command(&{
        let mut p = relaunch_params("claude", None, false, false, "claude --resume sess-old-xyz", BTreeMap::new());
        p.extra_args = vec!["--model".to_string(), "new-m".to_string()];
        p
    });
    assert!(extra.ok, "{extra:?}");
    assert!(extra.cmd.expect("cmd").contains("new-m"), "extra args appended");
    let unknown = build_relaunch_command(&relaunch_params("nosucheng", None, false, false, "", BTreeMap::new()));
    assert!(!unknown.ok && unknown.cmd.is_none(), "unknown engine without fg fails: {unknown:?}");
    assert!(
        unknown.reason.as_deref().unwrap_or_default().contains("无可用全新启动命令"),
        "{unknown:?}"
    );

    // AT4 生命周期行：写作指令->草稿(pending)->exec 手术->complete 解标，
    // 以及 cancel 行清锁删草稿。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut deps = surgery_case_deps(&home, &calls, obs_old(), Arc::clone(&events));
        let seq = Arc::new(AtomicUsize::new(0));
        let old = obs_old();
        let new = obs_idle("claude", "claude-code", "claude");
        deps.hc_get = Some(Arc::new(move |_t: &str| {
            if seq.fetch_add(1, Ordering::SeqCst) < 2 { old.clone() } else { new.clone() }
        }));
        deps.stop_engine = Some(Arc::new(|_t: &str, _p: Option<i64>| StopOutcome {
            ok: true,
            new_pid: Some(987_655),
            ..Default::default()
        }));
        write_lock(root, "leader", exec_lock_json("claude", "sess-leader"));
        write_file(&pending_path(root, "leader"), VALID_PENDING);
        let exec_params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts { inline: true, ..Default::default() },
        );
        let outcome = cmd_exec(&exec_params, &deps, &noop_log()).expect("exec surgery");
        assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
        assert!(!pending_path(root, "leader").exists(), "draft consumed by surgery");
        // complete：新会话自身（awaiting_new 就绪）解标。
        let complete_params = params_for(root, "leader", self_caller("leader"), CmdOpts::default());
        let done = cmd_complete(&complete_params, &deps, &noop_log()).expect("complete");
        assert_eq!(done.exit_code, 0);
        assert!(rotate_lock::read_rotate_lock(root, "leader").is_none(), "complete clears lock");
        assert!(calls_with(&calls, "codinghub.lifecycle="), "complete clears label");
    }
    {
        // cancel 行（human）：清锁、删草稿、keep off。
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let deps = base_deps(&home, &calls, obs_old());
        write_lock(
            root,
            "leader",
            json!({"phase": "switching", "pid": 987_651, "mode": "auto"}),
        );
        write_file(&pending_path(root, "leader"), VALID_PENDING);
        let params = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
        let outcome = cmd_cancel(&params, &deps, &noop_log()).expect("human cancel");
        assert_eq!(outcome.exit_code, 0);
        assert!(rotate_lock::read_rotate_lock(root, "leader").is_none());
        assert!(!pending_path(root, "leader").exists(), "cancel deletes draft");
        assert!(calls_with(&calls, "hc:keep t-leader --off"));
    }

    // 6 席位引擎 spec（kimi 按 D-141 置 seat=false）与 omp preserveConfigYml / 配置路径。
    for e in ["claude", "codex", "agy", "pi", "opencode", "omp"] {
        let spec = get_engine_spec(e).unwrap_or_else(|| panic!("spec {e}"));
        assert_eq!(spec.binary, e, "{e} binary");
        assert!(spec.seat, "{e} is a seat engine");
    }
    assert!(!get_engine_spec("kimi").expect("spec kimi").seat, "kimi must not be a seat engine");
    assert!(get_rotate_spec("omp").expect("omp rotate spec").preserve_config_yml);
    assert!(!get_rotate_spec("opencode").expect("opencode rotate spec").preserve_config_yml);
    let omp_path = codinghub_engines::resolve_omp_config_path(
        None,
        Some(Path::new("/fake/omp-home")),
        None,
    );
    assert!(omp_path.contains("config.yml"), "omp config path resolved: {omp_path}");
    assert!(omp_path.contains("/fake/omp-home"), "omp config under given home: {omp_path}");

    // effortObservable 矩阵与 /new 资格：仅 codex 可观察；agy 不支持原地 /new
    // （模型/档位未换与已换场景均返回 unsupported_engine，走退出再启动）。
    assert!(get_rotate_spec("codex").expect("codex").effort_observable);
    for e in ["claude", "agy", "pi", "kimi", "opencode", "omp"] {
        assert!(!get_rotate_spec(e).expect(e).effort_observable, "{e} effort not observable");
    }
    // I-124 starter rotate 路径：C1507 已随 `resolve_starter_rotate_path`
    // 一并删除（生产渲染改直用 `codinghub rotate <role> --complete`，
    // 不再解析退役的 scripts/rotate.mjs 路径），原 Rust 对拍条目随之退役。

    // I-141 捕获心跳日志限频：轮询很多次，等待日志只按 30s 心跳出现。
    {
        let home = PathBuf::from("/fake/home");
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(&home, &calls, obs_old());
        deps.now_fn = Some(advancing_clock(7_000));
        deps.new_id_timeout_ms_fn = Some(Arc::new(|| 3_600_000));
        let lookups = Arc::new(AtomicUsize::new(0));
        let lc = Arc::clone(&lookups);
        deps.lookup_native_id = Some(Arc::new(move |_e: &str, _c: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
            lc.fetch_add(1, Ordering::SeqCst);
            NativeIdLookupOutcome::default()
        }));
        deps.list_engine_session_ids = Some(Arc::new(|_e: &str, _c| vec!["sess-leader".to_string()]));
        deps.extract_id_from_argv = Some(Arc::new(|_e: &str, _a: &str| None));
        let (log, lines) = collect_log();
        let outcome = capture_new_native_id(
            &deps,
            "t-leader",
            "claude",
            Some("sess-leader"),
            Path::new("/fake/cwd"),
            &log,
            None,
        );
        assert!(!outcome.ok);
        assert!(
            outcome.reason.as_deref().unwrap_or_default().contains("捕获新原生 ID 超时"),
            "{outcome:?}"
        );
        let polls = lookups.load(Ordering::SeqCst);
        let heartbeats = lines
            .lock()
            .expect("lines")
            .iter()
            .filter(|l| l.contains("轮询中"))
            .count();
        assert!(polls >= 50, "expected many polls, got {polls}");
        assert!(
            heartbeats >= 1 && heartbeats * 3 < polls,
            "heartbeat logs must be throttled: polls={polls} heartbeats={heartbeats}"
        );
    }
}

}

// ---------------------------------------------------------------------------
// P2-L3 手术就绪门与自救回滚（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l3_surgery_readiness_retry_rollback_and_first_sentence_order() {
    // 纯函数层：status.app 大小写/别名识别（fg 不命中 matchArgv 时靠 app）。
    {
        let spec = get_engine_spec("claude").expect("claude spec");
        let mut o = obs_old();
        o.fg_argv = "zzz-runner".to_string();
        o.status = Some(json!({ "state": "idle", "app": "CLAUDE-CODE" }));
        assert!(is_target_engine_running(&o, Some(spec)), "app case-insensitive hcAgent");
        o.status = Some(json!({ "state": "idle", "app": "Claude" }));
        assert!(!is_target_engine_running(&o, Some(spec)), "bare Claude is not the hcAgent name");
        let kimi_spec = get_engine_spec("kimi").expect("kimi spec");
        o.fg_argv = "zzz-runner".to_string();
        o.status = Some(json!({ "state": "idle", "app": "KIMI" }));
        assert!(is_target_engine_running(&o, Some(kimi_spec)), "kimi alias, any case");
        o.status = Some(json!({ "state": "idle", "app": "kimi-code" }));
        assert!(is_target_engine_running(&o, Some(kimi_spec)), "kimi hcAgent name");
    }

    // wait_engine_foreground 纯时序：starting 三轮 -> idle + settle 才就绪。
    {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(Path::new("/fake"), &calls, obs_old());
        let seq = Arc::new(AtomicUsize::new(0));
        deps.hc_get = Some(Arc::new(move |_t: &str| {
            let n = seq.fetch_add(1, Ordering::SeqCst);
            if n < 4 {
                let mut o = obs_old();
                o.fg_argv = "claude".to_string();
                o.status = Some(json!({ "state": "starting", "app": "Claude" }));
                o
            } else {
                obs_idle("claude", "claude-code", "claude")
            }
        }));
        let sleeps: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
        let sc = Arc::clone(&sleeps);
        deps.sleep_fn = Some(Arc::new(move |ms: i64| sc.lock().expect("sleeps").push(ms)));
        deps.ready_settle_ms_fn = Some(Arc::new(|| 777));
        let out = wait_engine_foreground(&deps, "t-leader", "claude");
        assert!(out.ok, "{out:?}");
        assert_eq!(
            sleeps.lock().expect("sleeps").iter().filter(|ms| **ms == 777).count(),
            1,
            "settle slept exactly once after idle"
        );
    }
    // 持续 working -> status_not_ready；无 status 纯壳 -> fg_not_started。
    {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(Path::new("/fake"), &calls, obs_old());
        deps.hc_get = Some(Arc::new(|_t: &str| {
            let mut o = obs_old();
            o.fg_argv = "claude".to_string();
            o.status = Some(json!({ "state": "working", "app": "claude-code" }));
            o
        }));
        let out = wait_engine_foreground(&deps, "t-leader", "claude");
        assert!(!out.ok && out.stage.as_deref() == Some("status_not_ready"), "{out:?}");
    }
    {
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(Path::new("/fake"), &calls, obs_old());
        deps.hc_get = Some(Arc::new(|_t: &str| {
            let mut o = obs_old();
            o.fg_argv = "bash".to_string();
            o.status = None;
            o.pid = Some(987_654);
            o.fg_pid = Some(987_654);
            o
        }));
        let out = wait_engine_foreground(&deps, "t-leader", "claude");
        assert!(!out.ok && out.stage.as_deref() == Some("fg_not_started"), "{out:?}");
    }

    // 手术级 A：starting->idle 时序下恰 1 发首句且先送达后抓 ID，启动命令只发一次。
    {
        let (_dir, outcome, calls, _events, stop_calls, rollback_calls) =
            run_surgery_case(ROSTER_TWO, "claude", "sess-leader", |deps, _calls, _s, rb| {
                let seq = Arc::new(AtomicUsize::new(0));
                let old = obs_old();
                deps.hc_get = Some(Arc::new(move |_t: &str| {
                    let n = seq.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        old.clone()
                    } else if n < 5 {
                        let mut o = obs_old();
                        o.fg_argv = "claude".to_string();
                        o.status = Some(json!({ "state": "starting", "app": "Claude" }));
                        o
                    } else {
                        obs_idle("claude", "claude-code", "claude")
                    }
                }));
                let rbc = Arc::clone(&rb);
                deps.rollback_old_session = Some(Arc::new(move |_req: &RollbackReq| {
                    rbc.fetch_add(1, Ordering::SeqCst);
                    RollbackOutcome { ok: true, reason: None }
                }));
                let _ = deps;
            });
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.new_native_id.as_deref(), Some(NEW_ID));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rollback_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            calls.lock().expect("calls").iter().filter(|c| c.contains("hc:send")).count(),
            1,
            "blue-green sends single launch command with CLI launch prompt (D-153)"
        );
    }

    // 手术级 B：working 但无首句/响应证据 -> 零重发、零回滚，fail-closed 留局。
    {
        let (dir, outcome, _calls, _events, _stops, rollback_calls) =
            run_surgery_case(ROSTER_TWO, "claude", "sess-leader", |deps, _calls, _s, rb| {
                let seq = Arc::new(AtomicUsize::new(0));
                let old = obs_old();
                deps.hc_get = Some(Arc::new(move |_t: &str| {
                    if seq.fetch_add(1, Ordering::SeqCst) < 2 {
                        old.clone()
                    } else {
                        let mut o = obs_old();
                        o.fg_argv = "claude".to_string();
                        o.status = Some(json!({ "state": "working", "app": "claude-code" }));
                        o
                    }
                }));
                let rbc = Arc::clone(&rb);
                deps.rollback_old_session = Some(Arc::new(move |_req: &RollbackReq| {
                    rbc.fetch_add(1, Ordering::SeqCst);
                    RollbackOutcome { ok: true, reason: None }
                }));
            });
        assert!(!outcome.ok && outcome.exit_code == 7, "{outcome:?}");
        assert!(outcome.reason.as_deref().unwrap_or_default().contains("first_sentence_delivery_unverified"), "{outcome:?}");
        assert_eq!(rollback_calls.load(Ordering::SeqCst), 0);
        assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none(), "blue-green pre-cutover abort clears lock");
    }

    // 回滚前先停残留机制（stop_old_foreground 纯层）：interrupt + SIGTERM
    // 前台包装壳子进程后回落空闲 shell 才算停旧成功。
    {
        use codinghub_lifecycle::rotate::surgery::stop_old_foreground;
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(Path::new("/fake"), &calls, obs_old());
        deps.hc_get = Some(Arc::new(|_t: &str| {
            let mut o = obs_old();
            o.fg_argv = "bash".to_string();
            o.pid = Some(222);
            o.fg_pid = Some(222);
            o.status = None;
            o
        }));
        let signals: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sig = Arc::clone(&signals);
        deps.signal_pid = Some(Arc::new(move |pid: i64, s: &str| {
            sig.lock().expect("signals").push((pid, s.to_string()));
            true
        }));
        deps.is_pid_alive = Some(Arc::new(|pid: i64, _r: &Path| pid == 111));
        deps.list_descendant_pids = Some(Arc::new(|_pid: i64, _r: &Path| vec![333]));
        let (log, _lines) = collect_log();
        let out = stop_old_foreground(&deps, "t-leader", Some(111), Some(222), &log, Some("bash -c claude"));
        assert!(out.ok, "stop_old_foreground must succeed");
        assert!(calls_with(&calls, "hc:interrupt t-leader"), "interrupt first: {:?}", calls.lock().expect("calls"));
        let sigs = signals.lock().expect("signals").clone();
        assert!(
            sigs.iter().any(|(pid, s)| *pid == 111 && s == "SIGTERM"),
            "foreground wrapper signalled SIGTERM before rollback: {sigs:?}"
        );
    }

    // 手术级 E：回滚亦失败 -> blocked + rotate.log 留痕（跨引擎旧路径）。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
        write_roster(&root, ROSTER_TWO);
        let (roster_parsed, member) = resolve_rotate_context(&root, "leader").expect("context");
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rollback_calls = Arc::new(AtomicUsize::new(0));
        let mut deps = surgery_case_deps(&home, &calls, obs_old(), Arc::clone(&events));
        deps.stop_engine = Some(Arc::new(|_t: &str, _p: Option<i64>| StopOutcome { ok: true, new_pid: Some(987_655), ..Default::default() }));
        let seq = Arc::new(AtomicUsize::new(0));
        let old = obs_old();
        deps.hc_get = Some(Arc::new(move |_t: &str| {
            if seq.fetch_add(1, Ordering::SeqCst) < 2 { return old.clone(); }
            let mut o = obs_old();
            o.fg_argv = "bash".to_string();
            o.status = None;
            o.pid = Some(987_654);
            o.fg_pid = Some(987_654);
            o
        }));
        let rbc = Arc::clone(&rollback_calls);
        deps.rollback_old_session = Some(Arc::new(move |_req: &RollbackReq| {
            rbc.fetch_add(1, Ordering::SeqCst);
            RollbackOutcome { ok: false, reason: Some("heal boom".to_string()) }
        }));
        write_file(&pending_path(&root, "leader"), VALID_PENDING);
        let (log, _lines) = collect_log();
        let outcome = exec_surgery(
            &ExecSurgeryParams {
                root: root.clone(),
                member,
                lock: exec_lock_json("claude", "sess-leader"),
                hard_fallback: false,
                full_access: true,
                target: Some(json!({ "engine": "codex" })),
                mode: Some("M".to_string()),
                roster: Some(roster_parsed),
                resolved_profile: None,
                detached_worker: false,
            },
            &deps,
            &log,
        );
        assert!(!outcome.ok && outcome.exit_code == 7, "{outcome:?}");
        assert_eq!(outcome.blocked, Some(true), "{outcome:?}");
        assert_eq!(outcome.rolled_back, Some(false), "{outcome:?}");
        assert!(
            outcome.reason.as_deref().unwrap_or_default().contains("自动回滚亦失败"),
            "{outcome:?}"
        );
        assert!(
            outcome.reason.as_deref().unwrap_or_default().contains("heal boom"),
            "{outcome:?}"
        );
        assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
        let lock = rotate_lock::read_rotate_lock(dir.path(), "leader").expect("blocked lock");
        assert_eq!(lock.get("blocked"), Some(&Value::Bool(true)));
        let hdir = codinghub_lifecycle::rotate::handoff::get_handoff_dir(dir.path(), "leader")
            .expect("handoff dir");
        let log_text = std::fs::read_to_string(hdir.join("rotate.log")).expect("rotate.log");
        assert!(log_text.contains("surgery_failed_blocked"), "{log_text}");
        assert!(log_text.contains("自动回滚亦失败"), "{log_text}");
    }
}

// ---------------------------------------------------------------------------
// P2-L4 rotate 收尾矩阵（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l4_rotate_adopt_complete_force_hardfallback_matrix() {
    // 写作指令文案逐字（auto/force、limit 舍入、settings 兜底）+ 空渲染拒绝。
    {
        use codinghub_lifecycle::rotate::handoff::build_rotate_write_instruction_with;
        let auto = build_rotate_write_instruction_with("leader", "auto", None, Some(3))
            .expect("auto instruction");
        assert_eq!(
            auto,
            "# 🔄 正在进行会话新生，请稍候约 1 分钟\n\n[会话新生] 你已进入全自动重生流程。请立即把交接写进 work/handoffs/leader/.pending-handoff.md（核心段：目标与精确断点／口头偏好／已改文件与验证现状／死胡同与被否方案／未决问题与硬护栏），写完执行 codinghub rotate leader --exec。"
        );
        let force = build_rotate_write_instruction_with("leader", "force", Some(2.4), Some(9))
            .expect("force instruction");
        assert!(force.contains("[强制重生]"), "{force}");
        assert!(force.contains("限时 2 分钟"), "limit rounded: {force}");
        assert!(force.contains("work/handoffs/leader/.pending-handoff.md"), "{force}");
        let force_default = build_rotate_write_instruction_with("leader", "force", None, Some(3))
            .expect("force default limit");
        assert!(force_default.contains("限时 3 分钟"), "{force_default}");
        assert!(require_writing_instruction(Ok("  x ".to_string())).is_ok());
        let empty_err = require_writing_instruction(Ok("   ".to_string())).expect_err("empty");
        assert!(empty_err.contains("渲染为空"), "{empty_err}");
        let fail_err = require_writing_instruction(Err("boom".to_string())).expect_err("fail");
        assert!(fail_err.contains("渲染失败: boom"), "{fail_err}");
    }

    // adopt 全矩阵：权限 4 / 无锁前置 5 / 前台非目标 5 / 成功收尾 / 幂等。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home");
        write_roster(root, ROSTER_TWO);
        let lock_json = || {
            json!({"phase": "switching", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "oldNativeId": "sess-leader", "hcTerm": "t-leader", "target": {"engine": "claude"}})
        };
        let adopt_deps = |obs: RotateTermObs| {
            let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
            let mut d = base_deps(&home, &calls, obs);
            d.env.insert("ROTATE_ADOPT_WAIT_MS".to_string(), "30".to_string());
            (d, calls)
        };
        // (a) 非 human 权限 4。
        write_lock(root, "leader", lock_json());
        {
            let (deps, _calls) = adopt_deps(obs_idle("claude", "claude-code", "claude --resume sess-new-999"));
            let params = params_for(root, "leader", self_caller("leader"), CmdOpts::default());
            let err = cmd_adopt(&params, &deps, &noop_log()).expect_err("non-human adopt");
            assert_eq!(err.code, 4, "{err:?}");
            assert!(err.message.contains("仅宿主机 human"), "{}", err.message);
        }
        // (b) 无锁前置 5。
        {
            rotate_lock::delete_rotate_lock(root, "leader");
            let (deps, _calls) = adopt_deps(obs_idle("claude", "claude-code", "claude --resume sess-new-999"));
            let params = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
            let err = cmd_adopt(&params, &deps, &noop_log()).expect_err("adopt without lock");
            assert_eq!(err.code, 5, "{err:?}");
            assert!(err.message.contains(".rotate.lock"), "{}", err.message);
        }
        // (c) 前台非目标引擎 5。
        {
            write_lock(root, "leader", lock_json());
            let mut bash_obs = obs_idle("claude", "claude-code", "claude");
            bash_obs.fg_argv = "bash".to_string();
            bash_obs.status = None;
            let (deps, _calls) = adopt_deps(bash_obs);
            let params = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
            let err = cmd_adopt(&params, &deps, &noop_log()).expect_err("adopt wrong foreground");
            assert_eq!(err.code, 5, "{err:?}");
            assert!(err.message.contains("前台未运行目标引擎"), "{}", err.message);
        }
        // (d) 成功收尾：名册回写、锁转 awaiting_new、新 ID 落 stdout。
        {
            let (deps, _calls) = adopt_deps(obs_idle("claude", "claude-code", "claude --resume sess-new-999"));
            let params = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
            let outcome = cmd_adopt(&params, &deps, &noop_log()).expect("adopt succeeds");
            assert_eq!(outcome.exit_code, 0);
            assert_eq!(outcome.new_native_id.as_deref(), Some("sess-new-999"));
            let stdout = outcome.stdout.expect("stdout");
            assert!(stdout.contains("human adopt 收尾完成"), "{stdout}");
            assert!(stdout.contains("--complete"), "{stdout}");
            let lock = rotate_lock::read_rotate_lock(root, "leader").expect("lock");
            assert_eq!(lock.get("phase").and_then(Value::as_str), Some("awaiting_new"));
            assert_eq!(lock.get("newNativeId").and_then(Value::as_str), Some("sess-new-999"));
            let roster_text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
            assert!(roster_text.contains("sess-new-999"), "{roster_text}");
            // (e) 幂等：锁 awaiting_new 且名册已是该 ID 时直接成功跳过。
            let params2 = params_for(root, "leader", RotateCaller::human(), CmdOpts::default());
            let again = cmd_adopt(&params2, &deps, &noop_log()).expect("adopt idempotent");
            assert_eq!(again.exit_code, 0);
            assert!(
                again.stdout.as_deref().unwrap_or_default().contains("幂等跳过"),
                "{again:?}"
            );
        }
    }

    // --exec --hard-fallback 在 hc 内退 4（自身调用方）。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let deps = base_deps(&home, &calls, obs_old());
        let params = params_for(
            root,
            "leader",
            self_caller("leader"),
            CmdOpts { hard_fallback: true, ..Default::default() },
        );
        let err = cmd_exec(&params, &deps, &noop_log()).expect_err("hard-fallback in hc");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(err.message.contains("--hard-fallback 仅供宿主机"), "{}", err.message);
    }

    // cmdForce 权限联结：leader 对 supervisor 在 rotating_blocked 可达
    // profile 门（码 2 而非权限 4），外来席位仍被权限 4 拦。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut obs = obs_old();
        obs.labels = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        )]);
        let deps = base_deps(&home, &calls, obs);
        write_lock(
            root,
            "supervisor",
            json!({"phase": "switching", "pid": std::process::id(), "blocked": true, "mode": "auto"}),
        );
        let leader_caller = RotateCaller {
            role: "leader".to_string(),
            in_hc: true,
            position: Some("leader".to_string()),
            is_subcli: false,
            is_external: false,
        };
        let params = params_for(
            root,
            "supervisor",
            leader_caller,
            CmdOpts { profile: Some("no-such-profile-xyz".to_string()), ..Default::default() },
        );
        let err = cmd_force(&params, &deps, &noop_log()).expect_err("force reaches profile gate");
        assert_eq!(err.code, 2, "leader force must pass permission: {err:?}");
        let foreign = params_for(
            root,
            "leader",
            RotateCaller {
                role: "supervisor".to_string(),
                in_hc: true,
                position: Some("supervisor".to_string()),
                is_subcli: false,
                is_external: false,
            },
            CmdOpts { profile: Some("no-such-profile-xyz".to_string()), ..Default::default() },
        );
        let err2 = cmd_force(&foreign, &deps, &noop_log()).expect_err("foreign force denied");
        assert_eq!(err2.code, 4, "{err2:?}");
    }

    // cmdComplete 成功 conjunction：五门全过 -> 删旧会话 1 次、清锁解标、
    // PTY 草稿无回车还回（paste 成功后暂存清除）。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        write_roster(root, ROSTER_TWO);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let mut deps = base_deps(
            &home,
            &calls,
            obs_idle("claude", "claude-code", "claude"),
        );
        let deleted = Arc::new(AtomicUsize::new(0));
        let dc = Arc::clone(&deleted);
        deps.delete_old_session = Some(Arc::new(move |engine: &str, id: &str| {
            dc.fetch_add(1, Ordering::SeqCst);
            assert_eq!(engine, "claude");
            assert_eq!(id, "sess-leader");
            PanelDeleteOutcome { ok: true, reason: None, response: None }
        }));
        deps.native_file_exists = Some(Arc::new(|e: &str, id: &str| e == "claude" && id == NEW_ID));
        deps.native_process_alive = Some(Arc::new(|_e: &str, _id: &str, _o: &BTreeMap<String, String>| false));
        let pasted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let pc = Arc::clone(&pasted);
        deps.paste_no_enter = Some(Arc::new(move |_term: &str, text: &str| {
            pc.lock().expect("pasted").push(text.to_string());
            PasteOutcome { ok: true, skipped: false, reason: None, error: None }
        }));
        write_lock(
            root,
            "leader",
            json!({"phase": "awaiting_new", "pid": std::process::id(), "mode": "auto", "oldNativeId": "sess-leader", "newNativeId": NEW_ID, "engine": "claude"}),
        );
        let hdir = codinghub_lifecycle::rotate::handoff::get_handoff_dir(root, "leader")
            .expect("handoff dir");
        write_file(
            &hdir.join("archive").join("2026-complete-handoff.md"),
            "archived handoff body\n",
        );
        write_file(
            &hdir.join("LATEST.md"),
            "---\nengine: 'claude'\nprevious_engine: 'claude'\nold_session_id: 'sess-leader'\nnew_session_id: 'sess-new-9999'\nhandoff_snapshot: '2026-complete-handoff.md'\n---\nbody\n",
        );
        let stash = hdir.join(".stashed-draft.txt");
        write_file(&stash, "未发送的草稿行");
        let params = params_for(root, "leader", self_caller("leader"), CmdOpts::default());
        let outcome = cmd_complete(&params, &deps, &noop_log()).expect("complete succeeds");
        assert_eq!(outcome.exit_code, 0);
        assert!(
            outcome.stdout.as_deref().unwrap_or_default().contains("新生解标完成"),
            "{outcome:?}"
        );
        assert_eq!(deleted.load(Ordering::SeqCst), 1, "old session deleted exactly once");
        assert!(rotate_lock::read_rotate_lock(root, "leader").is_none());
        assert!(calls_with(&calls, "hc:label t-leader codinghub.lifecycle="));
        let pasted_now = pasted.lock().expect("pasted").clone();
        assert_eq!(pasted_now, vec!["未发送的草稿行".to_string()], "draft pasted back without enter");
        assert!(!stash.exists(), "legacy stash cleared after confirmed paste");
        let stash_dir = root.join("work/mail/leader/.stash");
        if stash_dir.exists() {
            let remaining = std::fs::read_dir(&stash_dir)
                .expect("stash dir")
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
                .count();
            assert_eq!(remaining, 0, "migrated mail stash cleared");
        }
    }

    // 捕获超时绕回段：首句送达后抓不到新 ID -> capture_timeout_after_first_sentence
    // + adopt 提示进 rotate.log，锁标 blocked，证据保留。
    {
        let (dir, outcome, _calls, events, _stops, _rb) =
            run_surgery_case(ROSTER_TWO, "claude", "sess-leader", |deps, _calls, _s, _rb| {
                let seq = Arc::new(AtomicUsize::new(0));
                let old = obs_old();
                deps.hc_get = Some(Arc::new(move |_t: &str| {
                    if seq.fetch_add(1, Ordering::SeqCst) < 2 {
                        old.clone()
                    } else {
                        obs_idle("claude", "claude-code", "claude")
                    }
                }));
                deps.lookup_native_id = Some(Arc::new(|_e: &str, _c: &codinghub_lifecycle::rotate::LookupNativeIdCtx| {
                    NativeIdLookupOutcome::default()
                }));
                deps.list_engine_session_ids = Some(Arc::new(|_e: &str, _c| {
                    vec!["sess-leader".to_string()]
                }));
                deps.extract_id_from_argv = Some(Arc::new(|_e: &str, _a: &str| None));
                deps.new_id_timeout_ms_fn = Some(Arc::new(|| 30));
            });
        assert!(!outcome.ok && outcome.exit_code == 7, "{outcome:?}");
        let _ = events;
        assert!(rotate_lock::read_rotate_lock(dir.path(), "leader").is_none(), "blue-green pre-cutover abort deletes lock");
        assert!(pending_path(dir.path(), "leader").exists(), "pending evidence kept");
    }
    let _ = SECRET_TOKEN;
}

// ---------------------------------------------------------------------------
// P2-L5 watchdog tick 集成（§6.1）
// ---------------------------------------------------------------------------

fn tick_ctx(root: &Path, now: i64, home: &Path, is_s_mode: bool) -> WatchdogTickContext {
    let parsed = codinghub_project::roster::parse_roster(root).expect("roster");
    WatchdogTickContext {
        root: root.to_path_buf(),
        roster: parsed,
        is_s_mode,
        now_ms: now,
        env: test_env(home),
        proc_root: root.join("proc"),
        rotate_settings_path: Some(root.join("rotate-settings.json")),
        rotate_settings_override: None,
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

fn tick_roster(rows: &[(&str, &str, &str, &str, &str)]) -> String {
    // rows: (name, position, engine, hc_term, native_id)
    let mut text = "mode: M\nfull_access: true\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n".to_string();
    for (name, position, engine, term, sess) in rows {
        text.push_str(&format!(
            "| {name} | {position} | {engine} | {term} | {sess} | — | — | local | 在岗 | |\n"
        ));
    }
    text
}

#[test]
fn p2_l5_watchdog_tick_reap_healthprobe_smode_and_busy_idle() {
    // health-probe.log：卡死/缺省重启/恢复写账事件、offset 持久化、
    // 二次读不重复、追加只读新行、轮转后从头读。
    {
        assert_eq!(
            describe_health_probe_line("x stuck=true fails=5 restart=fail ", "7320").as_deref(),
            Some("外部探测判定 :7320 卡死（连续 5 次） → 重启失败")
        );
        assert_eq!(
            describe_health_probe_line("health recovered", "7320").as_deref(),
            Some("外部探测恢复（:7320 探测成功）")
        );
        assert_eq!(describe_health_probe_line("ordinary boot line", "7320"), None);

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("health-probe.log");
        let initial = "boot\n1623 stuck=true fails=5 restart=ok \nnoise\nrecovered ok\n";
        write_file(&log_path, initial);
        let mut ledger = WatchdogLedger::default();
        read_health_probe_events(&mut ledger, &log_path, "7320", T0);
        let joined = ledger.events.join("\n");
        assert!(joined.contains("卡死"), "{joined}");
        assert!(joined.contains("已自动重启"), "{joined}");
        assert!(joined.contains("恢复"), "{joined}");
        assert_eq!(
            ledger.machine.get("healthProbeOffset").and_then(Value::as_i64),
            Some(initial.len() as i64)
        );
        let n_after_first = ledger.events.len();
        read_health_probe_events(&mut ledger, &log_path, "7320", T0 + 1000);
        assert_eq!(ledger.events.len(), n_after_first, "second read must not duplicate");
        // 追加一行：只消费新行。
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).expect("append");
            writeln!(f, "9999 stuck=true fails=9 restart=fail ").expect("append line");
        }
        read_health_probe_events(&mut ledger, &log_path, "7320", T0 + 2000);
        assert_eq!(ledger.events.len(), n_after_first + 1, "only the appended line is consumed");
        assert!(ledger.events[0].contains("重启失败"), "newest event first: {:?}", ledger.events);
        // 轮转：文件变短后 offset 重置、从头读新内容。
        let rotated = "recovered after rotation\n";
        write_file(&log_path, rotated);
        read_health_probe_events(&mut ledger, &log_path, "7320", T0 + 3000);
        assert_eq!(ledger.events.len(), n_after_first + 2, "rotated file read from start");
        assert!(ledger.events[0].contains("恢复"), "{:?}", ledger.events);
        assert_eq!(
            ledger.machine.get("healthProbeOffset").and_then(Value::as_i64),
            Some(rotated.len() as i64)
        );
        // 缺文件零副作用。
        let missing = dir.path().join("absent.log");
        let before = ledger.events.len();
        read_health_probe_events(&mut ledger, &missing, "7320", T0 + 4000);
        assert_eq!(ledger.events.len(), before);
    }

    // tick：无 jobs 目录时 reap 零调用、独奏空闲席位零误催；建 jobs 后
    // reap 成功路径回 outcome.reaped 且账本记收割。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_file(
            &root.join("ledger/roster.md"),
            &tick_roster(&[("leader", "leader", "claude", "t-leader", "sess-leader")]),
        );
        std::fs::create_dir_all(root.join("work/status")).expect("status");
        std::fs::create_dir_all(root.join("proc")).expect("proc");
        write_file(&root.join("work/status/leader.md"), "🟢 idle\n");
        set_mtime_ms(&root.join("work/status/leader.md"), T0 - 60_000);
        let term = FakeTermIo::with_snapshots(vec![snap(
            "leader", "t-leader", "claude", true, Some("idle"),
            &["claude", "--resume", "sess-leader"],
        )]);
        let mail = FakeMail::default();
        let reap_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&reap_calls);
        let mut deps = WatchdogDeps::new(
            Arc::new(term.clone()) as Arc<dyn TerminalIo>,
            Arc::new(mail.clone()) as Arc<dyn MailSender>,
            Arc::new(FakeSeatSource::with_records(vec![json!({
                "seat": "leader", "terminal": "t-leader", "state": "idle", "probeTier": "ok"
            })])),
        );
        deps.reap = Some(Arc::new(move |_root: &Path, _now: i64, _env: &BTreeMap<String, String>, _t: i64| {
            rc.fetch_add(1, Ordering::SeqCst);
            Ok(vec![ReapedJob {
                job: "subx-20260101-000000-ab12".to_string(),
                reason: Some("runner_died".to_string()),
            }])
        }));
        let mut ctx = tick_ctx(&root, T0, &home, false);
        let outcome = watchdog_tick(&mut ctx, &deps);
        assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
        assert_eq!(reap_calls.load(Ordering::SeqCst), 0, "no jobs dir -> reap not called");
        assert!(outcome.reaped.is_empty());
        assert!(
            mail.sent.lock().expect("sent").is_empty(),
            "solo idle seat must not be nagged: {:?}",
            mail.sent.lock().expect("sent")
        );

        std::fs::create_dir_all(root.join("work/subcli/jobs")).expect("jobs");
        let mut ctx = tick_ctx(&root, T0, &home, false);
        let outcome = watchdog_tick(&mut ctx, &deps);
        assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
        assert_eq!(reap_calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.reaped.len(), 1, "{outcome:?}");
        assert_eq!(outcome.reaped[0].job, "subx-20260101-000000-ab12");
        assert_eq!(outcome.reaped[0].reason.as_deref(), Some("runner_died"));
        let events = outcome.ledger.events.join("\n");
        assert!(events.contains("已收割 1 项"), "{events}");
        assert!(events.contains("runner_died"), "{events}");
    }

    // S 模式对账路由：reconcile 码生成 urgent+system 信入邮局；
    // human 只走账本（不入邮局）；非名单码不入邮局。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let _home = root.join("home");
        write_file(
            &root.join("ledger/roster.md"),
            &tick_roster(&[
                ("leader", "leader", "claude", "t-leader", "sess-leader"),
                ("supervisor", "supervisor", "claude", "t-sup", "sess-sup"),
            ]),
        );
        let roster = codinghub_project::roster::parse_roster(&root).expect("roster");
        // 缺 mode: 的 S 风格文件在 roster.mode_or 下默认 M（tick 级缺省）。
        assert_eq!(roster.mode_or("M"), "M");
        let mail = FakeMail::default();
        let ctx = SendTypedContext {
            root: root.clone(),
            is_s_mode: true,
            roster: Some(&roster),
            mail_sender: &mail,
            no_send: false,
        };
        // Stage 205: reconcile 已从 S_MODE_MAIL_ALERT_CODES 移除，不再入邮局。
        let mk_args = |code: &str, m: &str| ["--type", "watchdog_alert", "--code", code, "--role", "supervisor", "--metric", m].map(String::from).to_vec();
        assert_eq!(send_typed_with_context("supervisor", &mk_args("reconcile", "未答复请示"), &ctx), None);
        let seat_err_args = mk_args("seat_error", "err");
        let minted = send_typed_with_context("supervisor", &seat_err_args, &ctx);
        assert_eq!(minted.as_deref(), Some("mail-1"));
        {
            let sent = mail.sent.lock().expect("sent").clone();
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert!(sent[0].urgent, "seat_error letter must be urgent: {sent:?}");
            assert!(sent[0].system, "seat_error letter must be system: {sent:?}");
            assert_eq!(sent[0].system_code.as_deref(), Some("seat_error"));
            assert_eq!(sent[0].mail_type.as_deref(), Some("watchdog_alert"));
            assert_eq!(sent[0].to, "supervisor");
        }
        // human 目标只走账本路径，不产生邮局信。
        let human_got = send_typed_with_context("human", &seat_err_args, &ctx);
        assert_eq!(human_got, None);
        assert_eq!(mail.sent.lock().expect("sent").len(), 1, "human must not enter mailbox");
        // 非 S 名单码留在账本，不入邮局。
        let other_args = mk_args("seat_idle", "x");
        let other = send_typed_with_context("supervisor", &other_args, &ctx);
        assert_eq!(other, None);
        assert_eq!(mail.sent.lock().expect("sent").len(), 1);
    }

    // 真忙闲：hc.list 纠偏 idle+守望在岗时 working 超时不质询；
    // 无守望保持 working 时仍质询（180min+）。
    let busy_case = |armed_idle: bool| -> (Vec<OutboundMailRequest>, Vec<String>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_file(
            &root.join("ledger/roster.md"),
            &tick_roster(&[("supwork", "supervisor", "claude", "t-supwork", "sess-work")]),
        );
        write_file(
            &home.join(".claude/projects/proj/sess-work.jsonl"),
            "{}\n",
        );
        std::fs::create_dir_all(root.join("work/status")).expect("status");
        std::fs::create_dir_all(root.join("proc")).expect("proc");
        write_file(&root.join("work/status/supwork.md"), "🟡 working on the task\n");
        set_mtime_ms(&root.join("work/status/supwork.md"), T0 - 3 * 3_600_000);
        let mut s = snap(
            "supwork", "t-supwork", "claude", true,
            if armed_idle { Some("idle") } else { Some("working") },
            &["claude", "--resume", "sess-work"],
        );
        if armed_idle {
            s.env.insert("watchArmed".to_string(), "true".to_string());
        }
        let term = FakeTermIo::with_snapshots(vec![s]);
        term.set_screens(&[("t-supwork", "────────\n❯ \n────────\n"), ("addr-t-supwork", "────────\n❯ \n────────\n")]);
        let mail = FakeMail::default();
        let deps = WatchdogDeps::new(
            Arc::new(term.clone()) as Arc<dyn TerminalIo>,
            Arc::new(mail.clone()) as Arc<dyn MailSender>,
            Arc::new(FakeSeatSource::with_records(vec![json!({
                "seat": "supwork", "terminal": "t-supwork", "state": "working",
                "probeTier": "ok", "stateSinceMs": T0 - 3 * 3_600_000
            })])),
        );
        let mut ctx = tick_ctx(&root, T0, &home, false);
        let outcome = watchdog_tick(&mut ctx, &deps);
        assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
        (mail.sent.lock().expect("sent").clone(), term.calls.lock().expect("calls").clone())
    };
    let (armed_sent, armed_calls) = busy_case(true);
    assert!(!armed_calls.iter().any(|c| c.starts_with("write:t-supwork:")) && !armed_sent.iter().any(|m| m.to == "supwork"), "armed: {armed_calls:?}");
    let (unarmed_sent, unarmed_calls) = busy_case(false);
    assert!(unarmed_calls.iter().any(|c| c.starts_with("write:t-supwork:")) && unarmed_calls.iter().any(|c| c == "keys:t-supwork:enter") && !unarmed_sent.iter().any(|m| m.to == "supwork"), "unarmed: {unarmed_calls:?}");

    // inquiry 切回自动恢复：已质询后状态刷新（statusMs 变化）-> inquiry
    // 状态机回 normal。经两轮 tick（ledger 落盘续读）验证。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_file(
            &root.join("ledger/roster.md"),
            &tick_roster(&[("supwork", "supervisor", "claude", "t-supwork", "sess-work")]),
        );
        write_file(&home.join(".claude/projects/proj/sess-work.jsonl"), "{}\n");
        std::fs::create_dir_all(root.join("work/status")).expect("status");
        std::fs::create_dir_all(root.join("proc")).expect("proc");
        write_file(&root.join("work/status/supwork.md"), "🟡 working on the task\n");
        set_mtime_ms(&root.join("work/status/supwork.md"), T0 - 3 * 3_600_000);
        // 第一轮：质询（工作超时）。
        let term1 = FakeTermIo::with_snapshots(vec![snap(
            "supwork", "t-supwork", "claude", true, Some("working"),
            &["claude", "--resume", "sess-work"],
        )]);
        term1.set_screens(&[("t-supwork", "────────\n❯ \n────────\n"), ("addr-t-supwork", "────────\n❯ \n────────\n")]);
        let mail1 = FakeMail::default();
        let deps1 = WatchdogDeps::new(
            Arc::new(term1) as Arc<dyn TerminalIo>,
            Arc::new(mail1.clone()) as Arc<dyn MailSender>,
            Arc::new(FakeSeatSource::with_records(vec![json!({
                "seat": "supwork", "terminal": "t-supwork", "state": "working",
                "probeTier": "ok", "stateSinceMs": T0 - 3 * 3_600_000
            })])),
        );
        let mut ctx1 = tick_ctx(&root, T0, &home, false);
        let out1 = watchdog_tick(&mut ctx1, &deps1);
        assert!(out1.save_error.is_none(), "{:?}", out1.save_error);
        let st1 = out1.ledger.machine["members"]["supwork"]["st"].clone();
        assert_eq!(st1, json!("inquiry"), "first tick enters inquiry: {out1:?}");
        // 第二轮：席位刷新活动（新 statusMs + 心跳文件新鲜），应回 normal。
        write_file(&root.join("work/status/supwork.md"), "🟢 idle\n");
        set_mtime_ms(&root.join("work/status/supwork.md"), T0 + 60_000);
        let term2 = FakeTermIo::with_snapshots(vec![snap(
            "supwork", "t-supwork", "claude", true, Some("idle"),
            &["claude", "--resume", "sess-work"],
        )]);
        let mail2 = FakeMail::default();
        let deps2 = WatchdogDeps::new(
            Arc::new(term2) as Arc<dyn TerminalIo>,
            Arc::new(mail2) as Arc<dyn MailSender>,
            Arc::new(FakeSeatSource::with_records(vec![json!({
                "seat": "supwork", "terminal": "t-supwork", "state": "idle",
                "probeTier": "ok", "stateSinceMs": T0 + 30_000
            })])),
        );
        let mut ctx2 = tick_ctx(&root, T0 + 60_000, &home, false);
        let out2 = watchdog_tick(&mut ctx2, &deps2);
        assert!(out2.save_error.is_none(), "{:?}", out2.save_error);
        let st2 = out2.ledger.machine["members"]["supwork"]["st"].clone();
        assert_eq!(st2, json!("normal"), "activity refresh restores normal: {out2:?}");
    }
}

// ---------------------------------------------------------------------------
// P2-L6 半死屏夹具与 watchdog 经 core hc.list 纠偏（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l6_half_dead_screen_and_core_list_correction_tick() {
    // agy 真实夹具命中（三种 pattern 之一），尾行截取与命中行摘要。
    let hit = match_half_dead_screen_default(
        "agy",
        "boot noise\nYou have exhausted your quota on this model\ntail line\n",
    )
    .expect("agy quota half-dead hit");
    assert!(hit.matched);
    assert_eq!(hit.pattern, "You have exhausted your quota on this model");
    assert!(hit.line.contains("exhausted your quota"), "{}", hit.line);
    let hit2 = match_half_dead_screen_default("agy", "prepaid balance is insufficient\n")
        .expect("agy prepaid hit");
    assert_eq!(hit2.pattern, "prepaid balance is insufficient");
    // 零误报：空屏、JSON 屏、他引擎同文本、安静屏。
    assert!(match_half_dead_screen_default("agy", "").is_none());
    assert!(match_half_dead_screen_default("agy", "{\"state\":\"idle\"}\n").is_none());
    assert!(
        match_half_dead_screen_default("claude", "You have exhausted your quota on this model\n").is_none(),
        "claude has no half-dead rules"
    );
    assert!(match_half_dead_screen_default("agy", "all quiet here\nworking fine\n").is_none());
    // 尾行截取：pattern 跌出 tailLines(30) 窗口外不命中，窗内命中。
    let mut far = String::from("You have exhausted your quota on this model\n");
    for i in 0..40 {
        far.push_str(&format!("filler line {i}\n"));
    }
    assert!(match_half_dead_screen_default("agy", &far).is_none(), "outside tail window");
    let mut near = String::new();
    for i in 0..40 {
        near.push_str(&format!("filler line {i}\n"));
    }
    near.push_str("quota reached, slow down\n");
    let near_hit = match_half_dead_screen_default("agy", &near).expect("inside tail window");
    assert_eq!(near_hit.pattern, "quota reached");

    // hc.list 纠偏纯函数三引擎口径。
    {
        let mk = |terminals: Vec<Value>, hc_state: &str| {
            let seat_fn = |_t: &str, _r: Option<&Path>| None::<Value>;
            resolve_effective_state_for_watchdog(&ResolveEffectiveParams {
                root: None,
                member_hc_term: Some("t-x".to_string()),
                terminal_address: None,
                terminal_name: Some("t-x".to_string()),
                hc_state: Some(hc_state.to_string()),
                terminals,
                seat_state_fn: Some(&seat_fn as &codinghub_lifecycle::watchdog::SeatStateRpcFnInner),
            })
        };
        // agy：hc.list 给 idle+守望 -> 纠偏为 idle（席位自报 working 被覆盖）。
        let agy = mk(
            vec![json!({"address": "a-agy", "name": "t-x", "state": "idle", "watchArmed": true})],
            "working",
        );
        assert_eq!(agy.state.as_deref(), Some("idle"));
        assert!(agy.watch_armed);
        // omp 无会话记录（无命中）-> 回落保持 working（I-515 不谎报闲）。
        let omp = mk(vec![json!({"address": "a-other", "name": "t-other", "state": "idle"})], "working");
        assert_eq!(omp.state.as_deref(), Some("working"));
        assert!(!omp.watch_armed);
        // claude 命中 working 且无守望 -> 保持 working。
        let claude = mk(
            vec![json!({"address": "a-c", "name": "t-x", "state": "working", "watchArmed": false})],
            "working",
        );
        assert_eq!(claude.state.as_deref(), Some("working"));
        assert!(!claude.watch_armed);
        // 无记录列表 -> 回落。
        let none = mk(vec![], "working");
        assert_eq!(none.state.as_deref(), Some("working"));
        assert!(!none.watch_armed);
    }

    // tick 集成：agy 席位半死屏命中 -> 账本事件含规则与屏尾摘要 hash。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_file(
            &root.join("ledger/roster.md"),
            &tick_roster(&[
                ("leader", "leader", "claude", "t-leader", "sess-leader"),
                ("agyseat", "supervisor", "agy", "t-agy", "sess-agy"),
            ]),
        );
        std::fs::create_dir_all(root.join("work/status")).expect("status");
        std::fs::create_dir_all(root.join("proc")).expect("proc");
        write_file(&root.join("work/status/leader.md"), "🟢 idle\n");
        set_mtime_ms(&root.join("work/status/leader.md"), T0 - 60_000);
        write_file(&root.join("work/status/agyseat.md"), "🟢 idle\n");
        set_mtime_ms(&root.join("work/status/agyseat.md"), T0 - 60_000);
        let mut lines: Vec<String> = (0..5).map(|i| format!("boot line {i}")).collect();
        lines.push("You have exhausted your quota on this model".to_string());
        lines.push("try again later".to_string());
        let screen = format!("{}\n", lines.join("\n"));
        let term = FakeTermIo::with_snapshots(vec![
            snap("leader", "t-leader", "claude", true, Some("idle"), &["claude", "--resume", "sess-leader"]),
            snap("agyseat", "t-agy", "agy", true, Some("idle"), &["agy"]),
        ]);
        term.set_screens(&[("t-agy", &screen), ("t-leader", "idle screen\n")]);
        let mail = FakeMail::default();
        let deps = WatchdogDeps::new(
            Arc::new(term) as Arc<dyn TerminalIo>,
            Arc::new(mail.clone()) as Arc<dyn MailSender>,
            Arc::new(FakeSeatSource::with_records(vec![
                json!({"seat": "leader", "terminal": "t-leader", "state": "idle", "probeTier": "ok"}),
                json!({"seat": "agyseat", "terminal": "t-agy", "state": "idle", "probeTier": "ok"}),
            ])),
        );
        let mut ctx = tick_ctx(&root, T0, &home, false);
        let outcome = watchdog_tick(&mut ctx, &deps);
        assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
        let events = outcome.ledger.events.join("\n");
        assert!(events.contains("半死屏幕"), "{events}");
        assert!(
            events.contains("You have exhausted your quota on this model"),
            "summary in ledger: {events}"
        );
        // tailHash：last 15 非空行 sha1 前 16 hex（与 tick 内 matched_tail_hash 同口径）。
        let tail: Vec<&str> = lines.iter().map(String::as_str).collect();
        let expected = sha1_hex(tail.join("\n").as_bytes())[..16].to_string();
        assert!(
            events.contains(&format!("屏尾摘要 {expected}")),
            "tail hash {expected} in ledger: {events}"
        );
        // claude 席位无半死规则：同轮无其半死事件。
        assert!(!events.contains("leader 半死屏幕"), "{events}");
    }
}

// ---------------------------------------------------------------------------
// P2-L7 revive/heal 身份与鉴权矩阵（§6.1）
// ---------------------------------------------------------------------------

#[test]
fn p2_l7_revive_recycle_identity_can_intervene_and_heal_agy_pointer() {
    use codinghub_lifecycle::rotate::{can_intervene, can_intervene_with_position};

    // canIntervene 纯矩阵：leader 在 rotating_blocked 下可介入
    // supervisor/verifier 位（force/cancel），其余状态/模式拒止。
    assert!(can_intervene("human", true, "anyone", "S", None, "force"));
    assert!(can_intervene("watchdog", false, "leader", "M", None, "exec"));
    assert!(!can_intervene("watchdog", false, "leader", "M", None, "cancel"));
    for target_name in ["supervisor2", "custom_v"] {
        // 名字形态：目标名不在介入名单 -> 拒（须走 position 形态）。
        assert!(
            !can_intervene("leader", true, target_name, "M", Some("rotating_blocked"), "force"),
            "{target_name} name-form must not pass"
        );
        // position 形态：supervisor 位 + rotating_blocked -> 放行 force/cancel。
        for action in ["force", "cancel"] {
            assert!(
                can_intervene_with_position(
                    "leader", true, target_name, "M", Some("rotating_blocked"), action,
                    Some("leader"), Some("supervisor"),
                ),
                "{target_name} {action} in rotating_blocked must be allowed"
            );
        }
        // 非 blocked / S 模式 / prepare 动作均拒。
        assert!(!can_intervene_with_position(
            "leader", true, target_name, "M", Some("rotating"), "force",
            Some("leader"), Some("supervisor"),
        ));
        assert!(!can_intervene_with_position(
            "leader", true, target_name, "S", Some("rotating_blocked"), "force",
            Some("leader"), Some("supervisor"),
        ));
        assert!(!can_intervene_with_position(
            "leader", true, target_name, "M", Some("rotating_blocked"), "prepare",
            Some("leader"), Some("supervisor"),
        ));
    }
    // 自身 prepare/exec/complete 放行，他人拒。
    assert!(can_intervene("leader", true, "leader", "M", None, "prepare"));
    assert!(!can_intervene("supervisor", true, "leader", "M", None, "exec"));

    // cmd_cancel 联结：leader 对 supervisor2 在 rotating_blocked 可取消，
    // 仅 rotating（未 blocked）时被权限拒且锁保留。
    {
        let roster3 = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor2 | supervisor | codex | t-sup2 | sess-sup2 | — | — | local | 在岗 | |\n| custom_v | supervisor | pi | t-custom | sess-custom | — | — | local | 在岗 | |\n";
        let mk = |blocked: bool| {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().to_path_buf();
            let home = root.join("home");
            std::fs::create_dir_all(&home).expect("home");
            write_roster(&root, roster3);
            let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
            let mut obs = obs_old();
            obs.fg_argv = "codex resume sess-sup2".to_string();
            obs.labels = BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                if blocked { "rotating_blocked" } else { "rotating" }.to_string(),
            )]);
            let deps = base_deps(&home, &calls, obs);
            write_lock(
                &root,
                "supervisor2",
                json!({"phase": "switching", "pid": 987_651, "blocked": blocked, "mode": "auto"}),
            );
            let leader_caller = RotateCaller {
                role: "leader".to_string(),
                in_hc: true,
                position: Some("leader".to_string()),
                is_subcli: false,
                is_external: false,
            };
            let params = params_for(&root, "supervisor2", leader_caller, CmdOpts::default());
            (dir, root, calls, deps, params)
        };
        let (_d1, root1, _c1, deps1, p1) = mk(false);
        let err = cmd_cancel(&p1, &deps1, &noop_log()).expect_err("leader cancel non-blocked denied");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(rotate_lock::read_rotate_lock(&root1, "supervisor2").is_some(), "denied cancel keeps lock");
        let (_d2, root2, _c2, deps2, p2) = mk(true);
        let outcome = cmd_cancel(&p2, &deps2, &noop_log()).expect("leader cancel blocked allowed");
        assert_eq!(outcome.exit_code, 0);
        assert!(rotate_lock::read_rotate_lock(&root2, "supervisor2").is_none());
    }

    // revive --recycle 未命名终端（name=null）三例：human 放行进
    // rotating 拒止 exit4（零启动）、supervisor 越权 exit2、未知终端 exit2。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        write_roster(&root, ROSTER_TWO);
        std::fs::create_dir_all(&home).expect("home");
        let mut rotating = snap("leader", "t-leader", "claude", true, Some("live"), &["claude"]);
        rotating.name = None;
        rotating.labels = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating".to_string(),
        )]);
        let fake = Arc::new(FakeTermIo::with_snapshots(vec![rotating]));
        let service = LifecycleService::new(
            root.clone(),
            root.join("rotate-settings.json"),
            fake.clone() as Arc<dyn TerminalIo>,
            Arc::new(FakeMail::default()),
            Arc::new(FakeSeatSource::default()),
        )
        .with_watchdog_env(test_env(&home));
        let recycle_params = |extra_recycle: bool| {
            let mut p = ReviveParams {
                name: Some("leader".to_string()),
                ..Default::default()
            };
            if extra_recycle {
                p.extra.insert("recycle".to_string(), json!(true));
            }
            p
        };
        // human：过权限门 -> rotating 结果形 exit 4，假 hc 调用序列零启动。
        let ok = service
            .seat_revive(Some(&verified_caller(None, None)), &recycle_params(true))
            .expect("human recycle reaches rotating gate");
        assert_eq!(ok.exit_code, Some(4), "{ok:?}");
        assert_eq!(ok.code.clone().flatten().as_deref(), Some("rotating"));
        assert_eq!(fake.count("start:"), 0, "sequence: {:?}", fake.log());
        assert_eq!(fake.count("write:"), 0, "sequence: {:?}", fake.log());
        assert_eq!(fake.count("stop:"), 0, "sequence: {:?}", fake.log());
        for (label, who) in [
            ("supervisor", verified_caller(Some("sup1"), Some("supervisor"))),
            ("unknown-term", {
                let mut c = verified_caller(None, None);
                c.is_host_human = false;
                c.hc_term = Some("t-unmapped".to_string());
                c
            }),
        ] {
            fake.clear();
            let err = service
                .seat_revive(Some(&who), &recycle_params(true))
                .expect_err(label);
            assert_eq!(err.exit_code, 2, "{label}: {err}");
            assert_eq!(err.code, "ROLE_FORBIDDEN", "{label}: {err}");
            assert_eq!(fake.count("start:"), 0, "{label} launches nothing: {:?}", fake.log());
            assert_eq!(fake.count("write:"), 0, "{label} writes nothing: {:?}", fake.log());
        }
        // leader 本人 recycle 同样过门进 rotating 拒止（exit 4 结果形）。
        let leader_ok = service
            .seat_revive(
                Some(&verified_caller(Some("leader"), Some("leader"))),
                &recycle_params(true),
            )
            .expect("leader recycle reaches rotating gate");
        assert_eq!(leader_ok.exit_code, Some(4), "{leader_ok:?}");
    }

    // healMember agy 账号指针三例（纯解析层）：
    // 有标签以标签为准 / 无标签按默认账号指针 / 无指针 shims 置顶。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = dir.path().join("host");
        let label_dir = dir.path().join("label-home");
        let pointer_dir = dir.path().join("pointer-home");
        let shims_dir = dir.path().join("shims");
        for d in [&host, &label_dir, &pointer_dir, &shims_dir] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        // 有标签：rebuild 以标签 HOME 为准。
        let labeled = revive_rebuild_agy_launch_command("agy --conversation sess-1", Some(label_dir.to_string_lossy().as_ref()), &host);
        assert!(
            labeled.starts_with(&format!("env HOME='{}'", label_dir.display())),
            "label wins: {labeled}"
        );
        assert!(labeled.contains("AGY_SHIM_BYPASS=1"), "{labeled}");
        // 无标签 + 默认账号指针：apply_host 以指针为准（优先于 shims）。
        write_file(
            &host.join(".agent-panel/antigravity-default-home"),
            &format!("{}\n", pointer_dir.display()),
        );
        let env = test_env(&host);
        let pointed = apply_host_account_environment(
            "agy --conversation sess-1", Some("agy"), &host, Some(&shims_dir), &env, Some(dir.path()),
        );
        assert!(
            pointed.starts_with(&format!("env HOME='{}'", pointer_dir.display())),
            "pointer wins over shims: {pointed}"
        );
        assert!(!pointed.contains("PATH='"), "shims must not preempt pointer: {pointed}");
        // 无标签 + 无指针：shims 置顶。
        let host2 = dir.path().join("host2");
        std::fs::create_dir_all(&host2).expect("host2");
        let shimmed = apply_host_account_environment(
            "agy --conversation sess-1", Some("agy"), &host2, Some(&shims_dir), &env, Some(dir.path()),
        );
        assert!(
            shimmed.starts_with(&format!("PATH='{}':$PATH ", shims_dir.display())),
            "shims prepended: {shimmed}"
        );
        assert!(shimmed.contains("agy --conversation sess-1"), "{shimmed}");
    }

    // healMember 捕获 send 命令：agy 标签复活时写出的启动命令带标签 HOME。
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let label_home = root.join("label-home");
        std::fs::create_dir_all(&label_home).expect("label home");
        write_roster(&root, ROSTER_AGY_LEADER);
        let fake = Arc::new(FakeTermIo::default());
        let mut ctx = HealContext::new(fake.clone() as Arc<dyn TerminalIo>, true);
        ctx.root = root.clone();
        ctx.members = vec![RosterMember::new(
            "leader", "leader", "agy", "t-leader", "sess-agy1", "—", "—", "local", "在岗", "",
        )];
        ctx.env = Some(test_env(&home));
        ctx.home_dir = Some(home.clone());
        ctx.proc_root = root.join("proc");
        ctx.sleep_ms = Some(Arc::new(|_| {}));
        ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
        ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
        ctx.resolve_runtime = Some(Arc::new(|_, _, _| RuntimeOverride {
            reason: Some("unreadable".to_string()),
            ..Default::default()
        }));
        ctx.list_corpses = Some(Arc::new(Vec::new));
        ctx.set_label = Some(Arc::new(|_, _, _| {
            codinghub_lifecycle::LabelSetResult::success()
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&calls);
        ctx.get_terminal = Some(Arc::new(move |_term: &str| {
            let n = cc.fetch_add(1, Ordering::SeqCst);
            let mut g = TerminalObservation {
                error: false,
                state: Some("live".to_string()),
                pid: Some(555),
                fg_pid: Some(if n == 0 { 555 } else { 556 }),
                ..Default::default()
            };
            if n == 0 {
                g.fg_argv = vec!["bash".to_string()];
            } else {
                g.fg_argv = vec!["agy".to_string()];
                g.status_present = true;
                g.status_state = Some("working".to_string());
                g.status_app = Some("agy".to_string());
            }
            Some(g)
        }));
        let dead = TerminalObservation {
            error: true,
            state: Some("dead".to_string()),
            labels: BTreeMap::from([(
                "codinghub.agy_home".to_string(),
                label_home.to_string_lossy().to_string(),
            )]),
            ..Default::default()
        };
        let obs = ReviveMemberObs {
            member: RosterMember::new(
                "leader", "leader", "agy", "t-leader", "sess-agy1", "—", "—", "local", "在岗", "",
            ),
            g: dead,
            core_seat_state: None,
            resume_runtime: None,
        };
        let outcome = heal_member(&obs, &ctx).expect("heal agy");
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.reason, "healed_new");
        let writes: Vec<String> = fake
            .log()
            .into_iter()
            .filter(|c| c.starts_with("write:"))
            .collect();
        assert!(!writes.is_empty(), "heal must send a launch command: {:?}", fake.log());
        let joined = writes.join("\n");
        assert!(
            joined.contains(&label_home.to_string_lossy().to_string()),
            "launch command carries agy_home label: {joined}"
        );
        assert!(joined.contains("AGY_SHIM_BYPASS=1"), "{joined}");
        assert!(joined.contains("sess-agy1"), "resume target preserved: {joined}");
    }
}

// ---------------------------------------------------------------------------
// P2-L8 agy 启动前缀、shim 执行与子进程环境净身（§6.1）
// ---------------------------------------------------------------------------

fn replace_binary_token(cmd: &str, engine: &str, dump: &Path) -> String {
    let quoted = format!("'{engine}'");
    if let Some(pos) = cmd.find(&quoted) {
        let mut out = String::with_capacity(cmd.len() + dump.as_os_str().len());
        out.push_str(&cmd[..pos]);
        out.push_str(&dump.to_string_lossy());
        out.push_str(&cmd[pos + quoted.len()..]);
        return out;
    }
    cmd.replacen(&format!(" {engine} "), &format!(" {} ", dump.display()), 1)
}

fn write_dump_script(dir: &Path) -> PathBuf {
    let script = dir.join("dump-env.sh");
    write_file(
        &script,
        "#!/bin/sh\ntr '\\0' '\\n' < /proc/self/environ > \"$DUMP_OUT\"\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod dump");
    }
    script
}

fn run_bash_with_env(cmd: &str, envs: &[(&str, &str)]) -> (std::process::ExitStatus, String, String) {
    let mut command = std::process::Command::new("bash");
    command.arg("-c").arg(cmd).env_clear();
    for (k, v) in envs {
        command.env(k, v);
    }
    let out = command.output().expect("spawn bash");
    (
        out.status,
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn p2_l8_agy_prefix_shim_exec_and_child_environ_cleanse() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // 真子进程 environ 三路：污染父环境后经生成前缀启动 dump 子进程，
        // 子进程 /proc/self/environ 不得残留他引擎变量；父进程环境不被改写。
        let parent_before: Vec<(String, String)> = [
            "CLAUDE_CONFIG_DIR", "CODEX_HOME", "AGY_SHIM_BYPASS", "EDITOR",
        ]
        .iter()
        .map(|k| (k.to_string(), std::env::var(k).unwrap_or_default()))
        .collect();

        let contaminated = |dump_out: &Path, home: &str| -> Vec<(String, String)> {
            vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), home.to_string()),
                ("XDG_RUNTIME_DIR".to_string(), "/fake/xdg".to_string()),
                ("DUMP_OUT".to_string(), dump_out.to_string_lossy().to_string()),
                ("CLAUDE_CONFIG_DIR".to_string(), "/leak/claude".to_string()),
                ("CODEX_HOME".to_string(), "/leak/codex".to_string()),
                ("KIMI_CODE_HOME".to_string(), "/leak/kimi".to_string()),
                ("GROK_HOME".to_string(), "/leak/grok".to_string()),
                ("CLAUDE_SHIM_BYPASS".to_string(), "leak".to_string()),
                ("CODEX_SHIM_BYPASS".to_string(), "leak".to_string()),
                ("AGY_SHIM_BYPASS".to_string(), "leak".to_string()),
                ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(), "leak".to_string()),
                ("AGY_CLI_DISABLE_AUTO_UPDATE".to_string(), "leak".to_string()),
                ("SSH_CONNECTION".to_string(), "leak".to_string()),
                ("EDITOR".to_string(), "leaked".to_string()),
                ("CODINGHUB_EDITOR_DIR".to_string(), "/leak/editor".to_string()),
            ]
        };
        fn env_refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
            v.iter().map(|(k, val)| (k.as_str(), val.as_str())).collect()
        }
        let read_dump = |p: &Path| -> String {
            let raw = std::fs::read(p).expect("dump environ");
            String::from_utf8_lossy(&raw).replace('\0', "\n")
        };

        // 路 a：claude 副本（同引擎重建）。
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let host = dir.path().join("host");
            std::fs::create_dir_all(&host).expect("host");
            let dump = write_dump_script(dir.path());
            let built = build_relaunch_command(&BuildRelaunchParams {
                engine: "claude".to_string(),
                fg_argv: "claude --resume sess-old-xyz".to_string(),
                host_home: Some(host.clone()),
                ..Default::default()
            });
            assert!(built.ok, "{built:?}");
            let cmd = built.cmd.clone().expect("cmd");
            assert!(cmd.contains("env -u CLAUDE_CONFIG_DIR"), "prefix unsets: {cmd}");
            let replaced = replace_binary_token(&cmd, "claude", &dump);
            assert_ne!(replaced, cmd, "binary token replaced: {cmd}");
            let out = dir.path().join("environ-a.txt");
            let envs = contaminated(&out, &host.to_string_lossy());
            let (status, _so, se) = run_bash_with_env(&replaced, &env_refs(&envs));
            assert!(status.success(), "bash road a: {se}");
            let dump_text = read_dump(&out);
            for leak in [
                "CLAUDE_CONFIG_DIR=/leak/claude",
                "CODEX_HOME=/leak/codex",
                "KIMI_CODE_HOME=/leak/kimi",
                "AGY_SHIM_BYPASS=leak",
                "EDITOR=leaked",
            ] {
                assert!(!dump_text.contains(leak), "road a {leak} leaked: {dump_text}");
            }
            assert!(
                dump_text.contains("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false"),
                "road a suggestion off: {dump_text}"
            );
        }
        // 路 b：codex 跨引擎（claude -> codex）前缀带 host HOME/DBUS。
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let host = dir.path().join("host");
            std::fs::create_dir_all(&host).expect("host");
            let dump = write_dump_script(dir.path());
            let built = build_relaunch_command(&BuildRelaunchParams {
                engine: "claude".to_string(),
                launch_engine: Some("codex".to_string()),
                cross_engine: true,
                explicit_agent_choice: true,
                fg_argv: "claude --resume sess-old-xyz".to_string(),
                host_home: Some(host.clone()),
                ..Default::default()
            });
            assert!(built.ok, "{built:?}");
            let cmd = built.cmd.clone().expect("cmd");
            assert!(cmd.contains(&format!("HOME='{}'", host.display())), "cross HOME: {cmd}");
            let replaced = replace_binary_token(&cmd, "codex", &dump);
            assert_ne!(replaced, cmd, "codex token replaced: {cmd}");
            let out = dir.path().join("environ-b.txt");
            let mut envs = contaminated(&out, "/leak/parent-home");
            envs.retain(|(k, _)| k != "XDG_RUNTIME_DIR");
            envs.push(("XDG_RUNTIME_DIR".to_string(), "/fake/xdg".to_string()));
            let (status, _so, se) = run_bash_with_env(&replaced, &env_refs(&envs));
            assert!(status.success(), "bash road b: {se}");
            let dump_text = read_dump(&out);
            for leak in [
                "CLAUDE_CONFIG_DIR=/leak/claude",
                "CODEX_HOME=/leak/codex",
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=leak",
                "AGY_CLI_DISABLE_AUTO_UPDATE=leak",
                "EDITOR=leaked",
            ] {
                assert!(!dump_text.contains(leak), "road b {leak} leaked: {dump_text}");
            }
            assert!(dump_text.contains(&format!("HOME={}", host.display())), "road b HOME: {dump_text}");
            assert!(dump_text.contains("DBUS_SESSION_BUS_ADDRESS=unix:path=/fake/xdg/bus"), "road b DBUS: {dump_text}");
        }
        // 路 c：native opencode（else 分支 env -u 前缀）。
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let host = dir.path().join("host");
            std::fs::create_dir_all(&host).expect("host");
            let dump = write_dump_script(dir.path());
            let built = build_relaunch_command(&BuildRelaunchParams {
                engine: "opencode".to_string(),
                fg_argv: "opencode --session sess-old-xyz".to_string(),
                host_home: Some(host.clone()),
                ..Default::default()
            });
            assert!(built.ok, "{built:?}");
            let cmd = built.cmd.clone().expect("cmd");
            assert!(cmd.starts_with("env -u CLAUDE_CONFIG_DIR"), "opencode prefix: {cmd}");
            let replaced = replace_binary_token(&cmd, "opencode", &dump);
            assert_ne!(replaced, cmd, "opencode token replaced: {cmd}");
            let out = dir.path().join("environ-c.txt");
            let envs = contaminated(&out, "/leak/parent-home");
            let (status, _so, se) = run_bash_with_env(&replaced, &env_refs(&envs));
            assert!(status.success(), "bash road c: {se}");
            let dump_text = read_dump(&out);
            for leak in [
                "CLAUDE_CONFIG_DIR=/leak/claude",
                "CODEX_HOME=/leak/codex",
                "KIMI_CODE_HOME=/leak/kimi",
                "CLAUDE_SHIM_BYPASS=leak",
                "AGY_SHIM_BYPASS=leak",
            ] {
                assert!(!dump_text.contains(leak), "road c {leak} leaked: {dump_text}");
            }
            assert!(dump_text.contains("HOME=/leak/parent-home"), "road c keeps parent HOME: {dump_text}");
        }
        // 父 shell 零污染：测试进程环境未被子进程改写。
        for (k, before) in &parent_before {
            assert_eq!(&std::env::var(k).unwrap_or_default(), before, "parent env {k} mutated");
        }

        // agy 三态前缀真执行（host 默认 / 隔离标签 / 默认账号指针）。
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let host = dir.path().join("host");
            let label = dir.path().join("label-home");
            std::fs::create_dir_all(&host).expect("host");
            std::fs::create_dir_all(&label).expect("label");
            let dump = write_dump_script(dir.path());

            // host 默认：-u 全前置、保留 BYPASS=1、DBUS 指向宿主总线。
            let host_cmd = rebuild_agy_launch_command(&dump.to_string_lossy(), Some(host.to_string_lossy().as_ref()), Some(&host));
            assert!(host_cmd.starts_with("env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE"), "{host_cmd}");
            let out = dir.path().join("agy-host.txt");
            let envs = contaminated(&out, &host.to_string_lossy());
            let (status, _so, se) = run_bash_with_env(&host_cmd, &env_refs(&envs));
            assert!(status.success(), "agy host road: {se}");
            let text = read_dump(&out);
            assert!(text.contains("AGY_SHIM_BYPASS=1"), "{text}");
            assert!(text.contains("DBUS_SESSION_BUS_ADDRESS=unix:path=/fake/xdg/bus"), "{text}");
            assert!(!text.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"), "{text}");
            assert!(!text.contains("AGY_CLI_DISABLE_AUTO_UPDATE"), "{text}");
            assert!(!text.contains("SSH_CONNECTION"), "{text}");

            // 隔离副号：HOME=标签、FORCE=1、DBUS disabled、关自动更新。
            let iso_cmd = rebuild_agy_launch_command(&dump.to_string_lossy(), Some(label.to_string_lossy().as_ref()), Some(&host));
            let out2 = dir.path().join("agy-iso.txt");
            let envs2 = contaminated(&out2, &host.to_string_lossy());
            let (status, _so, se) = run_bash_with_env(&iso_cmd, &env_refs(&envs2));
            assert!(status.success(), "agy iso road: {se}");
            let text2 = read_dump(&out2);
            assert!(text2.contains(&format!("HOME={}", label.display())), "{text2}");
            assert!(text2.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"), "{text2}");
            assert!(text2.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"), "{text2}");
            assert!(text2.contains("AGY_CLI_DISABLE_AUTO_UPDATE=true"), "{text2}");
            assert!(text2.contains("AGY_SHIM_BYPASS=1"), "{text2}");

            // 默认账号指针（apply_host_account_environment revive 版）。
            let pointer = dir.path().join("pointer-home");
            std::fs::create_dir_all(&pointer).expect("pointer");
            write_file(
                &host.join(".agent-panel/antigravity-default-home"),
                &format!("{}\n", pointer.display()),
            );
            let pointed = apply_host_account_environment(
                &dump.to_string_lossy(),
                Some("agy"),
                &host,
                None,
                &test_env(&host),
                None,
            );
            let out3 = dir.path().join("agy-pointer.txt");
            let envs3 = contaminated(&out3, &host.to_string_lossy());
            let (status, _so, se) = run_bash_with_env(&pointed, &env_refs(&envs3));
            assert!(status.success(), "agy pointer road: {se}");
            let text3 = read_dump(&out3);
            assert!(text3.contains(&format!("HOME={}", pointer.display())), "{text3}");
            assert!(!text3.contains(&format!("HOME={}", label.display())), "{text3}");
        }

        // agy-shim.sh 真实执行：假真 agy 在另一 bin 目录 dump 环境。
        {
            let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/agy-shim.sh");
            assert!(shim.exists(), "agy-shim.sh must exist at {}", shim.display());
            let dir = tempfile::tempdir().expect("tempdir");
            let fakebin = dir.path().join("fakebin");
            let host = dir.path().join("host");
            let secondary = dir.path().join("secondary");
            let data_dir = dir.path().join("data");
            for d in [&fakebin, &host, &secondary, &data_dir] {
                std::fs::create_dir_all(d).expect("mkdir");
            }
            let real_agy = fakebin.join("agy");
            write_file(
                &real_agy,
                "#!/bin/sh\nenv > \"$AGY_DUMP_OUT\"\nprintf '%s\\n' \"$@\" > \"$AGY_DUMP_OUT.args\"\n",
            );
            std::fs::set_permissions(&real_agy, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake agy");
            let run_shim = |dump_name: &str, pointer: Option<&Path>, token: bool| -> String {
                // 每次运行重置指针/令牌夹具。
                let pointer_file = data_dir.join("antigravity-default-home");
                match pointer {
                    Some(p) => write_file(&pointer_file, &format!("{}\n", p.display())),
                    None => {
                        let _ = std::fs::remove_file(&pointer_file);
                    }
                }
                let token_file = host
                    .join(".gemini/antigravity-cli/antigravity-oauth-token");
                if token {
                    write_file(&token_file, "fake-token\n");
                } else {
                    let _ = std::fs::remove_file(&token_file);
                }
                let out_path = dir.path().join(dump_name);
                let mut command = std::process::Command::new("bash");
                command.arg(&shim).arg("probe-arg").env_clear()
                    .env("PATH", format!("{}:/usr/bin:/bin", fakebin.display()))
                    .env("HOME", &host)
                    .env("AGENT_PANEL_DATA_DIR", &data_dir)
                    .env("AGY_DUMP_OUT", &out_path)
                    .env("DBUS_SESSION_BUS_ADDRESS", "parent-bus")
                    .env("XDG_RUNTIME_DIR", "/fake/xdg");
                let output = command.output().expect("run agy-shim");
                assert!(
                    output.status.success(),
                    "shim run failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let args = std::fs::read_to_string(out_path.with_extension("args"))
                    .unwrap_or_else(|_| {
                        // with_extension on "dump.txt" style names: fall back to suffix path.
                        std::fs::read_to_string(format!("{}.args", out_path.display()))
                            .expect("args file")
                    });
                assert!(args.contains("probe-arg"), "args forwarded: {args}");
                std::fs::read_to_string(&out_path).expect("shim dump")
            };
            // 无指针无令牌：FORCE_FILE 不导出、DBUS 不改写、HOME 不变。
            let plain = run_shim("dump-plain.txt", None, false);
            assert!(plain.contains(&format!("HOME={}", host.display())), "{plain}");
            assert!(!plain.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE="), "no token export: {plain}");
            assert!(plain.contains("DBUS_SESSION_BUS_ADDRESS=parent-bus"), "DBUS untouched: {plain}");
            // 宿主文件令牌：仅导出 FORCE=1，DBUS 仍不改写。
            let tokened = run_shim("dump-token.txt", None, true);
            assert!(tokened.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"), "{tokened}");
            assert!(tokened.contains("DBUS_SESSION_BUS_ADDRESS=parent-bus"), "host token keeps DBUS: {tokened}");
            assert!(!tokened.contains("AGY_CLI_DISABLE_AUTO_UPDATE"), "host token does not disable updates: {tokened}");
            // 默认账号指针：切换副号 HOME 并三项强制。
            let switched = run_shim("dump-switched.txt", Some(&secondary), false);
            assert!(switched.contains(&format!("HOME={}", secondary.display())), "{switched}");
            assert!(switched.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"), "{switched}");
            assert!(switched.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"), "{switched}");
            assert!(switched.contains("AGY_CLI_DISABLE_AUTO_UPDATE=true"), "{switched}");
        }

        // native 存活 realpath 与旋转/复活按 agy_home 标签重建的 conjunction
        // 纯解析段（真执行段见上）：同前 L7/L2a 断言此处只锁 realpath 存在性。
        {
            let shim = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/agy-shim.sh");
            let canon = std::fs::canonicalize(&shim).expect("canonical shim");
            assert!(canon.ends_with("agy-shim.sh"), "{}", canon.display());
            assert!(canon.is_absolute());
        }
    }
}
