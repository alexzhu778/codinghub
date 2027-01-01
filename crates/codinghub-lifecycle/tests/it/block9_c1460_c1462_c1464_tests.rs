//! Stage 185 C1460/C1462/C1464/C1467 integration tests:
//! detached-worker delivery (`mail.systemNow` enqueue-first),
//! surgery terminal double-lock RAII, `rotate.prepare` shout,
//! startup zero-write gating (5s byte-identical tree), the
//! three-required-interface core-mode full tick (revive +
//! overlimit + false-idle knock + working timeout), full_access
//! propagation, queue-read failure honesty, reap env/ledger,
//! trust-box honesty, engines.json corruption, restored-label
//! priority, settingsSave immediate release, profile/in-progress
//! wire codes, started/pid semantics, and plugin output visibility.
//! Everything writes only into `tempfile` isolation dirs.

use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    list_queue_checked, watchdog_tick,
    HealRequest, WatchdogDeps, WatchdogTickContext,
};
use codinghub_lifecycle::{LifecycleService, MailSender, TerminalIo};
use codinghub_project::roster;
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::CoreRpcError;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const T0: i64 = 1_767_243_600_000;

// ---------------------------------------------------------------------------
// Fakes (the three required external interfaces only)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct FakeMailSender {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: Arc<Mutex<Vec<String>>>,
    kick_fail: bool,
}

