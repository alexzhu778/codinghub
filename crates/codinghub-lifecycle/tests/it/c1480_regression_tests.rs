//! C1480 regression tests for the four core-wiring defects:
//! (1) watchdog terminal matching is exact-term only (never role),
//! (2) detached rotate worker nonce + lock-recorded caller,
//! (3) draft paste-back uses the safe bracketed paste and the
//! stash is deleted only after a confirmed paste, and
//! (4) schedule tick persists its `firing` claim before delivery
//! and surfaces write failures instead of swallowing them.
//! Everything writes only into `tempfile` isolation dirs.

use codinghub_lifecycle::rotate::handoff::restore_stashed_draft_if_any;
use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_exec, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::worker::run_detached_rotate_worker;
use codinghub_lifecycle::rotate::{
    DetachedWorkerReq, LogFn, RotateCaller, RotateDeps, detached_worker_args,
};
use codinghub_lifecycle::schedules::{
    ScheduleDelivery, ScheduleDeliveryResult, UpsertOptions, schedules_file_path,
    tick_project_schedules, upsert_schedule,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    WatchdogDeps, WatchdogTickContext, watchdog_tick,
};
use codinghub_lifecycle::{MailSender, SeatStateSource, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const FIXED_NOW: i64 = 1_700_000_000_000;

fn noop_log() -> LogFn {
    Arc::new(|_, _| {})
}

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

// ---------------------------------------------------------------------------
// Fakes
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeMailSender;

impl MailSender for FakeMailSender {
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

struct StubSeatStateSource;

impl SeatStateSource for StubSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &Path,
    ) -> Result<Vec<Value>, CoreRpcError> {
        Ok(Vec::new())
    }
    fn get_seat_state(&self, _project_root: &Path, _role: &str) -> Result<Option<Value>, CoreRpcError> {
        Ok(None)
    }
}

#[derive(Default)]
struct FakeTerminalIo {
    snapshots: Vec<TerminalSnapshot>,
    writes: Arc<Mutex<Vec<(String, String)>>>,
    starts: Arc<Mutex<usize>>,
    fail_write: Arc<AtomicBool>,
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        // Exact terminal identity only (id / address / name).
        Ok(self
            .snapshots
            .iter()
            .find(|s| {
                s.hc_term == term
                    || s.address.as_deref() == Some(term)
                    || s.name.as_deref() == Some(term)
            })
            .cloned())
    }
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Err(CoreRpcError::internal("no screen".to_string()))
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.writes
            .lock()
            .expect("writes")
            .push((term.to_string(), text.to_string()));
        if self.fail_write.load(Ordering::SeqCst) {
            return Err(CoreRpcError::internal("write_terminal boom".to_string()));
        }
        Ok(())
    }
    fn start_terminal(
        &self,
        _req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        *self.starts.lock().expect("starts") += 1;
        Ok(TerminalStartOutcome::default())
    }
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

