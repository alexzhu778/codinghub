//! C1484 regression tests for the three core-flagged
//! `rotate-worker` signal/lock defects:
//! (1) cooperative worker-signal stop (surgery self-finalizes
//! between steps; the signal side only falls back after a timeout,
//! under `catch_unwind`, with an explicit must-exit outcome),
//! (2) worker-credential writes strictly require a valid existing
//! lock (missing/empty/corrupt => `Err`, no residual lock, no
//! detached spawn), and
//! (3) one unified lock-caller parser plus last-writer-wins
//! caller overwrites that clear legacy watchdog markers.
//! Everything writes only into `tempfile` isolation dirs.

use codinghub_lifecycle::rotate::lock as rotate_lock;
use codinghub_lifecycle::rotate::prepare::{
    CmdOpts, CmdParams, cmd_exec, resolve_rotate_context,
};
use codinghub_lifecycle::rotate::surgery::{ExecSurgeryParams, exec_surgery};
use codinghub_lifecycle::rotate::worker::{
    SignalAbortOutcome, WorkerSignalController, await_worker_signal_abort,
    finalize_worker_abort_after_signal_with_timeout, run_detached_rotate_worker_with_signal,
};
use codinghub_lifecycle::rotate::{
    LogFn, RotateCaller, RotateDeps, StopOutcome, read_rotate_lock_caller, rotate_lock_caller,
    write_rotate_lock_caller, write_worker_credential_to_lock,
};
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_rpc_types::CoreRpcError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
// Fakes (mirrors the c1480 regression harness)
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

#[derive(Default)]
struct FakeTerminalIo {
    snapshots: Vec<TerminalSnapshot>,
    starts: Arc<Mutex<usize>>,
    keep_releases: Arc<Mutex<usize>>,
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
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
        let _ = (term, text);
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
    fn set_keep(&self, _term: &str, keep: bool) -> Result<(), CoreRpcError> {
        if !keep {
            *self.keep_releases.lock().expect("keep releases") += 1;
        }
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
// Shared setup
// ---------------------------------------------------------------------------

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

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

fn lock_path(root: &Path) -> PathBuf {
    root.join("work").join("handoffs").join("leader").join(".rotate.lock")
}

fn seed_lock(root: &Path, patch: Value) {
    rotate_lock::write_rotate_lock(root, "leader", &patch).expect("seed lock");
}

fn valid_lock_patch() -> Value {
    json!({
        "phase": "preparing",
        "pid": std::process::id() as i64,
        "mode": "auto",
        "engine": "claude",
        "startedAt": FIXED_NOW,
        "oldNativeId": "sess-leader",
        "hcTerm": "t-leader",
    })
}

// ---------------------------------------------------------------------------
// §1 cooperative worker signal
// ---------------------------------------------------------------------------

#[test]
fn c1484_exec_surgery_cooperative_stop_aborts_before_stop_old() {
    let (_dir, root) = rotate_setup();
    let terminal = Arc::new(rotating_terminal());
    let mut deps = rotate_deps(&root, terminal.clone());
    let controller = Arc::new(WorkerSignalController::new());
    controller.request_stop();
    deps.worker_signal = Some(controller.clone());
    let stop_calls = Arc::new(AtomicUsize::new(0));
    let stop_c = stop_calls.clone();
    deps.stop_engine = Some(Arc::new(move |_term: &str, _pid: Option<i64>| {
        stop_c.fetch_add(1, Ordering::SeqCst);
        StopOutcome {
            ok: true,
            ..Default::default()
        }
    }));
    seed_lock(&root, valid_lock_patch());
    let (roster, member) = resolve_rotate_context(&root, "leader").expect("context");
    let params = ExecSurgeryParams {
        root: root.clone(),
        member,
        lock: valid_lock_patch(),
        hard_fallback: false,
        full_access: true,
        target: None,
        mode: Some("M".to_string()),
        roster: Some(roster),
        resolved_profile: None,
        detached_worker: true,
    };

    let outcome = exec_surgery(&params, &deps, &noop_log());
    assert!(!outcome.ok, "{outcome:?}");
    assert_eq!(outcome.code.as_deref(), Some("worker_signal_abort"), "{outcome:?}");
    assert_eq!(outcome.pre_stop_fail, Some(true), "{outcome:?}");
    assert!(
        outcome
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("worker_signal_abort")),
        "{outcome:?}"
    );
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0, "stop-old must never run");
    assert_eq!(*terminal.starts.lock().expect("starts"), 0, "no relaunch may start");
    assert!(controller.is_done(), "surgery thread set the done flag");
    assert!(!lock_path(&root).exists(), "one cooperative finalization cleared the lock");