impl MailSender for FakeMailSender {
    fn send_mail(&self, req: &OutboundMailRequest) -> Result<OutboundMailResult, MailSendError> {
        let mut guard = self.sent.lock().expect("sent");
        guard.push(req.clone());
        Ok(OutboundMailResult {
            mail_id: format!("mail-{}", guard.len()),
        })
    }
    fn read_mail(&self, _req: &ReadMailRequest) -> Result<ReadMailResult, MailSendError> {
        Ok(ReadMailResult::default())
    }
    fn kick_mail(&self, _project_root: &Path, to: &str) -> Result<(), MailSendError> {
        self.kicks.lock().expect("kicks").push(to.to_string());
        if self.kick_fail {
            Err(MailSendError::Transient("kick boom".to_string()))
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct FakeTermState {
    snapshots: Vec<TerminalSnapshot>,
    screens: HashMap<String, String>,
    started: Option<TerminalSnapshot>,
    start_requests: Vec<TerminalStartRequest>,
    writes: Vec<String>,
    stops: Vec<String>,
    labels: Vec<String>,
    keys: Vec<String>,
    gets: Vec<String>,
    lists: usize,
}

#[derive(Default, Clone)]
struct FakeTerminalIo {
    state: Arc<Mutex<FakeTermState>>,
}

impl FakeTerminalIo {
    fn with_snapshots(snapshots: Vec<TerminalSnapshot>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeTermState {
                snapshots,
                ..Default::default()
            })),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeTermState> {
        self.state.lock().expect("fake term")
    }
    fn write_count(&self) -> usize {
        let st = self.lock();
        st.writes.len() + st.stops.len() + st.labels.len() + st.keys.len() + st.start_requests.len()
    }
}

fn snap(
    role: &str,
    hc_term: &str,
    live: bool,
    state: Option<&str>,
    fg_argv: &[&str],
) -> TerminalSnapshot {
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

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        let mut st = self.lock();
        st.lists += 1;
        Ok(st.snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let mut st = self.lock();
        st.gets.push(term.to_string());
        if let Some(started) = &st.started
            && (started.hc_term == term
                || started.address.as_deref() == Some(term)
                || started.name.as_deref() == Some(term)
                || started.role == term)
        {
            return Ok(Some(started.clone()));
        }
        Ok(st
            .snapshots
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
        Ok(self.lock().screens.get(term).cloned().unwrap_or_default())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.lock().writes.push(format!("{term}:{text}"));
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.lock().keys.push(format!("{term}:{key}"));
        Ok(())
    }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        self.lock().labels.push(format!("{term}:{key}={value}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut st = self.lock();
        st.start_requests.push(req.clone());
        let started = TerminalSnapshot {
            role: req.role.clone(),
            name: Some(req.role.clone()),
            hc_term: req.role.clone(),
            address: Some("addr-started".to_string()),
            engine: req.engine.clone().unwrap_or_default(),
            native_id: None,
            live: true,
            state: Some("idle".to_string()),
            status_app: None,
            fg_pid: None,
            pid: None,
            argv: vec!["bash".to_string()],
            fg_argv: vec!["bash".to_string()],
            cwd: req.cwd.clone(),
            labels: req.labels.clone(),
            env: BTreeMap::new(),
        };
        st.started = Some(started.clone());
        Ok(TerminalStartOutcome {
            terminal: Some(started),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.lock().stops.push(term.to_string());
        Ok(())
    }
}

#[derive(Default, Clone)]
struct FakeSeatStateSource {
    records: Arc<Mutex<Vec<Value>>>,
}

impl FakeSeatStateSource {
    fn with_records(records: Vec<Value>) -> Self {
        Self {
            records: Arc::new(Mutex::new(records)),
        }
    }
}

impl codinghub_lifecycle::SeatStateSource for FakeSeatStateSource {
    fn list_seat_states(
        &self,
        _project_root: &Path,
    ) -> Result<Vec<Value>, CoreRpcError> {
        Ok(self.records.lock().expect("records").clone())
    }
    fn get_seat_state(
        &self,
        _project_root: &Path,
        role: &str,
    ) -> Result<Option<Value>, CoreRpcError> {
        let guard = self.records.lock().expect("records");
        Ok(guard
            .iter()
            .find(|r| {
                r.get("seat").and_then(Value::as_str) == Some(role)
                    || r.get("terminal").and_then(Value::as_str) == Some(role)
                    || r.get("role").and_then(Value::as_str) == Some(role)
            })
            .cloned())
    }
}

struct StubSeatStateSource;

impl codinghub_lifecycle::SeatStateSource for StubSeatStateSource {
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

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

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

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn human_caller() -> VerifiedCaller {
    VerifiedCaller {
        seat: None,
        position: None,
        is_host_human: true,
        is_subcli: false,
        subcli_job: None,
        subcli_name: None,
        hc_term: None,
        cwd: PathBuf::from("/tmp/ch185-caller-cwd"),
        project_root: None,
        is_external: false,
        source: "test".to_string(),
        pid: Some(4242),
        lang: Some("zh".to_string()),
    }
}

fn roster_header(full_access: bool) -> String {
    format!(
        "mode: M\nfull_access: {}\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n",
        if full_access { "true" } else { "false" }
    )
}

fn roster_row(name: &str, position: &str, hc_term: &str, native_id: &str, home: &Path) -> String {
    format!(
        "| {name} | {position} | claude | {hc_term} | {native_id} | {home} | — | local | 在岗 | |\n",
        home = home.to_string_lossy()
    )
}

fn snapshot_tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read_dir")
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .expect("rel")
                .to_string_lossy()
                .to_string();
            if path.is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(&path, base, out);
            } else {
                out.push((rel, std::fs::read(&path).expect("read file")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn set_mtime_ms(path: &Path, ms: i64) {
    // Minimal utime via `touch -d` is avoided; use filetime-free trick:
    // rewrite via std File::set_times (stable Rust 1.75+).
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open for utime");
    let ts = std::time::SystemTime::UNIX_EPOCH + Duration::from_millis(ms as u64);
    file.set_times(
        std::fs::FileTimes::new()
            .set_accessed(ts)
            .set_modified(ts),
    )
    .expect("set times");
}

// ---------------------------------------------------------------------------
// C1462: startup hooks zero-write with all switches off (5s)
// ---------------------------------------------------------------------------

#[test]
fn c1462_startup_hooks_zero_writes_when_switches_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    write_file(
        &root.join("work").join("runtime").join("rotate-overlimit.json"),
        r#"{"v":1,"seats":{"leader":{"role":"leader","tier":"require","requireSentAtMs":1,"lastRatio":1.5,"thresholdBytes":100,"lastMeasuredBytes":150,"metricLabel":"x"}}}"#,
    );
    write_file(
        &root.join("work").join("mail").join("leader").join("queue").join("m-held.json"),
        r#"{"id":"m-held","state":"queued","holdReason":"awaiting_rotate","holdSince":1,"from":"peer","to":"leader","body":"held"}"#,
    );
    write_file(
        &root.join("work").join("status").join("leader.md"),
        "🟢 idle\n",
    );
    write_file(
        &root.join("work").join("runtime").join("schedules.json"),
        r#"{"schedules":[]}"#,
    );
    // Stale rotate lock owned by a dead pid.
    write_file(
        &root
            .join("work")
            .join("handoffs")
            .join("leader")
            .join(".rotate.lock"),
        r#"{"pid":987654321,"phase":"switching","mode":"auto","startedAt":1}"#,
    );
    write_file(&root.join("registry.json"), r#"{"version":2,"projects":[]}"#);
    write_file(&root.join("rotate-settings.json"), r#"{}"#);

    let term = FakeTerminalIo::default();
    let mail = FakeMailSender::default();
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(term.clone()),
        Arc::new(mail),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(root.join("registry.json"))
    .with_watchdog_env(HashMap::new());
    assert!(!service.is_watchdog_ticker_enabled());
    assert!(!service.is_schedule_ticker_enabled());

    let before = snapshot_tree(&root);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_outcome = None;
    while Instant::now() < deadline {
        last_outcome = Some(service.run_startup_hooks(&root));
        service.tick_watchdog(&root, false).expect("gated tick");
        service.tick_schedules(&root, false).expect("gated tick");
        std::thread::sleep(Duration::from_millis(100));
    }
    let outcome = last_outcome.expect("hooks ran");
    assert!(!outcome.overlimit_released, "{outcome:?}");
    assert!(!outcome.schedule_ticked, "{outcome:?}");
    assert!(!outcome.registered, "{outcome:?}");
    assert_eq!(outcome.stale_locks_cleared, 0, "{outcome:?}");
    assert!(outcome.skipped.len() >= 2, "{outcome:?}");
    let after = snapshot_tree(&root);
    assert_eq!(before, after, "tree must be byte-identical after 5s gated startup");
    assert_eq!(term.write_count(), 0, "zero terminal writes");
    assert_eq!(term.lock().lists, 0, "terminal never even listed");
}

// ---------------------------------------------------------------------------
// C1460 §1: detached worker enqueue + mail.systemNow, never direct
// ---------------------------------------------------------------------------

fn detached_deliver_setup(
    post: codinghub_lifecycle::rotate::PostInternalFn,
) -> (
    tempfile::TempDir,
    codinghub_lifecycle::rotate::RotateDeps,
    Arc<FakeTerminalIo>,
    Arc<FakeMailSender>,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let term = Arc::new(FakeTerminalIo::default());
    let mail = Arc::new(FakeMailSender::default());
    let mut deps = codinghub_lifecycle::rotate::RotateDeps::new(
        term.clone() as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
    );
    deps.env = env_map(&[("HOME", dir.path().to_string_lossy().as_ref())]);
    deps.post_internal = Some(post);
    // A local-deliver tripwire: detached mode must never call it.
    deps.local_deliver = Some(Arc::new(|_req: &codinghub_lifecycle::rotate::LocalDeliverReq| {
        panic!("detached worker must never local-deliver")
    }));
    (dir, deps, term, mail)
}

#[test]
fn c1460_detached_deliver_fake_core_success() {
    use codinghub_lifecycle::rotate::lock::deliver_system_now_prefer_server;
    use codinghub_lifecycle::rotate::PostInternalOutcome;
    use codinghub_lifecycle::rotate::DeliverCallOpts;
    let seen_body: Arc<Mutex<Value>> = Arc::new(Mutex::new(Value::Null));
    let seen_c = Arc::clone(&seen_body);
    let post: codinghub_lifecycle::rotate::PostInternalFn =
        Arc::new(move |body: &Value, _timeout: i64| {
            *seen_c.lock().expect("seen") = body.clone();
            PostInternalOutcome {
                connected: true,
                status: Some(200),
                body: Some(json!({"ok": true, "id": "srv-1"})),
                error: None,
            }
        });
    let (dir, deps, term, mail) = detached_deliver_setup(post);
    let root = dir.path();
    let opts = DeliverCallOpts {
        from: "rotate".to_string(),
        detached_worker: true,
        session_scoped: true,
        urgent: true,
        ..Default::default()
    };
    let out = deliver_system_now_prefer_server(root, "leader", "WRITE-INSTRUCTION-TEXT", &opts, &deps);
    assert!(out.ok, "{out:?}");
    assert!(out.id.is_some(), "{out:?}");
    // The core saw only InternalSystemNowParams (id, never body text).
    let body = seen_body.lock().expect("seen").clone();
    assert_eq!(body.get("role").and_then(Value::as_str), Some("leader"), "{body}");
    assert!(body.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()), "enqueued id on wire: {body}");
    assert!(body.get("body").is_none(), "no body text on the wire: {body}");
    assert!(body.get("signedText").is_none(), "{body}");
    // Letter enqueued in the office queue before the core call.
    let queue_dir = root.join("work").join("mail").join("leader").join("queue");
    let queued: Vec<_> = std::fs::read_dir(&queue_dir)
        .expect("queue dir")
        .flatten()
        .collect();
    assert_eq!(queued.len(), 1, "enqueued exactly once");
    assert_eq!(term.write_count(), 0, "zero terminal writes");
    assert!(mail.kicks.lock().expect("kicks").is_empty(), "no local kick");
}

#[test]
fn c1460_detached_deliver_unreachable_stays_queued_zero_terminal_writes() {
    use codinghub_lifecycle::rotate::lock::deliver_system_now_prefer_server;
    use codinghub_lifecycle::rotate::PostInternalOutcome;
    use codinghub_lifecycle::rotate::DeliverCallOpts;
    let post: codinghub_lifecycle::rotate::PostInternalFn = Arc::new(|_body, _timeout| {
        PostInternalOutcome {
            connected: false,
            status: None,
            body: None,
            error: Some("ECONNREFUSED".to_string()),
        }
    });
    let (dir, deps, term, mail) = detached_deliver_setup(post);
    let root = dir.path();
    let opts = DeliverCallOpts {
        from: "rotate".to_string(),
        detached_worker: true,
        session_scoped: true,
        urgent: true,
        ..Default::default()
    };
    let out = deliver_system_now_prefer_server(root, "leader", "FIRST-SENTENCE", &opts, &deps);
    assert!(!out.ok, "{out:?}");
    assert_eq!(out.transport.as_deref(), Some("queued"), "{out:?}");
    assert_eq!(out.state.as_deref(), Some("queued"), "{out:?}");
    assert!(out.id.is_some(), "{out:?}");
    let queue_dir = root.join("work").join("mail").join("leader").join("queue");
    let queued: Vec<_> = std::fs::read_dir(&queue_dir)
        .expect("queue dir")
        .flatten()
        .collect();
    assert_eq!(queued.len(), 1, "letter stays queued for the core loop");
    let text = std::fs::read_to_string(queued[0].path()).expect("letter");
    assert!(text.contains("FIRST-SENTENCE"), "{text}");
    assert_eq!(term.write_count(), 0, "zero terminal writes");
    assert!(mail.kicks.lock().expect("kicks").is_empty(), "never kicked locally");
    assert!(mail.sent.lock().expect("sent").is_empty(), "never sent directly");
}

// ---------------------------------------------------------------------------
// C1460 §2: surgery double-lock guard (acquire + panic release)
// ---------------------------------------------------------------------------

#[test]
fn c1460_surgery_guard_acquires_and_releases_on_drop_and_panic() {
    use codinghub_lifecycle::rotate::lock::SurgeryTerminalGuard;
    use codinghub_lifecycle::rotate::{HcResult, RotateDeps};
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_c = Arc::clone(&calls);
    let term = Arc::new(FakeTerminalIo::default());
    let mail = Arc::new(FakeMailSender::default());
    let mut deps = RotateDeps::new(
        term as Arc<dyn TerminalIo>,
        mail as Arc<dyn MailSender>,
    );
    deps.hc = Some(Arc::new(move |args: &[String], _timeout: i64| {
        calls_c.lock().expect("calls").push(args.join(" "));
        HcResult::ok("")
    }));
    deps.now_fn = Some(Arc::new(|| T0));
    // Acquire -> label written; drop -> labels cleared.
    {
        let guard = SurgeryTerminalGuard::acquire(&deps, "t-leader", "leader")
            .expect("guard acquired");
        let seen = calls.lock().expect("calls").clone();
        assert!(
            seen.iter().any(|c| c.contains("codinghub.pty_lock=rotate-surgery")),
            "delivery lock label written: {seen:?}"
        );
        drop(guard);
    }
    let seen = calls.lock().expect("calls").clone();
    assert!(
        seen.iter().any(|c| c.contains("codinghub.pty_lock= ") || c.contains("codinghub.pty_lock=") && !c.contains("rotate-surgery")),
        "release clears the lock label: {seen:?}"
    );
    // Panic unwind also releases.
    calls.lock().expect("calls").clear();
    let deps_c = deps.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = SurgeryTerminalGuard::acquire(&deps_c, "t-leader", "leader")
            .expect("guard acquired");
        panic!("simulated surgery failure");
    }));
    assert!(result.is_err());
    let seen = calls.lock().expect("calls").clone();
    assert!(
        seen.iter().any(|c| c.contains("codinghub.pty_lock=rotate-surgery")),
        "acquired before panic: {seen:?}"
    );
    assert!(
        seen.iter().any(|c| !c.contains("rotate-surgery") && c.contains("codinghub.pty_lock=")),
        "released during unwind: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// C1460 §3: rotate.prepare shout (background, never fails prepare)
// ---------------------------------------------------------------------------

fn poll_queue_letter(root: &Path, role: &str, timeout: Duration) -> Option<String> {
    let queue_dir = root.join("work").join("mail").join(role).join("queue");
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(rd) = std::fs::read_dir(&queue_dir) {
            for entry in rd.flatten() {
                if let Ok(text) = std::fs::read_to_string(entry.path()) {
                    return Some(text);
                }
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn shout_service(
    root: &Path,
    home: &Path,
    post_connected: bool,
    kick_fail: bool,
) -> LifecycleService {
    use codinghub_lifecycle::rotate::{HcResult, PostInternalOutcome, RotateDeps, RotateTermObs};
    let term = Arc::new(FakeTerminalIo::default());
    let mail = Arc::new(FakeMailSender {
        kick_fail,
        ..Default::default()
    });
    let mut deps = RotateDeps::new(
        term.clone() as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
    );
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", home.to_string_lossy().as_ref()),
        ("HC_BIN", "fake-hc"),
    ]);
    deps.hc = Some(Arc::new(|_args: &[String], _t: i64| HcResult::ok("")));
    let obs = RotateTermObs {
        error: false,
        state: Some("live".to_string()),
        labels: BTreeMap::new(),
        pid: Some(4242),
        fg_pid: Some(4242),
        fg_argv: "claude --resume sess-leader".to_string(),
        ..Default::default()
    };
    deps.hc_get = Some(Arc::new(move |_t: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_t: &str| String::new()));
    deps.now_fn = Some(Arc::new(|| T0));
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.poll_ms_fn = Some(Arc::new(|| 1));
    deps.post_internal = Some(Arc::new(move |_body: &Value, _t: i64| {
        if post_connected {
            PostInternalOutcome {
                connected: true,
                status: Some(200),
                body: Some(json!({"ok": true})),
                error: None,
            }
        } else {
            PostInternalOutcome {
                connected: false,
                status: None,
                body: None,
                error: Some("ECONNREFUSED".to_string()),
            }
        }
    }));
    LifecycleService::new(
        root.to_path_buf(),
        root.join("rotate-settings.json"),
        term as Arc<dyn TerminalIo>,
        mail as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    )
    .with_rotate_deps(deps)
}

#[test]
fn c1460_prepare_shout_success_and_failure_never_fail_prepare() {
    use codinghub_rpc_types::RotateActionParams;
    for (post_connected, kick_fail, expect_letter) in [(true, false, true), (false, true, true)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        let mut roster = roster_header(true);
        roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
        write_file(&root.join("ledger").join("roster.md"), &roster);
        std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
        let service = shout_service(&root, &home, post_connected, kick_fail);
        let params = RotateActionParams {
            project_root: Some(root.to_string_lossy().to_string()),
            role: Some("leader".to_string()),
            shout: Some(true),
            ..Default::default()
        };
        let value = service
            .rotate_prepare(Some(&human_caller()), &params)
            .expect("prepare succeeds regardless of shout outcome");
        assert_eq!(value.get("ok"), Some(&json!(true)), "{value}");
        assert_eq!(value.get("shoutQueued"), Some(&json!(true)), "{value}");
        assert_eq!(value.get("shoutBackground"), Some(&json!(true)), "{value}");
        if expect_letter {
            let letter = poll_queue_letter(&root, "leader", Duration::from_secs(3))
                .expect("shout letter enqueued in background");
            assert!(letter.contains("\"from\":\"rotate\"") || letter.contains("rotate"), "{letter}");
        }
    }
}

// ---------------------------------------------------------------------------
// C1467 §1: settingsSave warn-off releases holds immediately
// ---------------------------------------------------------------------------

#[test]
fn c1467_settings_save_warn_off_releases_holds_immediately() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    write_file(
        &root.join("work").join("runtime").join("rotate-overlimit.json"),
        r#"{"v":1,"seats":{"leader":{"role":"leader","position":"leader","tier":"require","requireLetterId":"m-held","requireSentAtMs":100,"lastRatio":1.5,"thresholdBytes":100,"lastMeasuredBytes":150,"metricLabel":"x"}}}"#,
    );
    write_file(
        &root.join("work").join("mail").join("leader").join("queue").join("m-held.json"),
        r#"{"id":"m-held","state":"queued","holdReason":"awaiting_rotate","holdSince":100,"from":"peer","to":"leader","body":"held letter"}"#,
    );
    let registry = root.join("registry.json");
    codinghub_lifecycle::watchdog_daemon::register_project(
        &root.to_string_lossy(),
        Some("M"),
        &registry,
        &env_map(&[("CODINGHUB_TEST", "1")]),
        T0,
    )
    .expect("register");
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_registry_path(registry);

    // Strict validation still rejects unknown keys.
    let bad = service.rotate_settings_save_raw(
        Some(&human_caller()),
        &json!({"settings": {"bogusKey": 1}}),
    );
    assert!(bad.is_err(), "unknown key must be rejected: {bad:?}");

    let saved = service
        .rotate_settings_save_raw(
            Some(&human_caller()),
            &json!({"settings": {"warnEnabled": false}}),
        )
        .expect("save ok");
    assert!(!saved.settings.unwrap().warn_enabled);
    // The held letter was released immediately (hold cleared) and
    // the seat state cleared — no tick in between.
    let letter_text = std::fs::read_to_string(
        root.join("work").join("mail").join("leader").join("queue").join("m-held.json"),
    )
    .expect("letter");
    let letter: Value = serde_json::from_str(&letter_text).expect("letter json");
    assert_ne!(
        letter.get("holdReason").and_then(Value::as_str),
        Some("awaiting_rotate"),
        "hold released immediately: {letter_text}"
    );
    let state_text = std::fs::read_to_string(
        root.join("work").join("runtime").join("rotate-overlimit.json"),
    )
    .expect("state");
    let state: Value = serde_json::from_str(&state_text).expect("state json");
    assert!(
        state.get("seats").and_then(Value::as_object).is_some_and(|s| !s.contains_key("leader")),
        "seat cleared: {state_text}"
    );
}

// ---------------------------------------------------------------------------
// C1464 §7: queue read failure skips the seat, markers preserved
// ---------------------------------------------------------------------------

#[test]
fn c1464_list_queue_checked_err_preserves_unread_markers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    let parsed = roster::parse_roster(&root).expect("roster");
    // Queue path is a regular file: read_dir fails (ENOTDIR) -> returns Err.
    let queue_path = root.join("work").join("mail").join("leader").join("queue");
    write_file(&queue_path, "not a directory");
    let err = list_queue_checked(&root, "leader").expect_err("read failure is an error");
    assert!(!err.is_empty());
    // Genuine empty mailbox (queue dir exists, no letters): returns empty Ok.
    std::fs::remove_file(&queue_path).expect("rm file");
    std::fs::create_dir_all(&queue_path).expect("queue dir");
    let empty = list_queue_checked(&root, "leader").expect("empty queue dir");
    assert!(empty.is_empty());
    let _ = parsed;
}

// ---------------------------------------------------------------------------
// C1464 §9: corrupt engines.json errors (never bundled fallback)
// ---------------------------------------------------------------------------

#[test]
fn c1464_engines_json_corrupt_override_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bad = dir.path().join("engines.json");
    write_file(&bad, "{not json at all");
    let err = codinghub_lifecycle::seat_env::load_engine_specs_with_override(&bad)
        .expect_err("corrupt registry must error");
    assert!(err.contains("engines.json"), "{err}");
    let non_object = dir.path().join("engines-object.json");
    write_file(&non_object, "[1,2,3]");
    assert!(
        codinghub_lifecycle::seat_env::load_engine_specs_with_override(&non_object).is_err(),
        "non-object registry must error"
    );
    // Missing override file also errors (no silent snapshot).
    assert!(
        codinghub_lifecycle::seat_env::load_engine_specs_with_override(
            &dir.path().join("absent.json")
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// C1464 §1/§2: core-mode full tick (only the 3 fakes) + full_access
// ---------------------------------------------------------------------------

fn core_tick_ctx(root: &Path, now: i64, home: &Path) -> WatchdogTickContext {
    let parsed = roster::parse_roster(root).expect("roster");
    let mut env: HashMap<String, String> = HashMap::new();
    // No CODINGHUB_STATE_FOR_WATCHDOG: default mode is `core`.
    env.insert("HOME".to_string(), home.to_string_lossy().to_string());
    WatchdogTickContext {
        root: root.to_path_buf(),
        roster: parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: Some(root.join("rotate-settings.json")),
        rotate_settings_override: None,
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

#[test]
fn c1464_core_mode_full_tick_revive_overlimit_falseidle_workingtimeout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    for (name, term, sess) in [
        ("leader", "t-leader", "sess-leader"),
        ("supdead", "t-supdead", "sess-dead"),
        ("supover", "t-supover", "sess-over"),
        ("supidle", "t-supidle", "sess-idle"),
        ("supwork", "t-supwork", "sess-work"),
    ] {
        let position = if name == "leader" { "leader" } else { "supervisor" };
        roster.push_str(&roster_row(name, position, term, sess, &home));
    }
    write_file(&root.join("ledger").join("roster.md"), &roster);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    // Native transcripts under the fake home (revive + real measure).
    for sess in ["sess-leader", "sess-dead", "sess-idle", "sess-work"] {
        write_file(
            &home
                .join(".claude")
                .join("projects")
                .join("proj")
                .join(format!("{sess}.jsonl")),
            "{}\n",
        );
    }
    // Overlimit seat: >16MB jsonl so the REAL measurement crosses
    // the 16MB claude threshold (ratio > 1.1 require tier).
    write_bytes(
        &home
            .join(".claude")
            .join("projects")
            .join("proj")
            .join("sess-over.jsonl"),
        &vec![b'x'; 17 * 1024 * 1024],
    );
    // False-idle seat: busy heartbeat 2h stale.
    write_file(
        &root.join("work").join("status").join("supidle.md"),
        "🟡 working on the task\n",
    );
    set_mtime_ms(
        &root.join("work").join("status").join("supidle.md"),
        T0 - 2 * 3_600_000,
    );
    write_file(
        &root.join("work").join("status").join("supwork.md"),
        "🟡 working on the task\n",
    );
    set_mtime_ms(
        &root.join("work").join("status").join("supwork.md"),
        T0 - 3 * 3_600_000,
    );
    write_file(
        &root.join("work").join("status").join("leader.md"),
        "🟢 idle\n",
    );
    set_mtime_ms(&root.join("work").join("status").join("leader.md"), T0 - 60_000);

    let snapshots = vec![
        snap("leader", "t-leader", true, Some("idle"), &["claude", "--resume", "sess-leader"]),
        snap("supdead", "t-supdead", false, Some("dead"), &[]),
        snap("supover", "t-supover", true, Some("idle"), &["claude", "--resume", "sess-over"]),
        snap("supidle", "t-supidle", true, Some("idle"), &["claude", "--resume", "sess-idle"]),
        snap("supwork", "t-supwork", true, Some("working"), &["claude", "--resume", "sess-work"]),
    ];
    let term = FakeTerminalIo::with_snapshots(snapshots);
    term.lock().screens.insert("addr-t-supidle".into(), "────────\n❯ \n────────\n".into());
    term.lock().screens.insert("addr-t-supwork".into(), "────────\n❯ \n────────\n".into());
    // supwork snapshot needs a working fg state for the legacy probe.
    {
        let mut st = term.lock();
        if let Some(s) = st.snapshots.iter_mut().find(|s| s.role == "supwork") {
            s.state = Some("working".to_string());
        }
    }
    let mail = FakeMailSender::default();
    let source = FakeSeatStateSource::with_records(vec![
        json!({"seat": "leader", "terminal": "t-leader", "state": "idle", "probeTier": "ok"}),
        json!({"seat": "supover", "terminal": "t-supover", "state": "idle", "probeTier": "ok"}),
        json!({"seat": "supidle", "terminal": "t-supidle", "state": "idle", "probeTier": "ok"}),
        json!({"seat": "supwork", "terminal": "t-supwork", "state": "working", "probeTier": "ok", "stateSinceMs": T0 - 3 * 3_600_000}),
    ]);
    // Only the three required external interfaces are faked; every
    // other capability is the library's real default assembly.
    let deps = WatchdogDeps::new(
        Arc::new(term.clone()) as Arc<dyn TerminalIo>,
        Arc::new(mail.clone()) as Arc<dyn MailSender>,
        Arc::new(source),
    );
    let mut ctx = core_tick_ctx(&root, T0, &home);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    assert!(!outcome.hc_core_down, "core mode must not short-circuit: {:?}", outcome.ledger.events);
    // 1) Seat death revived through the real heal path.
    assert!(outcome.healed >= 1, "healed={} events={:?}", outcome.healed, outcome.ledger.events);
    assert!(
        term.lock().start_requests.iter().any(|r| r.role == "supdead"),
        "revive start issued for supdead"
    );
    // 2) Overlimit reminder sent to the over-threshold seat.
    let sent = mail.sent.lock().expect("sent").clone();
    assert!(
        sent.iter().any(|m| m.to == "supover"),
        "overlimit letter to supover: {sent:?}"
    );
    // 3) False-idle transient terminal knock to supidle (Stage 205: 0 mail).
    let writes = term.lock().writes.clone();
    let keys = term.lock().keys.clone();
    assert!(
        writes.iter().any(|w| w.starts_with("t-supidle:"))
            && keys.iter().any(|k| k == "t-supidle:enter")
            && !sent.iter().any(|m| m.to == "supidle"),
        "false-idle terminal knock to supidle: writes={writes:?} keys={keys:?} sent={sent:?}"
    );
    // 4) Working-timeout transient terminal knock to supwork (Stage 205: 0 mail).
    assert!(
        writes.iter().any(|w| w.starts_with("t-supwork:"))
            && keys.iter().any(|k| k == "t-supwork:enter")
            && !sent.iter().any(|m| m.to == "supwork"),
        "working-timeout terminal knock to supwork: writes={writes:?} keys={keys:?} sent={sent:?}"
    );
    let ledger_text = outcome.ledger.events.join("\n");
    assert!(ledger_text.contains("复活") || ledger_text.contains("自愈"), "{ledger_text}");
}

#[test]
fn c1464_full_access_false_project_heals_without_full_flags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(false);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    write_file(
        &home
            .join(".claude")
            .join("projects")
            .join("proj")
            .join("sess-leader.jsonl"),
        "{}\n",
    );
    let term = FakeTerminalIo::with_snapshots(vec![
        snap("leader", "t-leader", false, Some("dead"), &[]),
    ]);
    let mail = FakeMailSender::default();
    let deps = WatchdogDeps::new(
        Arc::new(term.clone()) as Arc<dyn TerminalIo>,
        Arc::new(mail) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    let mut ctx = core_tick_ctx(&root, T0, &home);
    // legacy mode keeps this focused on heal wiring (core records absent).
    ctx.env.insert(
        "CODINGHUB_STATE_FOR_WATCHDOG".to_string(),
        "legacy".to_string(),
    );
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    assert_eq!(outcome.healed, 1, "events: {:?}", outcome.ledger.events);
    let writes = term.lock().writes.clone();
    let joined = writes.join("\n");
    assert!(joined.contains("--resume sess-leader"), "resume sent: {joined}");
    assert!(
        !joined.contains("--dangerously-skip-permissions"),
        "full_access:false must not launch with full-access flags: {joined}"
    );
}

#[test]
fn c1464_heal_request_captures_roster_fields_and_log_drains_to_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(false);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let term = FakeTerminalIo::with_snapshots(vec![
        snap("leader", "t-leader", false, Some("dead"), &[]),
    ]);
    let captured: Arc<Mutex<Option<HealRequest>>> = Arc::new(Mutex::new(None));
    let captured_c = Arc::clone(&captured);
    let mut deps = WatchdogDeps::new(
        Arc::new(term) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    deps.heal = Some(Arc::new(move |req: &HealRequest| {
        if let Some(sink) = &req.log_sink {
            sink.lock()
                .expect("sink")
                .push(("heal吞日志".to_string(), "detail-x".to_string()));
        }
        *captured_c.lock().expect("captured") = Some(req.clone());
        codinghub_lifecycle::watchdog::HealOutcome {
            ok: false,
            reason: Some("down".to_string()),
            ..Default::default()
        }
    }));
    let mut ctx = core_tick_ctx(&root, T0, &home);
    ctx.env.insert(
        "CODINGHUB_STATE_FOR_WATCHDOG".to_string(),
        "legacy".to_string(),
    );
    ctx.env.insert("MARKER_ENV".to_string(), "present".to_string());
    let proc_root = ctx.proc_root.clone();
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    let req = captured.lock().expect("captured").clone().expect("heal called");
    assert!(!req.full_access, "roster full_access:false forwarded");
    assert!(req.seat_envs.is_some(), "seat_envs forwarded");
    assert_eq!(req.env.as_ref().and_then(|e| e.get("MARKER_ENV")).map(String::as_str), Some("present"));
    assert_eq!(req.proc_root, proc_root);
    assert!(req.log_sink.is_some());
    let events = outcome.ledger.events.join("\n");
    assert!(events.contains("heal吞日志"), "heal log drained into ledger: {events}");
}

// ---------------------------------------------------------------------------
// C1464 §10: trust-box honesty + reap env/ledger (§8)
// ---------------------------------------------------------------------------

fn trust_tick(send_ok: bool) -> (String, Value, usize) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let mut blocked = snap("leader", "t-leader", true, Some("blocked"), &["claude"]);
    blocked.env.insert("statusMsg".to_string(), "Do you trust the files in this folder?".to_string());
    let term = FakeTerminalIo::with_snapshots(vec![blocked]);
    let mut deps = WatchdogDeps::new(
        Arc::new(term) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    let key_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let key_hits_cb = Arc::clone(&key_hits);
    deps.send_keys = Some(Arc::new(move |_term: &str, _key: &str| {
        key_hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        send_ok
    }));
    let mut ctx = core_tick_ctx(&root, T0, &home);
    ctx.env.insert(
        "CODINGHUB_STATE_FOR_WATCHDOG".to_string(),
        "legacy".to_string(),
    );
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    let member_state = outcome.ledger.machine["members"]["leader"].clone();
    drop(dir);
    (outcome.ledger.events.join("\n"), member_state, key_hits.load(std::sync::atomic::Ordering::SeqCst))
}

#[test]
fn c1464_trust_box_failure_not_booked_answered_and_success_booked() {
    let (events, st, hits) = trust_tick(true);
    assert_eq!(hits, 0, "trust prompt must send zero keys");
    assert!(events.contains("blocked（权限框等人）"), "{events}");
    assert!(!events.contains("信任框自动应答"), "{events}");
    assert_eq!(st.get("bl"), Some(&json!(true)), "{st}");
    assert!(st.get("trustTried").is_none(), "{st}");
}

#[test]
fn c1464_reap_receives_real_env_and_timeout_and_errors_hit_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    std::fs::create_dir_all(root.join("work").join("status")).expect("status");
    std::fs::create_dir_all(root.join("work").join("subcli").join("jobs")).expect("jobs");
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let term = FakeTerminalIo::with_snapshots(vec![
        snap("leader", "t-leader", true, Some("idle"), &["claude", "--resume", "sess-leader"]),
    ]);
    let captured: Arc<Mutex<Option<(bool, i64)>>> = Arc::new(Mutex::new(None));
    let captured_c = Arc::clone(&captured);
    let mut deps = WatchdogDeps::new(
        Arc::new(term) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    deps.reap = Some(Arc::new(move |_root: &Path, _now: i64, env: &BTreeMap<String, String>, timeout: i64| {
        *captured_c.lock().expect("captured") =
            Some((env.get("REAP_MARKER").map(String::as_str) == Some("yes"), timeout));
        Err("reap boom".to_string())
    }));
    let mut ctx = core_tick_ctx(&root, T0, &home);
    ctx.env.insert(
        "CODINGHUB_STATE_FOR_WATCHDOG".to_string(),
        "legacy".to_string(),
    );
    ctx.env.insert("REAP_MARKER".to_string(), "yes".to_string());
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    assert_eq!(
        *captured.lock().expect("captured"),
        Some((true, 15_000)),
        "reap received real env + 15s budget"
    );
    let events = outcome.ledger.events.join("\n");
    assert!(events.contains("subcli reap 失败"), "reap error ledgered: {events}");
    assert!(events.contains("reap boom"), "{events}");
}

// ---------------------------------------------------------------------------
// C1464 §5/§10: restored labels overwrite; roster rewrite honesty
// ---------------------------------------------------------------------------

fn heal_scenario(root: &Path, obs_labels: BTreeMap<String, String>, roster_text: &str) -> (codinghub_lifecycle::revive::HealOutcome, Arc<FakeTerminalIo>) {
    use codinghub_lifecycle::revive::{HealContext, ReviveMemberObs};
    use codinghub_lifecycle::watchdog::TerminalObservation;
    let root = root.to_path_buf();
    let home = root.join("home");
    // Restored seat-env dirs must exist on disk (heal refuses
    // missing account dirs before any label work).
    std::fs::create_dir_all(home.join("new-account-home")).expect("new account home");
    std::fs::create_dir_all(home.join("new-instance-dir")).expect("new instance dir");
    write_file(&home.join("new-instance-dir").join("run-session.sh"), "#!/bin/bash\n");
    write_file(&root.join("ledger").join("roster.md"), roster_text);
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let fake = Arc::new(FakeTerminalIo::default());
    // get_terminal sequence: bash (new shell poll) -> claude working.
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = Arc::clone(&calls);
    {
        let mut st = fake.lock();
        st.snapshots = vec![snap("leader", "t-leader", false, Some("dead"), &[])];
    }
    let mut ctx = HealContext::new(fake.clone() as Arc<dyn TerminalIo>, true);
    ctx.root = root.clone();
    let member = roster::parse_roster(&root)
        .ok()
        .and_then(|r| r.members.into_iter().find(|m| m.role == "leader"))
        .unwrap_or_else(|| roster::RosterMember {
            role: "leader".to_string(),
            name: "leader".to_string(),
            position: "leader".to_string(),
            engine: Some("claude".to_string()),
            hc_term: Some("t-leader".to_string()),
            native_id: Some("sess-leader".to_string()),
            home: Some(home.to_string_lossy().to_string()),
            ..Default::default()
        });
    ctx.members = vec![member.clone()];
    ctx.env = Some(env_map(&[("HOME", home.to_string_lossy().as_ref()), ("CODINGHUB_TEST", "1")]));
    ctx.home_dir = Some(home.clone());
    ctx.proc_root = root.join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.resolve_runtime = Some(Arc::new(|_, _, _| codinghub_lifecycle::revive::RuntimeOverride {
        reason: Some("unreadable".to_string()),
        ..Default::default()
    }));
    ctx.list_corpses = Some(Arc::new(Vec::new));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    ctx.seat_env_sync = Some(true);
    ctx.seat_envs = Some(vec![roster::SeatEnv {
        name: "leader".to_string(),
        engine: "claude".to_string(),
        native_id: "sess-leader".to_string(),
        account_home: Some(home.join("new-account-home").to_string_lossy().to_string()),
        instance_dir: Some(home.join("new-instance-dir").to_string_lossy().to_string()),
    }]);
    ctx.get_terminal = Some(Arc::new(move |_term: &str| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        let mut g = TerminalObservation {
            error: false,
            not_found: false,
            state: Some("live".to_string()),
            status_present: *n > 1,
            status_state: if *n > 1 { Some("working".to_string()) } else { None },
            status_msg: String::new(),
            status_app: None,
            status_ms: None,
            labels: BTreeMap::new(),
            fg_pid: Some(555),
            pid: Some(555),
            cwd: None,
            argv: Vec::new(),
            fg_argv: if *n > 1 {
                vec!["claude".to_string()]
            } else {
                vec!["bash".to_string()]
            },
            address: None,
            name: None,
            screen: None,
        };
        g.fg_pid = Some(555);
        Some(g)
    }));
    let obs = ReviveMemberObs {
        member,
        g: TerminalObservation {
            error: true,
            not_found: false,
            state: Some("dead".to_string()),
            status_present: false,
            status_state: None,
            status_msg: String::new(),
            status_app: None,
            status_ms: None,
            labels: obs_labels,
            fg_pid: None,
            pid: None,
            cwd: None,
            argv: Vec::new(),
            fg_argv: Vec::new(),
            address: None,
            name: None,
            screen: None,
        },
        core_seat_state: None,
        resume_runtime: None,
    };
    let outcome = codinghub_lifecycle::revive::heal_member(&obs, &ctx).expect("heal runs");
    (outcome, fake)
}

#[test]
fn c1464_restored_labels_overwrite_stale_terminal_labels() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    let mut labels = BTreeMap::new();
    let old_inst = home.join("old-instance-dir").to_string_lossy().to_string();
    std::fs::create_dir_all(home.join("old-instance-dir")).expect("old instance dir");
    std::fs::create_dir_all(home.join("old-account-home")).expect("old account home");
    labels.insert(
        "agent_panel.account_home".to_string(),
        home.join("old-account-home").to_string_lossy().to_string(),
    );
    labels.insert("agent_panel.instance_dir".to_string(), old_inst);
    labels.insert("codinghub.agy_home".to_string(), "/old-agy".to_string());
    let (outcome, fake) = heal_scenario(&root, labels, &roster);
    assert!(outcome.ok, "{outcome:?}");
    let req = fake
        .lock()
        .start_requests
        .first()
        .cloned()
        .expect("start issued");
    assert_eq!(
        req.labels.get("agent_panel.instance_dir").map(String::as_str),
        Some(home.join("new-instance-dir").to_string_lossy().as_ref() as &str),
        "restored instance dir must overwrite stale label: {:?}",
        req.labels
    );
}

#[test]
fn c1464_roster_rewrite_failure_never_booked_healed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    // Roster without the leader row: the hcTerm rewrite cannot match.
    let roster_text = format!(
        "{}\n| human | human | — | — | — | — | — | local | — | |\n",
        roster_header(true)
    );
    let (outcome, _fake) = heal_scenario(&root, BTreeMap::new(), &roster_text);
    assert!(!outcome.ok, "rewrite failure must not book healed: {outcome:?}");
    assert_eq!(outcome.reason, "roster_rewrite_failed", "{outcome:?}");
    assert!(outcome.detail.contains("未记已恢复"), "{outcome:?}");
    let _ = home;
}

// ---------------------------------------------------------------------------
// C1467 §2: profile_not_found (no-touch) / rotate_in_progress / started
// ---------------------------------------------------------------------------

type CallLog = Arc<Mutex<Vec<String>>>;

const VALID_PENDING: &str = "# 交接草稿\n\n## 目标与精确断点\n接下来继续修复任务：把门禁补齐。\n\n## 偏好与约定\n偏好：先验证再动手。\n\n## 已改与验证现状\n已修改文件并验证现状通过。\n";

fn rotate_obs_old() -> codinghub_lifecycle::rotate::RotateTermObs {
    use codinghub_lifecycle::rotate::RotateTermObs;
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

fn rotate_deps(home: &Path, calls: &CallLog) -> codinghub_lifecycle::rotate::RotateDeps {
    use codinghub_lifecycle::rotate::{HcResult, RotateDeps};
    let calls_hc = Arc::clone(calls);
    let mut deps = RotateDeps::new(
        Arc::new(FakeTerminalIo::default()) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender::default()) as Arc<dyn MailSender>,
    );
    deps.env = env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", home.to_string_lossy().as_ref()),
        ("HC_BIN", "fake-hc"),
        ("ROTATE_POLL_MS", "1"),
    ]);
    deps.hc = Some(Arc::new(move |args: &[String], _t: i64| {
        calls_hc.lock().expect("calls").push(format!("hc:{}", args.join(" ")));
        HcResult::ok("")
    }));
    let obs = rotate_obs_old();
    deps.hc_get = Some(Arc::new(move |_t: &str| obs.clone()));
    deps.hc_read = Some(Arc::new(|_t: &str| String::new()));
    deps.now_fn = Some(Arc::new(|| T0));
    deps.sleep_fn = Some(Arc::new(|_| {}));
    deps.poll_ms_fn = Some(Arc::new(|| 1));
    deps.signal_pid = Some(Arc::new(|_, _| false));
    deps.is_pid_alive = Some(Arc::new(|pid: i64, _r: &Path| pid == std::process::id() as i64));
    deps.proc_root = Some(home.join("proc-fake"));
    deps.host_home = Some(home.to_path_buf());
    deps
}

fn cmd_params(
    root: &Path,
    caller: codinghub_lifecycle::rotate::RotateCaller,
    opts: codinghub_lifecycle::rotate::prepare::CmdOpts,
) -> codinghub_lifecycle::rotate::prepare::CmdParams {
    use codinghub_lifecycle::rotate::prepare::resolve_rotate_context;
    let (roster, member) = resolve_rotate_context(root, "leader").expect("context");
    codinghub_lifecycle::rotate::prepare::CmdParams {
        root: root.to_path_buf(),
        roster,
        member,
        caller,
        opts,
        worker_nonce: None,
    }
}

fn noop_log() -> codinghub_lifecycle::rotate::LogFn {
    Arc::new(|_, _| {})
}

#[test]
fn c1467_profile_not_found_rejects_before_touching_anything() {
    use codinghub_lifecycle::rotate::prepare::{cmd_force, cmd_prepare};
    use codinghub_lifecycle::rotate::prepare::CmdOpts;
    use codinghub_lifecycle::rotate::RotateCaller;
    for verb in ["prepare", "force"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("proj");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
        let mut roster = roster_header(true);
        roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
        write_file(&root.join("ledger").join("roster.md"), &roster);
        let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
        let deps = rotate_deps(&home, &calls);
        let params = cmd_params(
            &root,
            RotateCaller::human(),
            CmdOpts {
                profile: Some("no-such-profile-xyz".to_string()),
                ..Default::default()
            },
        );
        let err = if verb == "prepare" {
            cmd_prepare(&params, &deps, &noop_log()).expect_err("prepare profile rejected")
        } else {
            cmd_force(&params, &deps, &noop_log()).expect_err("force profile rejected")
        };
        assert_eq!(err.code, 2, "{verb}: {err:?}");
        assert_eq!(
            err.wire_code.as_deref(),
            Some("profile_not_found"),
            "{verb}: {err:?}"
        );
        // Nothing touched: no lock, no handoff dir, no label/stop calls.
        assert!(
            !root
                .join("work")
                .join("handoffs")
                .join("leader")
                .join(".rotate.lock")
                .exists(),
            "{verb}: lock must not be created"
        );
        assert!(
            !root.join("work").join("handoffs").join("leader").exists(),
            "{verb}: handoff dir must not be created"
        );
        let seen = calls.lock().expect("calls").clone();
        assert!(
            !seen.iter().any(|c| c.contains("label") || c.contains("kill") || c.contains("send")),
            "{verb}: no terminal mutation calls: {seen:?}"
        );
    }
}

#[test]
fn c1467_rotate_in_progress_when_surgery_already_running() {
    use codinghub_lifecycle::rotate::prepare::cmd_prepare;
    use codinghub_lifecycle::rotate::prepare::CmdOpts;
    use codinghub_lifecycle::rotate::RotateCaller;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    // Real live child process as the running surgery owner.
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("sleep child");
    let child_pid = child.id() as i64;
    codinghub_lifecycle::rotate::lock::write_rotate_lock(
        &root,
        "leader",
        &json!({"pid": child_pid, "phase": "preparing", "mode": "auto", "startedAt": T0}),
    )
    .expect("lock");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = rotate_deps(&home, &calls);
    let child_pid_c = child_pid;
    deps.is_pid_alive = Some(Arc::new(move |pid: i64, _r: &Path| pid == child_pid_c));
    deps.proc_root = Some(root.join("proc"));
    std::fs::create_dir_all(root.join("proc")).expect("proc");
    let params = cmd_params(&root, RotateCaller::human(), CmdOpts::default());
    let err = cmd_prepare(&params, &deps, &noop_log()).expect_err("second prepare refused");
    assert_eq!(err.wire_code.as_deref(), Some("rotate_in_progress"), "{err:?}");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn c1467_started_and_pid_only_after_real_detached_spawn() {
    use codinghub_lifecycle::rotate::prepare::cmd_exec;
    use codinghub_lifecycle::rotate::prepare::CmdOpts;
    use codinghub_lifecycle::rotate::RotateCaller;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".claude")).expect("home .claude");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let mut deps = rotate_deps(&home, &calls);
    deps.proc_root = Some(PathBuf::from("/proc"));
    let children: Arc<Mutex<Vec<std::process::Child>>> = Arc::new(Mutex::new(Vec::new()));
    let children_c = Arc::clone(&children);
    deps.spawn_detached_worker_fn = Some(Arc::new(
        move |req: &codinghub_lifecycle::rotate::DetachedWorkerReq| {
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
            // identity (the launcher never writes the pid back).
            let _ = codinghub_lifecycle::rotate::lock::mark_worker_adopted(
                &req.root,
                &req.role,
                req.worker_nonce.as_deref().unwrap_or(""),
                codinghub_lifecycle::traits::now_ms(),
            );
            let _ = codinghub_lifecycle::rotate::lock::write_rotate_lock(
                &req.root,
                &req.role,
                &json!({"pid": pid}),
            );
            Ok(pid)
        },
    ));
    codinghub_lifecycle::rotate::lock::write_rotate_lock(
        &root,
        "leader",
        &json!({"pid": std::process::id() as i64, "phase": "preparing", "mode": "auto", "startedAt": T0, "hcTerm": "t-leader", "engine": "claude", "oldNativeId": "sess-leader"}),
    )
    .expect("lock");
    write_file(
        &root
            .join("work")
            .join("handoffs")
            .join("leader")
            .join(".pending-handoff.md"),
        VALID_PENDING,
    );
    let params = cmd_params(&root, RotateCaller::human(), CmdOpts::default());
    let outcome = cmd_exec(&params, &deps, &noop_log()).expect("detached exec spawns");
    assert!(outcome.started, "started must be true after a real spawn: {outcome:?}");
    let pid = outcome.pid.expect("real child pid");
    assert!(pid > 0 && pid != std::process::id() as i64, "{pid}");
    let lock = codinghub_lifecycle::rotate::lock::read_rotate_lock(&root, "leader")
        .expect("lock present");
    assert_eq!(lock.get("pid").and_then(Value::as_i64), Some(pid));
    for child in children.lock().expect("children").iter_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ---------------------------------------------------------------------------
// C1464 §12: plugin takeover output visible via formal entries
// ---------------------------------------------------------------------------

#[test]
fn c1464_plugin_takeover_output_visible_via_tick_start_stop() {
    use codinghub_rpc_types::{WatchdogStartParams, WatchdogStopParams, WatchdogTickParams};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    std::fs::create_dir_all(&root).expect("root");
    let mut roster = roster_header(true);
    roster.push_str(&roster_row("leader", "leader", "t-leader", "sess-leader", &home));
    write_file(&root.join("ledger").join("roster.md"), &roster);
    let plugins_dir = dir.path().join("plugins");
    write_file(&plugins_dir.join("plugins.conf"), "plugin_alpha=1\n");
    write_file(
        &plugins_dir.join("alpha").join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"alpha","switchKey":"plugin_alpha","overrides":{"watchdog":"hook.sh"}}"#,
    );
    let hook_path = plugins_dir.join("alpha").join("hook.sh");
    write_file(
        &hook_path,
        "#!/bin/sh\nprintf 'OUT-MARKER\\n'\nprintf 'ERR-MARKER\\n' >&2\nexit 0\n",
    );
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let parent_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let env = env_map(&[
        ("CODINGHUB_PLUGINS_DIR", plugins_dir.to_string_lossy().as_ref()),
        ("PATH", &parent_path),
    ]);
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        Arc::new(FakeTerminalIo::default()),
        Arc::new(FakeMailSender::default()),
        Arc::new(StubSeatStateSource),
    )
    .with_watchdog_env(env);
    let tick = service
        .watchdog_tick(
            Some(&human_caller()),
            &WatchdogTickParams {
                project_root: Some(root.to_string_lossy().to_string()),
                ..Default::default()
            },
        )
        .expect("tick delegates");
    assert_eq!(tick.extra.get("delegated"), Some(&json!(true)), "{:?}", tick.extra);
    assert_eq!(
        tick.extra.get("stdout").and_then(Value::as_str),
        Some("OUT-MARKER\n"),
        "tick stdout visible: {:?}",
        tick.extra
    );
    assert_eq!(tick.extra.get("stderr").and_then(Value::as_str), Some("ERR-MARKER\n"));

    let started = service
        .watchdog_start(
            Some(&human_caller()),
            &WatchdogStartParams {
                project_root: Some(root.to_string_lossy().to_string()),
                ..Default::default()
            },
        )
        .expect("start delegates");
    assert!(started.ok, "{started:?}");
    assert_eq!(
        started.extra.get("stdout").and_then(Value::as_str),
        Some("OUT-MARKER\n"),
        "start stdout visible: {:?}",
        started.extra
    );

    let stopped = service
        .watchdog_stop(
            Some(&human_caller()),
            &WatchdogStopParams {
                project_root: Some(root.to_string_lossy().to_string()),
                ..Default::default()
            },
        )
        .expect("stop delegates");
    assert!(stopped.ok, "{stopped:?}");
    assert_eq!(
        stopped.extra.get("stdout").and_then(Value::as_str),
        Some("OUT-MARKER\n"),
        "stop stdout visible: {:?}",
        stopped.extra
    );
}