fn snapshot(
    role: &str,
    hc_term: &str,
    address: Option<&str>,
    name: Option<&str>,
    labels: BTreeMap<String, String>,
) -> TerminalSnapshot {
    TerminalSnapshot {
        role: role.to_string(),
        name: name.map(str::to_string),
        hc_term: hc_term.to_string(),
        address: address.map(str::to_string),
        engine: "claude".to_string(),
        native_id: Some("sess-x".to_string()),
        live: true,
        state: Some("live".to_string()),
        argv: vec!["claude".to_string()],
        fg_argv: vec!["claude".to_string()],
        labels,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// §1 watchdog: exact terminal match only (never role)
// ---------------------------------------------------------------------------

const ROSTER_WATCHDOG: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-c1480-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-c1480-supervisor | sess-sup | — | — | local | 在岗 | |\n";

#[test]
fn c1480_watchdog_exact_terminal_match_never_role() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    write_file(&root.join("ledger").join("roster.md"), ROSTER_WATCHDOG);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("work").join("runtime")).expect("runtime dir");
    std::fs::create_dir_all(root.join("proc")).expect("proc dir");

    use chrono::TimeZone;
    let now = chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis();
    for role in ["leader", "supervisor"] {
        let path = root.join("work").join("status").join(format!("{role}.md"));
        write_file(&path, "🟢 idle\n");
        let when = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_millis((now - 60_000) as u64);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("status file")
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .expect("set mtime");
    }

    type ObsLog = Arc<Mutex<Vec<(String, bool, bool, Option<String>)>>>;
    let recorded: ObsLog = Arc::default();
    let recorded_c = recorded.clone();
    // The terminal list is machine-wide: this project's leader is
    // present exactly, its supervisor is DEAD, and another project's
    // live supervisor terminal (same role, different exact term) is
    // present. Role matching would falsely credit the dead seat.
    let terminal_io = Arc::new(FakeTerminalIo {
        snapshots: vec![
            snapshot("leader", "t-c1480-leader", Some("addr-leader"), Some("leader-term"), BTreeMap::new()),
            snapshot(
                "supervisor",
                "t-c1480-supervisor-other-project",
                Some("addr-other-supervisor"),
                Some("other-supervisor-term"),
                BTreeMap::new(),
            ),
        ],
        ..Default::default()
    });
    let mut deps = WatchdogDeps::new(
        terminal_io,
        Arc::new(FakeMailSender),
        Arc::new(StubSeatStateSource),
    );
    deps.get_observation = None;
    deps.needs_heal = Some(Arc::new(move |member, g, _root| {
        recorded_c.lock().expect("recorded").push((
            member.role.clone(),
            g.error,
            g.not_found,
            g.state.clone(),
        ));
        false
    }));
    deps.send_typed_fn = Some(Arc::new(|_, _| Some("m1".to_string())));
    deps.hc_core_reachable = Some(Arc::new(|| true));

    let roster_parsed =
        codinghub_project::roster::parse_roster(&root).expect("roster");
    let env = env_map(&[
        ("CODINGHUB_STATE_FOR_WATCHDOG", "legacy"),
        ("WATCHDOG_NOW_MS", &now.to_string()),
        ("HOME", &root.join("home").to_string_lossy()),
    ]);
    let mut ctx = WatchdogTickContext {
        root: root.clone(),
        roster: roster_parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(codinghub_rpc_types::RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    };
    let outcome = watchdog_tick(&mut ctx, &deps);
    let seen = recorded.lock().expect("recorded").clone();

    let supervisor = seen
        .iter()
        .find(|(role, _, _, _)| role == "supervisor")
        .expect("supervisor observation must be probed");
    assert!(
        supervisor.1 && supervisor.2,
        "dead this-project supervisor must be judged dead (error/not_found), got {supervisor:?} (all seen={seen:?})"
    );
    let leader = seen
        .iter()
        .find(|(role, _, _, _)| role == "leader")
        .expect("leader observation must be probed");
    assert!(
        !leader.1 && leader.3.as_deref() == Some("live"),
        "exact-matched live leader must be judged live, got {leader:?}"
    );
    assert_eq!(outcome.healed, 0);
}

// ---------------------------------------------------------------------------
// §2 detached worker nonce + lock-recorded caller
// ---------------------------------------------------------------------------

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

fn rotate_setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    write_file(&root.join("ledger").join("roster.md"), ROSTER_TWO);
    std::fs::create_dir_all(root.join("home").join(".claude")).expect("home");
    std::fs::create_dir_all(root.join("proc-fake")).expect("proc-fake");
    (dir, root)
}

fn rotating_terminal() -> FakeTerminalIo {
    FakeTerminalIo {
        snapshots: vec![snapshot(
            "leader",
            "t-leader",
            Some("addr-leader"),
            Some("leader-term"),
            BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                "rotating".to_string(),
            )]),
        )],
        ..Default::default()
    }
}

fn rotate_deps(root: &Path, terminal: Arc<FakeTerminalIo>) -> RotateDeps {
    let mut deps = RotateDeps::new(terminal, Arc::new(FakeMailSender));
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &root.join("home").to_string_lossy()),
        ("XDG_RUNTIME_DIR", &root.join("home").to_string_lossy()),
    ]);
    deps.now_fn = Some(Arc::new(|| FIXED_NOW));
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.is_pid_alive = Some(Arc::new(|pid: i64, _root: &Path| {
        pid == std::process::id() as i64
    }));
    deps.proc_root = Some(root.join("proc-fake"));
    deps.host_home = Some(root.join("home"));
    deps
}