    // Exactly-once: a second pass sees the finalization already
    // claimed and stands down without touching the lock again.
    let outcome2 = exec_surgery(&params, &deps, &noop_log());
    assert_eq!(outcome2.code.as_deref(), Some("worker_signal_abort"), "{outcome2:?}");
    assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
    assert!(!lock_path(&root).exists(), "no second lock mutation");
}

#[test]
fn c1484_run_detached_worker_stop_before_dispatch_finalizes_without_surgery() {
    let (_dir, root) = rotate_setup();
    let terminal = Arc::new(rotating_terminal());
    let deps = rotate_deps(&root, terminal.clone());
    let mut patch = valid_lock_patch();
    patch["workerNonce"] = json!("good-nonce");
    patch["caller"] = json!({
        "role": "human", "inHc": false, "position": null,
        "isSubcli": false, "isExternal": false,
    });
    seed_lock(&root, patch);

    let controller = Arc::new(WorkerSignalController::new());
    controller.request_stop();
    // C1490 §II.3: abort releases keep only when this surgery
    // enabled it — note it the way the stop-old path would.
    controller.note_keep_enabled_by_surgery();
    let (roster, member) = resolve_rotate_context(&root, "leader").expect("context");
    let params = CmdParams {
        root: root.clone(),
        roster,
        member,
        caller: RotateCaller::human(),
        opts: CmdOpts::default(),
        worker_nonce: Some("good-nonce".to_string()),
    };
    let err = run_detached_rotate_worker_with_signal(
        &params,
        &deps,
        &noop_log(),
        controller.clone(),
    )
    .expect_err("pre-dispatch stop must refuse the surgery");
    assert_eq!(err.code, 7, "{err:?}");
    assert!(err.message.contains("worker_signal_abort"), "{}", err.message);
    assert!(controller.is_done());
    assert_eq!(*terminal.starts.lock().expect("starts"), 0, "surgery never entered");
    assert_eq!(
        *terminal.keep_releases.lock().expect("keep releases"),
        1,
        "the single finalization released the pane keep exactly once"
    );
    assert!(!lock_path(&root).exists(), "owned lock finalized exactly once");
}

#[test]
fn c1484_worker_signal_timeout_fallback_panic_returns_must_exit() {
    // Timeout + healthy fallback: fallback runs, cleaned reported.
    let controller = WorkerSignalController::new();
    let outcome = await_worker_signal_abort(&controller, Duration::from_millis(20), || true);
    assert_eq!(outcome, SignalAbortOutcome::FallbackFinalized { cleaned: true });
    assert!(outcome.must_exit(), "fallback outcome must instruct exit");
    assert!(controller.is_stop_requested() && controller.is_done());

    // Timeout + panicking fallback: the panic is caught (this test
    // would fail by unwinding if it leaked) and the outcome is an
    // explicit must-exit instruction.
    let controller = WorkerSignalController::new();
    let outcome = await_worker_signal_abort(&controller, Duration::from_millis(20), || {
        panic!("fallback finalize boom");
    });
    assert_eq!(outcome, SignalAbortOutcome::FallbackFailedMustExit);
    assert!(outcome.must_exit(), "panicked fallback must instruct exit");
    assert!(controller.is_stop_requested() && controller.is_done());
}

#[test]
fn c1484_worker_signal_timeout_fallback_finalizes_owned_lock() {
    let (_dir, root) = rotate_setup();
    let terminal = Arc::new(rotating_terminal());
    let deps = rotate_deps(&root, terminal.clone());
    let mut patch = valid_lock_patch();
    patch["phase"] = json!("switching");
    seed_lock(&root, patch);

    // No surgery thread: the controller never finishes, so the
    // signal side falls back after the (injected short) timeout.
    // C1490 §II.3: the signal-side deps carry the shared
    // controller, and keep is released because this surgery
    // enabled it (noted the way stop-old would).
    let controller = Arc::new(WorkerSignalController::new());
    controller.note_keep_enabled_by_surgery();
    let mut deps = deps;
    deps.worker_signal = Some(controller.clone());
    let outcome = finalize_worker_abort_after_signal_with_timeout(
        &controller,
        Duration::from_millis(30),
        &root,
        "leader",
        "t-leader",
        &deps,
        "SIGTERM (test)",
    );
    assert_eq!(outcome, SignalAbortOutcome::FallbackFinalized { cleaned: true });
    assert!(outcome.must_exit());
    assert!(controller.is_stop_requested() && controller.is_done());
    assert_eq!(*terminal.keep_releases.lock().expect("keep releases"), 1);
    assert!(!lock_path(&root).exists(), "fallback cleanup cleared the owned lock");
}