fn caller_value(role: &str, in_hc: bool) -> Value {
    json!({
        "role": role,
        "inHc": in_hc,
        "position": role,
        "isSubcli": false,
        "isExternal": false,
    })
}

fn write_worker_lock(root: &Path, nonce: Option<&str>, caller: Value) {
    let mut patch = json!({
        "phase": "preparing",
        "pid": std::process::id() as i64,
        "mode": "auto",
        "engine": "claude",
        "startedAt": FIXED_NOW,
        "oldNativeId": "sess-leader",
        "hcTerm": "t-leader",
        "caller": caller,
    });
    if let Some(nonce) = nonce {
        patch["workerNonce"] = json!(nonce);
    }
    rotate_lock::write_rotate_lock(root, "leader", &patch).expect("write lock");
}

fn worker_params(root: &Path, caller: RotateCaller, nonce: Option<&str>) -> CmdParams {
    let (roster, member) = resolve_rotate_context(root, "leader").expect("context");
    CmdParams {
        root: root.to_path_buf(),
        roster,
        member,
        caller,
        opts: CmdOpts::default(),
        worker_nonce: nonce.map(str::to_string),
    }
}

#[test]
fn c1480_worker_correct_nonce_runs_under_lock_caller() {
    // Lock caller = watchdog: auth passes for exec, then the real
    // cmd_exec runs (here it stops at the missing pending QC gate).
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let deps = rotate_deps(&root, terminal.clone());
        write_worker_lock(&root, Some("good-nonce"), caller_value("watchdog", false));
        let params = worker_params(&root, RotateCaller::human(), Some("good-nonce"));
        let err = run_detached_rotate_worker(&params, &deps, &noop_log())
            .expect_err("watchdog caller proceeds into cmd_exec QC gate");
        assert_eq!(err.code, 6, "{err:?}");
        assert!(err.message.contains("质检"), "{}", err.message);
    }
    // Lock caller = a foreign seat (supervisor): the worker must
    // act under THAT caller, not the handed-in `human`, so exec is
    // permission-refused naming the supervisor.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let deps = rotate_deps(&root, terminal.clone());
        write_worker_lock(&root, Some("good-nonce"), caller_value("supervisor", true));
        let params = worker_params(&root, RotateCaller::human(), Some("good-nonce"));
        let err = run_detached_rotate_worker(&params, &deps, &noop_log())
            .expect_err("foreign lock caller must be refused by exec auth");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(
            err.message.contains("supervisor（inHc=true）"),
            "caller must come from the lock: {}",
            err.message
        );
        assert!(!err.message.contains("workerNonce"), "{}", err.message);
    }
}

#[test]
fn c1480_worker_wrong_or_missing_nonce_rejected_before_surgery() {
    // Wrong nonce.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let deps = rotate_deps(&root, terminal.clone());
        write_worker_lock(&root, Some("good-nonce"), caller_value("watchdog", false));
        let params = worker_params(&root, RotateCaller::human(), Some("wrong-nonce"));
        let err = run_detached_rotate_worker(&params, &deps, &noop_log())
            .expect_err("wrong nonce must be rejected");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(err.message.contains("workerNonce"), "{}", err.message);
        assert_eq!(*terminal.starts.lock().expect("starts"), 0, "no surgery may start");
        let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock untouched");
        assert_eq!(lock["workerNonce"], json!("good-nonce"), "owner lock untouched");
    }
    // Missing supplied nonce.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let deps = rotate_deps(&root, terminal.clone());
        write_worker_lock(&root, Some("good-nonce"), caller_value("watchdog", false));
        let params = worker_params(&root, RotateCaller::human(), None);
        let err = run_detached_rotate_worker(&params, &deps, &noop_log())
            .expect_err("missing nonce must be rejected");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(err.message.contains("workerNonce"), "{}", err.message);
        assert_eq!(*terminal.starts.lock().expect("starts"), 0);
    }
    // Lock without any nonce credential.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let deps = rotate_deps(&root, terminal.clone());
        write_worker_lock(&root, None, caller_value("watchdog", false));
        let params = worker_params(&root, RotateCaller::human(), Some("anything"));
        let err = run_detached_rotate_worker(&params, &deps, &noop_log())
            .expect_err("lock without nonce must be rejected");
        assert_eq!(err.code, 4, "{err:?}");
        assert!(err.message.contains("workerNonce"), "{}", err.message);
        assert_eq!(*terminal.starts.lock().expect("starts"), 0);
    }
}

#[test]
fn c1480_cmd_exec_writes_worker_credential_before_spawn() {
    let (_dir, root) = rotate_setup();
    let terminal = Arc::new(rotating_terminal());
    let mut deps = rotate_deps(&root, terminal);
    write_worker_lock(&root, None, json!(null));
    // The initial lock write above carries a placeholder caller;
    // replace it with a plain preparing lock (no credential yet).
    rotate_lock::write_rotate_lock(
        &root,
        "leader",
        &json!({"phase": "preparing", "pid": std::process::id() as i64, "mode": "auto", "engine": "claude", "startedAt": FIXED_NOW, "oldNativeId": "sess-leader", "hcTerm": "t-leader"}),
    )
    .expect("seed lock");
    let pending = codinghub_lifecycle::rotate::handoff::pending_handoff_path(&root, "leader")
        .expect("pending path");
    write_file(&pending, VALID_PENDING);

    let captured: Arc<Mutex<Option<DetachedWorkerReq>>> = Arc::default();
    let spawn_seen: Arc<Mutex<Option<String>>> = Arc::default();
    let captured_c = captured.clone();
    let spawn_seen_c = spawn_seen.clone();
    let root_c = root.clone();
    deps.spawn_detached_worker_fn = Some(Arc::new(move |req: &DetachedWorkerReq| {
        let seen = rotate_lock::read_rotate_lock(&root_c, "leader")
            .and_then(|l| l.get("workerNonce").and_then(Value::as_str).map(str::to_string));
        {
            let mut slot = spawn_seen_c.lock().expect("spawn seen");
            *slot = seen;
        }
        {
            let mut slot = captured_c.lock().expect("captured");
            *slot = Some(req.clone());
        }
        Ok(0)
    }));

    let self_caller = RotateCaller {
        role: "leader".to_string(),
        in_hc: true,
        position: Some("leader".to_string()),
        is_subcli: false,
        is_external: false,
    };
    let params = worker_params(&root, self_caller, None);
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("detached spawn succeeds");
    assert!(outcome.started, "{outcome:?}");

    let req = captured.lock().expect("captured").clone().expect("spawn req");
    let nonce = req.worker_nonce.clone().expect("req nonce minted");
    assert!(!nonce.is_empty());
    assert_eq!(
        spawn_seen.lock().expect("spawn seen").as_deref(),
        Some(nonce.as_str()),
        "nonce must already be in the lock at spawn time"
    );
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(lock["workerNonce"], json!(nonce));
    assert_eq!(lock["caller"]["role"], json!("leader"));
    assert_eq!(lock["caller"]["inHc"], json!(true));
    let args = detached_worker_args(&req);
    let at = args.iter().position(|a| a == "--worker-nonce").expect("nonce arg");
    assert_eq!(args[at + 1], nonce);
}

// ---------------------------------------------------------------------------
// §3 safe bracketed paste + stash deletion only on confirmed paste
// ---------------------------------------------------------------------------

#[test]
fn c1480_paste_no_enter_uses_bracketed_safe_paste() {
    let terminal = Arc::new(FakeTerminalIo::default());
    let writes = terminal.writes.clone();
    let deps = RotateDeps::new(terminal, Arc::new(FakeMailSender));
    let paste = deps.paste_no_enter.clone().expect("default paste wired");
    let out = paste(
        "t-leader",
        "第一行\r\n第二行\u{1b}[31m红字\u{1b}[0m\r第三行\n",
    );
    assert!(out.ok && !out.skipped, "{out:?}");
    let seen = writes.lock().expect("writes").clone();
    assert_eq!(seen.len(), 1, "exactly one gateway write: {seen:?}");
    let payload = &seen[0].1;
    assert_eq!(
        payload,
        "\u{1b}[200~第一行\n第二行[31m红字[0m\n第三行\n\u{1b}[201~",
        "cleaned (ESC stripped, CR normalized) and bracketed, no trailing submit"
    );
    assert!(!payload.contains('\r'), "no bare CR may survive: {payload:?}");
}