// ---------------------------------------------------------------------------
// §2 strict worker-credential writes
// ---------------------------------------------------------------------------

#[test]
fn c1484_write_worker_credential_rejects_missing_empty_or_corrupt_lock() {
    // Missing lock: Err, and no residual lock file is created.
    {
        let (_dir, root) = rotate_setup();
        let err = write_worker_credential_to_lock(&root, "leader", &RotateCaller::human())
            .expect_err("missing lock must be rejected");
        assert!(!err.message.is_empty());
        assert!(!lock_path(&root).exists(), "no residual lock may be generated");
    }
    // Empty lock: Err, file left byte-identical.
    {
        let (_dir, root) = rotate_setup();
        write_file(&lock_path(&root), "  \n");
        write_worker_credential_to_lock(&root, "leader", &RotateCaller::human())
            .expect_err("empty lock must be rejected");
        assert_eq!(
            std::fs::read_to_string(lock_path(&root)).expect("lock text"),
            "  \n",
            "empty lock must be left untouched"
        );
    }
    // Corrupt JSON: Err, file left byte-identical (never overwritten
    // with a nonce+caller-only residual).
    {
        let (_dir, root) = rotate_setup();
        write_file(&lock_path(&root), "{not json");
        write_worker_credential_to_lock(&root, "leader", &RotateCaller::human())
            .expect_err("corrupt lock must be rejected");
        assert_eq!(
            std::fs::read_to_string(lock_path(&root)).expect("lock text"),
            "{not json",
            "corrupt lock must be left untouched"
        );
        assert!(rotate_lock::read_rotate_lock(&root, "leader").is_none());
    }
    // Valid lock: credential lands in place, identity fields kept.
    {
        let (_dir, root) = rotate_setup();
        seed_lock(&root, valid_lock_patch());
        let nonce =
            write_worker_credential_to_lock(&root, "leader", &RotateCaller::human())
                .expect("valid lock accepts the credential");
        assert!(!nonce.is_empty());
        let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
        assert_eq!(lock["workerNonce"], json!(nonce));
        assert_eq!(lock["caller"]["role"], json!("human"));
        assert_eq!(lock["phase"], json!("preparing"));
        assert_eq!(lock["pid"], json!(std::process::id() as i64));
    }
}

#[test]
fn c1484_cmd_exec_missing_or_corrupt_lock_never_spawns_worker() {
    // Missing lock.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let mut deps = rotate_deps(&root, terminal);
        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let spawn_c = spawn_calls.clone();
        deps.spawn_detached_worker_fn = Some(Arc::new(move |_req| {
            spawn_c.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }));
        let (roster, member) = resolve_rotate_context(&root, "leader").expect("context");
        let params = CmdParams {
            root: root.clone(),
            roster,
            member,
            caller: RotateCaller {
                role: "leader".to_string(),
                in_hc: true,
                position: Some("leader".to_string()),
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            worker_nonce: None,
        };
        let err = cmd_exec(&params, &deps, &noop_log()).expect_err("missing lock must fail");
        assert_eq!(err.code, 5, "{err:?}");
        assert_eq!(spawn_calls.load(Ordering::SeqCst), 0, "no detached process may spawn");
        assert!(!lock_path(&root).exists(), "no residual lock may be generated");
    }
    // Corrupt lock.
    {
        let (_dir, root) = rotate_setup();
        let terminal = Arc::new(rotating_terminal());
        let mut deps = rotate_deps(&root, terminal);
        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let spawn_c = spawn_calls.clone();
        deps.spawn_detached_worker_fn = Some(Arc::new(move |_req| {
            spawn_c.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }));
        write_file(&lock_path(&root), "{corrupt");
        let (roster, member) = resolve_rotate_context(&root, "leader").expect("context");
        let params = CmdParams {
            root: root.clone(),
            roster,
            member,
            caller: RotateCaller {
                role: "leader".to_string(),
                in_hc: true,
                position: Some("leader".to_string()),
                is_subcli: false,
                is_external: false,
            },
            opts: CmdOpts::default(),
            worker_nonce: None,
        };
        let err = cmd_exec(&params, &deps, &noop_log()).expect_err("corrupt lock must fail");
        assert_eq!(spawn_calls.load(Ordering::SeqCst), 0, "no detached process may spawn");
        assert!(
            !lock_path(&root).exists(),
            "pre-surgery cleanup removed the corrupt lock; no residual credential lock remains ({})",
            err.message
        );
    }
}