#[test]
fn c1480_restore_mail_stash_preserved_on_failure_deleted_on_success() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let stash_dir = root
        .join("work")
        .join("mail")
        .join("leader")
        .join(".stash");
    write_file(&stash_dir.join("c1480stash1.md"), "草稿一\n草稿二");
    write_file(
        &stash_dir.join("c1480stash1.json"),
        &json!({"state": "pending_restore"}).to_string(),
    );
    let terminal = Arc::new(FakeTerminalIo::default());
    let deps = RotateDeps::new(terminal.clone(), Arc::new(FakeMailSender));

    terminal.fail_write.store(true, Ordering::SeqCst);
    let failed = restore_stashed_draft_if_any(&root, "leader", "t-leader", &deps, &noop_log(), None);
    assert!(!failed.restored);
    assert!(stash_dir.join("c1480stash1.md").exists(), "draft preserved on paste failure");
    assert!(stash_dir.join("c1480stash1.json").exists(), "stash meta preserved on paste failure");

    terminal.fail_write.store(false, Ordering::SeqCst);
    let ok = restore_stashed_draft_if_any(&root, "leader", "t-leader", &deps, &noop_log(), None);
    assert!(ok.restored);
    assert!(!stash_dir.join("c1480stash1.md").exists(), "draft deleted only after confirmed paste");
    assert!(!stash_dir.join("c1480stash1.json").exists(), "stash meta deleted after confirmed paste");
}

#[test]
fn c1480_restore_legacy_draft_preserved_on_failure_deleted_on_success() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let stash_path = root
        .join("work")
        .join("handoffs")
        .join("leader")
        .join(".stashed-draft.txt");
    write_file(&stash_path, "旧草稿\n第二行");
    let terminal = Arc::new(FakeTerminalIo::default());
    let deps = RotateDeps::new(terminal.clone(), Arc::new(FakeMailSender));

    terminal.fail_write.store(true, Ordering::SeqCst);
    let failed = restore_stashed_draft_if_any(&root, "leader", "t-leader", &deps, &noop_log(), None);
    assert!(!failed.restored);
    // Restore first migrates the legacy file into a mail stash
    // (content-preserving); on paste failure that底稿 must survive
    // somewhere under .stash/ instead of being lost.
    let stash_dir = root.join("work").join("mail").join("leader").join(".stash");
    let preserved = std::fs::read_dir(&stash_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                .any(|text| text.contains("旧草稿"))
        })
        .unwrap_or(false);
    assert!(preserved, "legacy draft content preserved (as mail stash) on paste failure");

    terminal.fail_write.store(false, Ordering::SeqCst);
    let ok = restore_stashed_draft_if_any(&root, "leader", "t-leader", &deps, &noop_log(), None);
    assert!(ok.restored);
    assert!(!stash_path.exists(), "legacy draft gone after confirmed paste");
    let remaining_md = std::fs::read_dir(&stash_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(remaining_md, 0, "migrated stash deleted only after confirmed paste");
}

// ---------------------------------------------------------------------------
// §4 schedule tick: firing claim before delivery + write failures surface
// ---------------------------------------------------------------------------

fn now_jan15_10am() -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(2026, 1, 15, 10, 0, 0)
        .single()
        .expect("dt")
        .timestamp_millis()
}

fn task_input() -> Value {
    json!({
        "name": "每日简报",
        "to": "leader",
        "message": "请处理今日简报",
        "trigger": {"kind": "daily", "hour": 9, "minute": 30}
    })
}

fn seed_daily_due(root: &Path, tick_now: i64) -> String {
    let created = upsert_schedule(
        root,
        &task_input(),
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

#[cfg(unix)]
fn set_dir_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

#[cfg(unix)]
#[test]
fn c1480_schedule_claim_write_failure_reports_error_and_never_delivers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let id = seed_daily_due(&root, t0);
    let store_dir = schedules_file_path(&root)
        .parent()
        .expect("store parent")
        .to_path_buf();

    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let log_c = log.clone();
    let deliver = move |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
        log_c.lock().expect("log").push(d.signed.clone());
        Ok(ScheduleDeliveryResult {
            mail_id: Some("mail-1".to_string()),
        })
    };

    set_dir_mode(&store_dir, 0o500);
    let outcome = tick_project_schedules(&root, &deliver, t0);
    set_dir_mode(&store_dir, 0o700);
    assert!(outcome.triggered.is_empty(), "{outcome:?}");
    assert_eq!(outcome.errors.len(), 1, "{outcome:?}");
    assert_eq!(outcome.errors[0].id, id);
    assert!(
        outcome.errors[0].message.contains("temp file"),
        "write failure must surface, not be swallowed: {}",
        outcome.errors[0].message
    );
    assert_eq!(log.lock().expect("log").len(), 0, "no delivery without a persisted claim");

    // Writable again: the task was never claimed or delivered, so it fires once.
    let outcome2 = tick_project_schedules(&root, &deliver, t0);
    assert_eq!(outcome2.triggered, vec![id.clone()]);
    assert!(outcome2.errors.is_empty(), "{outcome2:?}");
    assert_eq!(log.lock().expect("log").len(), 1);
    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert!(task.get("firing").is_none(), "claim released after booking: {task}");
}

#[cfg(unix)]
#[test]
fn c1480_schedule_firing_claim_prevents_duplicate_after_bookkeeping_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let t0 = now_jan15_10am();
    let id = seed_daily_due(&root, t0);
    let store_dir = schedules_file_path(&root)
        .parent()
        .expect("store parent")
        .to_path_buf();

    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let log_c = log.clone();
    let store_dir_c = store_dir.clone();
    // The claim lands while writable; delivery then makes the store
    // unwritable so the post-delivery bookkeeping write fails.
    let sabotaging_deliver =
        move |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
            log_c.lock().expect("log").push(d.signed.clone());
            set_dir_mode(&store_dir_c, 0o500);
            Ok(ScheduleDeliveryResult {
                mail_id: Some("mail-1".to_string()),
            })
        };
    let outcome = tick_project_schedules(&root, &sabotaging_deliver, t0);
    set_dir_mode(&store_dir, 0o700);
    assert_eq!(log.lock().expect("log").len(), 1, "delivered exactly once");
    assert!(outcome.triggered.is_empty(), "bookkeeping failed: {outcome:?}");
    assert_eq!(outcome.errors.len(), 1, "{outcome:?}");
    assert_eq!(outcome.errors[0].id, id);
    assert!(
        outcome.errors[0].message.contains("temp file"),
        "bookkeeping write failure must surface: {}",
        outcome.errors[0].message
    );

    let tasks = read_disk_tasks(&root);
    let task = tasks.iter().find(|t| t["id"] == id).expect("task");
    assert_eq!(task["enabled"], json!(true));
    assert!(
        task.get("firing").is_some_and(|v| !v.is_null()),
        "firing claim must remain on disk after the failed bookkeeping write: {task}"
    );

    // Next tick (writable again): the claim suppresses any duplicate delivery.
    let log_c2 = log.clone();
    let plain_deliver =
        move |d: &ScheduleDelivery| -> Result<ScheduleDeliveryResult, MailSendError> {
            log_c2.lock().expect("log").push(d.signed.clone());
            Ok(ScheduleDeliveryResult {
                mail_id: Some("mail-2".to_string()),
            })
        };
    let outcome2 = tick_project_schedules(&root, &plain_deliver, t0);
    assert!(outcome2.triggered.is_empty(), "{outcome2:?}");
    assert!(outcome2.errors.is_empty(), "{outcome2:?}");
    assert_eq!(
        log.lock().expect("log").len(),
        1,
        "at-most-once: no duplicate delivery on the next tick"
    );
}