// ---------------------------------------------------------------------------
// §3 unified lock caller + overwrite clearing
// ---------------------------------------------------------------------------

#[test]
fn c1484_lock_caller_unified_parse_and_overwrite_clears_watchdog_markers() {
    // Historical spellings, pure parser.
    assert_eq!(
        rotate_lock_caller(&json!({"watchdogInternal": true})),
        Some(RotateCaller::watchdog_internal())
    );
    assert_eq!(
        rotate_lock_caller(&json!({"origin": "watchdog"})),
        Some(RotateCaller::watchdog_internal())
    );
    assert_eq!(
        rotate_lock_caller(&json!({"caller": "human"})).map(|c| c.role),
        Some("human".to_string())
    );
    assert_eq!(
        rotate_lock_caller(&json!({"caller": "watchdog"})),
        Some(RotateCaller::watchdog_internal())
    );
    assert_eq!(
        rotate_lock_caller(&json!({
            "caller": {"role": "supervisor", "inHc": true, "position": "supervisor", "isSubcli": false, "isExternal": false}
        }))
        .map(|c| c.role),
        Some("supervisor".to_string())
    );
    // An unparsable caller credential falls through to the legacy
    // marker instead of masking it.
    assert_eq!(
        rotate_lock_caller(&json!({"caller": null, "watchdogInternal": true})),
        Some(RotateCaller::watchdog_internal())
    );
    assert_eq!(rotate_lock_caller(&json!({"pid": 1})), None);

    // File flow: watchdog wrote the lock first (legacy markers +
    // watchdog caller), then a human retry overwrites the caller.
    let (_dir, root) = rotate_setup();
    let mut patch = valid_lock_patch();
    patch["watchdogInternal"] = json!(true);
    patch["origin"] = json!("watchdog");
    patch["caller"] = json!({
        "role": "watchdog", "inHc": false, "position": "watchdog",
        "isSubcli": false, "isExternal": false,
    });
    seed_lock(&root, patch);
    assert_eq!(
        read_rotate_lock_caller(&root, "leader"),
        Some(RotateCaller::watchdog_internal())
    );

    write_rotate_lock_caller(&root, "leader", &RotateCaller::human())
        .expect("human overwrite succeeds");
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert_eq!(lock["caller"]["role"], json!("human"), "later writer wins: {lock}");
    assert!(lock.get("watchdogInternal").is_none(), "stale marker cleared: {lock}");
    assert!(lock.get("origin").is_none(), "stale marker cleared: {lock}");
    assert_eq!(
        read_rotate_lock_caller(&root, "leader").map(|c| c.role),
        Some("human".to_string())
    );
    assert_eq!(
        rotate_lock_caller(&lock).map(|c| c.role),
        Some("human".to_string()),
        "unified parser returns the human identity: {lock}"
    );

    // The worker-credential path applies the same clearing.
    rotate_lock::write_rotate_lock(
        &root,
        "leader",
        &json!({"watchdogInternal": true, "origin": "watchdog"}),
    )
    .expect("re-seed legacy markers");
    let nonce = write_worker_credential_to_lock(&root, "leader", &RotateCaller::human())
        .expect("credential overwrite succeeds");
    let lock = rotate_lock::read_rotate_lock(&root, "leader").expect("lock");
    assert!(!nonce.is_empty());
    assert_eq!(lock["workerNonce"], json!(nonce));
    assert_eq!(lock["caller"]["role"], json!("human"));
    assert!(lock.get("watchdogInternal").is_none(), "marker cleared by credential write: {lock}");
    assert!(lock.get("origin").is_none(), "marker cleared by credential write: {lock}");
}
