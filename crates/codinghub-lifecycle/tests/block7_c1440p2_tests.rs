//! Stage 185 C1440 §§3–4 follow-up integration tests.
//
//! Coverage: revive gates, per-engine native process classification
//! over fake `/proc` trees, native-cwd resolution from stores,
//! respawn notification reset, shell-send ordering, `hc get` label
//! authority, engines hot-reload, `--settings` quoting, global
//! rotate-settings reads, watchdog used-corpses sharing, fault
//! isolation, overlimit re-measurement, held-letter release
//! failures, half-dead parsing, and plugin-hook env replacement.
//
//! Everything writes only into `tempfile` isolation dirs.

use codinghub_lifecycle::revive::{
    apply_host_account_environment, apply_mail_inject_to_command, default_reset_shell_pty,
    effective_rotate_settings, heal_member, native_cwd_with_probe, native_file_exists,
    native_process_alive, needs_heal, select_owned_corpse_shell, send_shell_command_clean,
    CorpseTerminal, CorpseTerminalDetail, HealContext, NativeProbe, NeedsHealOptions,
    ReviveMemberObs, RuntimeOverride, SendShellOptions,
};
use codinghub_lifecycle::seat_env::load_engine_specs_with_override;
use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::TerminalObservation;
use codinghub_lifecycle::{LifecycleService, MailSender, TerminalIo};
use codinghub_project::roster::{self, RosterMember};
use codinghub_rpc_types::caller::VerifiedCaller;
use codinghub_rpc_types::{CoreRpcError, ReviveParams};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const T0: i64 = 1_767_243_600_000;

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

fn write_file(path: &Path, content: &str) {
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

fn test_env(home: &Path) -> HashMap<String, String> {
    env_map(&[
        ("CODINGHUB_TEST", "1"),
        ("HOME", &home.to_string_lossy()),
    ])
}

fn member(name: &str, engine: &str, hc_term: &str, native: &str) -> RosterMember {
    RosterMember::new(
        name, name, engine, hc_term, native, "—", "—", "local", "在岗", "",
    )
}

fn caller(seat: Option<&str>, position: Option<&str>) -> VerifiedCaller {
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

#[derive(Default)]
struct FakeMailSender;

impl MailSender for FakeMailSender {
    fn send_mail(
        &self,
        _req: &OutboundMailRequest,
    ) -> Result<OutboundMailResult, MailSendError> {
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
struct FakeState {
    calls: Vec<String>,
    snapshots: Vec<TerminalSnapshot>,
    get_map: HashMap<String, TerminalSnapshot>,
    start_requests: Vec<TerminalStartRequest>,
    start_addr: Option<String>,
    start_name: Option<String>,
}

#[derive(Default, Clone)]
struct FakeTerminalIo {
    state: Arc<Mutex<FakeState>>,
}

impl FakeTerminalIo {
    fn with_snapshots(snapshots: Vec<TerminalSnapshot>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                snapshots,
                start_addr: Some("a-new".to_string()),
                start_name: Some("leader".to_string()),
                ..Default::default()
            })),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake state")
    }
    fn calls(&self) -> Vec<String> {
        self.state.lock().expect("fake state").calls.clone()
    }
    fn count_with(&self, prefix: &str) -> usize {
        self.state
            .lock()
            .expect("fake state")
            .calls
            .iter()
            .filter(|c| c.starts_with(prefix))
            .count()
    }
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        self.lock().calls.push("list".to_string());
        Ok(self.lock().snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let mut st = self.lock();
        st.calls.push(format!("get:{term}"));
        if let Some(snap) = st.get_map.get(term) {
            return Ok(Some(snap.clone()));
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
        self.lock().calls.push(format!("read:{term}"));
        Err(CoreRpcError::internal("no screen"))
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.lock()
            .calls
            .push(format!("write:{term}:{text}"));
        Ok(())
    }
    fn send_keys(&self, term: &str, key: &str) -> Result<(), CoreRpcError> {
        self.lock().calls.push(format!("keys:{term}:{key}"));
        Ok(())
    }
    fn set_label(&self, term: &str, key: &str, value: &str) -> Result<(), CoreRpcError> {
        self.lock()
            .calls
            .push(format!("label:{term}:{key}={value}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut st = self.lock();
        st.calls.push(format!("start:{}", req.role));
        st.start_requests.push(req.clone());
        let addr = st.start_addr.clone();
        let name = st.start_name.clone();
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name,
                hc_term: req.role.clone(),
                address: addr,
                engine: req.engine.clone().unwrap_or_default(),
                native_id: None,
                live: true,
                state: Some("live".to_string()),
                status_app: None,
                fg_pid: None,
                pid: None,
                argv: vec!["bash".to_string()],
                fg_argv: vec!["bash".to_string()],
                cwd: req.cwd.clone(),
                labels: req.labels.clone(),
                env: BTreeMap::new(),
            }),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn stop_terminal(&self, term: &str) -> Result<(), CoreRpcError> {
        self.lock().calls.push(format!("stop:{term}"));
        Ok(())
    }
}

fn obs_live(fg: &[&str], labels: &[(&str, &str)], fg_pid: Option<i64>) -> TerminalObservation {
    TerminalObservation {
        error: false,
        not_found: false,
        state: Some("live".to_string()),
        status_present: false,
        status_state: None,
        status_msg: String::new(),
        status_app: None,
        status_ms: None,
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        fg_pid,
        pid: Some(555),
        cwd: None,
        argv: Vec::new(),
        fg_argv: fg.iter().map(|s| s.to_string()).collect(),
        address: None,
        name: None,
        screen: None,
    }
}

fn dead_obs() -> TerminalObservation {
    TerminalObservation {
        error: true,
        state: Some("dead".to_string()),
        ..Default::default()
    }
}

fn heal_ctx_base(
    root: &Path,
    home: &Path,
    fake: Arc<FakeTerminalIo>,
) -> HealContext {
    let mut ctx = HealContext::new(fake as Arc<dyn TerminalIo>, true);
    ctx.root = root.to_path_buf();
    ctx.members = vec![member("leader", "claude", "t-leader", "sess-leader")];
    ctx.env = Some(test_env(home));
    ctx.home_dir = Some(home.to_path_buf());
    ctx.proc_root = root.join("proc");
    ctx.sleep_ms = Some(Arc::new(|_| {}));
    ctx.native_file_exists = Some(Arc::new(|_, _, _| true));
    ctx.native_process_alive = Some(Arc::new(|_, _, _| false));
    ctx.resolve_runtime = Some(Arc::new(|_, _, _| RuntimeOverride {
        reason: Some("unreadable".to_string()),
        ..Default::default()
    }));
    ctx.list_corpses = Some(Arc::new(Vec::new));
    ctx
}

const ROSTER_TWO_SEATS: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-sup | sess-sup | — | — | local | 在岗 | |\n";

// ---------------------------------------------------------------------------
// §3.1 recycle/force authority: leader + verified host human only (exit 2)
// ---------------------------------------------------------------------------

#[test]
fn recycle_and_force_rejected_for_non_leader_callers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    write_file(&root.join("ledger").join("roster.md"), ROSTER_TWO_SEATS);
    std::fs::create_dir_all(&home).expect("home");
    let fake = Arc::new(FakeTerminalIo::default());
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        fake as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender),
        Arc::new(StubSeatStateSource),
    )
    .with_watchdog_env(test_env(&home));

    let mut recycle_params = ReviveParams {
        name: Some("leader".to_string()),
        ..Default::default()
    };
    recycle_params
        .extra
        .insert("recycle".to_string(), json!(true));

    for (label, who) in [
        ("supervisor", caller(Some("sup1"), Some("supervisor"))),
        ("architect", caller(Some("arch1"), Some("architect"))),
        ("verifier", caller(Some("ver1"), Some("verifier"))),
    ] {
        let err = service
            .seat_revive(Some(&who), &recycle_params)
            .expect_err(label);
        assert_eq!(err.exit_code, 2, "{label}: {err}");
        assert!(err.message.contains("禁止执行 --recycle"), "{label}: {err}");
    }

    // `force` alone is gated the same way.
    let mut force_params = ReviveParams {
        name: Some("leader".to_string()),
        ..Default::default()
    };
    force_params.extra.insert("force".to_string(), json!(true));
    let err = service
        .seat_revive(Some(&caller(Some("sup1"), Some("supervisor"))), &force_params)
        .expect_err("force by supervisor");
    assert_eq!(err.exit_code, 2, "{err}");

    // Leader and verified host human pass the authority gate (the
    // recycle itself then reports its own outcome, never exit 2).
    for who in [
        caller(Some("leader"), Some("leader")),
        caller(None, None),
    ] {
        match service.seat_revive(Some(&who), &recycle_params) {
            Ok(result) => assert_ne!(result.exit_code, Some(2), "{result:?}"),
            Err(err) => assert_ne!(err.exit_code, 2, "{err}"),
        }
    }
}

// ---------------------------------------------------------------------------
// §3.2 local-seat + terminal-name gate (exit 3 / non-local skip exit 0)
// ---------------------------------------------------------------------------

#[test]
fn revive_requires_local_seat_with_terminal_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    write_file(
        &root.join("ledger").join("roster.md"),
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | — | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-sup | sess-sup | — | — | external | 在岗 | |\n",
    );
    std::fs::create_dir_all(&home).expect("home");
    let fake = Arc::new(FakeTerminalIo::default());
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        fake.clone() as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender),
        Arc::new(StubSeatStateSource),
    )
    .with_watchdog_env(test_env(&home));
    let human = caller(None, None);

    // Local seat without a terminal name -> exit 3, nothing launched.
    let params = ReviveParams {
        name: Some("leader".to_string()),
        ..Default::default()
    };
    let err = service
        .seat_revive(Some(&human), &params)
        .expect_err("no terminal name");
    assert_eq!(err.exit_code, 3, "{err}");
    assert_eq!(fake.count_with("start:"), 0, "must never launch");

    // Non-local seat -> JS skip semantics (exit 0, no launch).
    let params = ReviveParams {
        name: Some("supervisor".to_string()),
        ..Default::default()
    };
    let result = service.seat_revive(Some(&human), &params).expect("skip");
    assert_eq!(result.exit_code, Some(0), "{result:?}");
    assert_eq!(fake.count_with("start:"), 0, "must never launch");
}

// ---------------------------------------------------------------------------
// §3.3 per-engine native process classification over fake /proc trees
// ---------------------------------------------------------------------------

fn fake_proc_pid(
    proc_root: &Path,
    pid: i64,
    comm: &str,
    ppid: i64,
    tokens: &[&str],
    fd_targets: &[&str],
) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(dir.join("fd")).expect("fd dir");
    write_file(
        &dir.join("stat"),
        &format!("{pid} ({comm}) S {ppid} 0 0 0"),
    );
    let mut cmdline = tokens.join("\0");
    if !tokens.is_empty() {
        cmdline.push('\0');
    }
    std::fs::write(dir.join("cmdline"), cmdline).expect("cmdline");
    for (i, target) in fd_targets.iter().enumerate() {
        let link = dir.join("fd").join(i.to_string());
        std::os::unix::fs::symlink(target, &link).expect("fd symlink");
    }
}

fn probe_at(proc_root: &Path) -> NativeProbe {
    NativeProbe {
        proc_root: proc_root.to_path_buf(),
        ..Default::default()
    }
}

#[test]
fn native_process_alive_codex_classification() {
    let nid = "019abc-exact-session-id";
    // Plain codex client resuming the session -> alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            201,
            "codex",
            50,
            &["codex", "--resume", nid],
            &[],
        );
        assert!(native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // Managed daemon holding the session fd must NOT count.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            202,
            "codex",
            50,
            &["codex", "app-server", "--managed-daemon", "--listen", "unix:///tmp/keep.sock"],
            &[&format!("/home/x/.codex/sessions/rollout-{nid}.jsonl")],
        );
        assert!(!native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // Launcher wrapper alone must NOT count.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            203,
            "bash",
            50,
            &["codex-pane-launch.sh", nid],
            &[],
        );
        assert!(!native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // Private app-server + matching live client remote uri -> alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            204,
            "codex",
            210,
            &["codex", "app-server", "--listen", "unix:///tmp/priv.sock"],
            &[&format!("/home/x/.codex/sessions/rollout-{nid}.jsonl")],
        );
        fake_proc_pid(
            &proc,
            210,
            "codex",
            60,
            &["codex", "--remote", "unix:///tmp/priv.sock"],
            &[],
        );
        fake_proc_pid(&proc, 60, "bash", 1, &["bash"], &[]);
        assert!(native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // Private app-server alone (no client, no remote) -> not alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            204,
            "codex",
            60,
            &["codex", "app-server", "--listen", "unix:///tmp/priv.sock"],
            &[&format!("/home/x/.codex/sessions/rollout-{nid}.jsonl")],
        );
        fake_proc_pid(&proc, 60, "bash", 1, &["bash"], &[]);
        assert!(!native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // App-server under a launcher parent with a sibling live client -> alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            204,
            "codex",
            60,
            &["codex", "app-server", "--listen", "unix:///tmp/priv2.sock"],
            &[&format!("/home/x/.codex/sessions/rollout-{nid}.jsonl")],
        );
        fake_proc_pid(
            &proc,
            210,
            "codex",
            60,
            &["codex", "--resume", "someone-elses-session"],
            &[],
        );
        fake_proc_pid(
            &proc,
            60,
            "bash",
            1,
            &["codex-pane-launch.sh"],
            &[],
        );
        assert!(native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // Codex client holding the rollout fd (no nid in cmdline) -> alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            211,
            "codex",
            60,
            &["codex"],
            &[&format!("/home/x/.codex/sessions/2026/rollout-{nid}.jsonl")],
        );
        assert!(native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // A non-codex process mentioning the id must NOT count.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(&proc, 212, "vim", 60, &["vim", nid], &[]);
        assert!(!native_process_alive(
            Some("codex"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
}

#[test]
fn native_process_alive_pi_kimi_whole_word_and_fd() {
    let nid = "ace12345-6789-4abc-8def-0123456789ab";
    // pi whole-word cmdline -> alive; `pine` lookalike -> not alive.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(&proc, 301, "pi", 50, &["pi", "--session", nid], &[]);
        assert!(native_process_alive(
            Some("pi"),
            Some(nid),
            &probe_at(&proc)
        ));
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let proc2 = dir2.path().join("proc");
        fake_proc_pid(&proc2, 302, "pine", 50, &["pine", nid], &[]);
        assert!(!native_process_alive(
            Some("pi"),
            Some(nid),
            &probe_at(&proc2)
        ));
    }
    // pi via fd-held session jsonl (cmdline without the id).
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(
            &proc,
            303,
            "pi",
            50,
            &["pi"],
            &[&format!("/home/x/.pi/agent/sessions/wd/2026-01-01T00-00-00_{nid}.jsonl")],
        );
        assert!(native_process_alive(
            Some("pi"),
            Some(nid),
            &probe_at(&proc)
        ));
        // omp shares the piProc liveness type.
        assert!(native_process_alive(
            Some("omp"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
    // kimi whole-word; `kimchi` lookalike excluded.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        fake_proc_pid(&proc, 304, "kimi", 50, &["kimi", "--resume", nid], &[]);
        assert!(native_process_alive(
            Some("kimi"),
            Some(nid),
            &probe_at(&proc)
        ));
        let dir2 = tempfile::tempdir().expect("tempdir2");
        let proc2 = dir2.path().join("proc");
        fake_proc_pid(&proc2, 305, "kimchi", 50, &["kimchi", nid], &[]);
        assert!(!native_process_alive(
            Some("kimi"),
            Some(nid),
            &probe_at(&proc2)
        ));
    }
    // Zombie pi process (state Z) never counts.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc = dir.path().join("proc");
        let pdir = proc.join("306");
        std::fs::create_dir_all(&pdir).expect("pid dir");
        write_file(&pdir.join("stat"), "306 (pi) Z 50 0 0 0");
        std::fs::write(pdir.join("cmdline"), format!("pi\0{nid}\0")).expect("cmdline");
        assert!(!native_process_alive(
            Some("pi"),
            Some(nid),
            &probe_at(&proc)
        ));
    }
}

// ---------------------------------------------------------------------------
// §3.4 native cwd from the real session stores (sqlite/pi/omp/kimi)
// ---------------------------------------------------------------------------

#[test]
fn native_cwd_from_sqlite_pi_omp_kimi_stores() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let probe = NativeProbe {
        home: Some(home.to_string_lossy().to_string()),
        host_home: Some(home.clone()),
        proc_root: root.join("proc"),
        ..Default::default()
    };

    // opencode: sqlite session_v2 directory column + existence.
    let db_path = home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("opencode.db");
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    let script = "import sqlite3,sys\n\
        con=sqlite3.connect(sys.argv[1])\n\
        con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER, directory TEXT)\")\n\
        con.execute(\"INSERT INTO session_v2 VALUES ('ses-oc-1', NULL, NULL, '/work/real/opencode-proj')\")\n\
        con.commit()\ncon.close()\n";
    let made = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&db_path)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !made {
        eprintln!("sqlite fixture skipped (python3/sqlite unavailable)");
    } else {
        assert!(native_file_exists(Some("opencode"), Some("ses-oc-1"), &probe));
        assert_eq!(
            native_cwd_with_probe(Some("opencode"), Some("ses-oc-1"), Some(&probe)).as_deref(),
            Some("/work/real/opencode-proj")
        );
        assert_eq!(
            native_cwd_with_probe(Some("opencode"), Some("ses-missing"), Some(&probe)),
            None
        );
    }

    // pi + omp: first-line cwd of the matching session file.
    let pi_id = "3f6d8a2b-1234-4abc-8def-0123456789ab";
    write_file(
        &home
            .join(".pi")
            .join("agent")
            .join("sessions")
            .join("projdir")
            .join(format!("2026-01-01T00-00-00_{pi_id}.jsonl")),
        &format!("{{\"type\":\"session\",\"id\":\"{pi_id}\",\"cwd\":\"/work/pi-proj\"}}\n"),
    );
    assert_eq!(
        native_cwd_with_probe(Some("pi"), Some(pi_id), Some(&probe)).as_deref(),
        Some("/work/pi-proj")
    );
    let omp_id = "9a8b7c6d-2222-4abc-8def-0123456789ab";
    write_file(
        &home
            .join(".omp")
            .join("agent")
            .join("sessions")
            .join("projdir")
            .join(format!("2026-01-02T00-00-00_{omp_id}.jsonl")),
        &format!("{{\"type\":\"session\",\"id\":\"{omp_id}\",\"cwd\":\"/work/omp-proj\"}}\n"),
    );
    assert_eq!(
        native_cwd_with_probe(Some("omp"), Some(omp_id), Some(&probe)).as_deref(),
        Some("/work/omp-proj")
    );

    // kimi: state.json cwd wins; index workDir is the fallback.
    let kimi_state_id = "session_statecase01";
    write_file(
        &home
            .join(".kimi-code")
            .join("sessions")
            .join("wd1")
            .join(kimi_state_id)
            .join("state.json"),
        "{\"cwd\":\"/work/kimi-state-proj\"}\n",
    );
    write_file(
        &home
            .join(".kimi-code")
            .join("sessions")
            .join("wd1")
            .join(kimi_state_id)
            .join("agents")
            .join("main")
            .join("wire.jsonl"),
        "{}\n",
    );
    assert_eq!(
        native_cwd_with_probe(Some("kimi"), Some(kimi_state_id), Some(&probe)).as_deref(),
        Some("/work/kimi-state-proj")
    );
    assert!(native_file_exists(Some("kimi"), Some(kimi_state_id), &probe));

    let kimi_index_id = "session_indexcase1";
    write_file(
        &home.join(".kimi-code").join("session_index.jsonl"),
        &format!(
            "{{\"sessionId\":\"{kimi_index_id}\",\"sessionDir\":\"/x/{kimi_index_id}\",\"workDir\":\"/work/kimi-index-proj\"}}\n"
        ),
    );
    assert_eq!(
        native_cwd_with_probe(Some("kimi"), Some(kimi_index_id), Some(&probe)).as_deref(),
        Some("/work/kimi-index-proj")
    );
}

// ---------------------------------------------------------------------------
// §3.5 + §3.6: heal respawn resets notifications, materializes watch
// files, clears draft first, and always sends codex post-resume keys
// ---------------------------------------------------------------------------

fn corpse_shell(name: Option<&str>, addr: Option<&str>, cwd: &str, fg: &str, labels: &[(&str, &str)]) -> CorpseTerminal {
    CorpseTerminal {
        name: name.map(str::to_string),
        address: addr.map(str::to_string),
        cwd: Some(cwd.to_string()),
        state: Some("live".to_string()),
        fg_argv: fg.to_string(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

fn write_roster_leader(root: &Path) {
    write_file(
        &root.join("ledger").join("roster.md"),
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n",
    );
}

#[test]
fn heal_respawn_resets_notifications_and_materializes_watch_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster_leader(&root);
    let fake = Arc::new(FakeTerminalIo::default());
    let mut ctx = heal_ctx_base(&root, &home, fake.clone());
    let root_s = root.to_string_lossy().to_string();
    ctx.list_corpses = Some(Arc::new(move || {
        vec![corpse_shell(
            Some("t-leader"),
            Some("a-corpse"),
            &root_s,
            "bash",
            &[("codinghub.role", "leader")],
        )]
    }));
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |term| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        if term == "a-corpse" && *n <= 2 {
            Some(obs_live(&["bash"], &[("codinghub.role", "leader")], Some(777)))
        } else {
            let mut g = obs_live(&["claude"], &[], Some(778));
            g.status_present = true;
            g.status_state = Some("working".to_string());
            Some(g)
        }
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    // Explicit mail-inject plan: watch file + env + settings.
    ctx.mail_inject = Some(codinghub_engines::MailInjectPlan {
        argv: vec![
            "--settings".to_string(),
            "{\"hooks\":{\"Stop\":[]}}".to_string(),
        ],
        env: BTreeMap::from([(
            "CODINGHUB_WATCH_DIR".to_string(),
            root.join("work/runtime/mail-watch/leader")
                .to_string_lossy()
                .to_string(),
        )]),
        files: vec![codinghub_engines::MailInjectFile {
            path: ".codinghub-watch/watch-once.mjs".to_string(),
            content: "// watch-once asset\n".to_string(),
            mode: 0o644,
        }],
        ..Default::default()
    });
    // Seed queued mail: one business letter, one session-scoped.
    let queue = root.join("work").join("mail").join("leader").join("queue");
    write_file(
        &queue.join("m1.json"),
        "{\"id\":\"m1\",\"from\":\"leader\",\"state\":\"queued\",\"ts\":1000,\"notifiedAt\":1000,\"holdReason\":\"notified_unread\",\"holdSince\":1000}\n",
    );
    write_file(
        &queue.join("m2.json"),
        "{\"id\":\"m2\",\"from\":\"leader\",\"state\":\"queued\",\"sessionScoped\":true,\"ts\":1000,\"notifiedAt\":1000}\n",
    );

    let obs = ReviveMemberObs {
        member: member("leader", "claude", "t-leader", "sess-leader"),
        g: dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    let outcome = heal_member(&obs, &ctx).expect("heal reuse");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.reason, "healed_reuse");

    // Watch file materialized into the session cwd.
    let watch = root.join(".codinghub-watch").join("watch-once.mjs");
    assert_eq!(
        std::fs::read_to_string(&watch).expect("watch file"),
        "// watch-once asset\n"
    );
    // Env + merged single --settings reached the launch line.
    let writes: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("write:"))
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert!(writes[0].contains("CODINGHUB_WATCH_DIR="), "{}", writes[0]);
    assert_eq!(writes[0].matches("--settings").count(), 1, "{}", writes[0]);
    assert!(writes[0].contains("promptSuggestionEnabled"), "{}", writes[0]);
    assert!(writes[0].contains("\"hooks\""), "{}", writes[0]);
    // Draft clear precedes the write.
    let calls = fake.calls();
    let keys_at = calls
        .iter()
        .position(|c| c == "keys:a-corpse:ctrl+c")
        .expect("ctrl+c sent");
    let write_at = calls
        .iter()
        .position(|c| c.starts_with("write:a-corpse:"))
        .expect("write sent");
    assert!(keys_at < write_at, "ctrl+c must precede write: {calls:?}");

    // Notification reset landed on disk; session-scoped letter kept.
    let m1: Value = serde_json::from_str(
        &std::fs::read_to_string(queue.join("m1.json")).expect("m1"),
    )
    .expect("m1 json");
    assert_eq!(m1["notifiedAt"], Value::Null, "{m1}");
    assert_eq!(m1["holdReason"], Value::Null, "{m1}");
    assert!(queue.join("m2.json").exists(), "session-scoped kept in queue");
    let m2: Value = serde_json::from_str(
        &std::fs::read_to_string(queue.join("m2.json")).expect("m2"),
    )
    .expect("m2 json");
    assert_eq!(m2["state"], json!("queued"), "{m2}");
    assert_eq!(m2["notifiedAt"], Value::Null, "{m2}");
}

#[test]
fn heal_codex_post_resume_keys_always_sent_via_gateway() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster_leader(&root);
    let fake = Arc::new(FakeTerminalIo::default());
    let mut ctx = heal_ctx_base(&root, &home, fake.clone());
    ctx.members = vec![member("leader", "codex", "t-leader", "sess-codex")];
    // No injected keys seam: keys must still go through the gateway.
    ctx.send_keys = None;
    let root_s = root.to_string_lossy().to_string();
    ctx.list_corpses = Some(Arc::new(move || {
        vec![corpse_shell(
            Some("t-leader"),
            Some("a-corpse"),
            &root_s,
            "bash",
            &[("codinghub.role", "leader")],
        )]
    }));
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |term| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        if term == "a-corpse" && *n <= 2 {
            Some(obs_live(&["bash"], &[("codinghub.role", "leader")], Some(777)))
        } else {
            let mut g = obs_live(&["codex", "--resume", "sess-codex"], &[], Some(778));
            g.status_present = true;
            g.status_state = Some("working".to_string());
            Some(g)
        }
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    let obs = ReviveMemberObs {
        member: member("leader", "codex", "t-leader", "sess-codex"),
        g: dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    let outcome = heal_member(&obs, &ctx).expect("heal codex reuse");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.reason, "healed_reuse");
    let calls = fake.calls();
    let write_at = calls
        .iter()
        .position(|c| c.starts_with("write:a-corpse:"))
        .expect("write sent");
    let down_at = calls
        .iter()
        .position(|c| c == "keys:a-corpse:down")
        .expect("down key sent");
    let enter_at = calls
        .iter()
        .position(|c| c == "keys:a-corpse:enter")
        .expect("enter key sent");
    assert!(write_at < down_at && down_at < enter_at, "order: {calls:?}");
    // Pane launcher resolved from the install/registry scripts dir
    // wraps the codex launch when the asset exists on this host.
    let empty = Path::new("");
    let launcher_exists = codinghub_engines::resolve_engines_json_path(empty, empty)
        .and_then(|p| p.parent().map(|d| d.join("codex-pane-launch.sh")))
        .is_some_and(|p| p.exists())
        || codinghub_engines::resolve_scripts_dir(None, None, None)
            .is_some_and(|d| d.join("codex-pane-launch.sh").exists());
    if launcher_exists {
        let write = &calls[write_at];
        assert!(write.contains("codex-pane-launch"), "pane wrapped: {write}");
    }
}

#[test]
fn send_shell_command_clean_ctrl_c_fallback_and_skip() {
    let fake = FakeTerminalIo::default();
    // No injected keys seam -> gateway ctrl+c before the write.
    let r = send_shell_command_clean(
        "t1",
        "echo hi",
        &fake,
        &SendShellOptions {
            env: Some(env_map(&[])),
            ..Default::default()
        },
    );
    assert_eq!(r.status, 0);
    let calls = fake.calls();
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("keys:")).count(),
        1,
        "{calls:?}"
    );
    let keys_at = calls.iter().position(|c| c.starts_with("keys:")).expect("keys");
    let write_at = calls.iter().position(|c| c.starts_with("write:")).expect("write");
    assert!(keys_at < write_at, "{calls:?}");
    // skipKeys suppresses the draft clear entirely.
    let fake2 = FakeTerminalIo::default();
    let r2 = send_shell_command_clean(
        "t1",
        "echo hi",
        &fake2,
        &SendShellOptions {
            env: Some(env_map(&[])),
            skip_keys: Some(true),
            ..Default::default()
        },
    );
    assert_eq!(r2.status, 0);
    assert_eq!(fake2.count_with("keys:"), 0);
    assert_eq!(fake2.count_with("write:"), 1);
}

#[test]
fn default_reset_shell_pty_write_failure_short_circuits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let proc_root = dir.path().join("proc");
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("sleep child");
    let pid = i64::from(child.id());
    let fd1 = proc_root.join(pid.to_string()).join("fd").join("1");
    std::fs::create_dir_all(fd1.parent().expect("fd dir")).expect("mkdir");
    // PTY-shaped target that does not exist: the write fails, so no
    // SIGINT and no settle may happen.
    std::os::unix::fs::symlink("/dev/pts/999999", &fd1).expect("symlink");
    let started = Instant::now();
    default_reset_shell_pty(pid, &proc_root, &HashMap::new());
    let elapsed = started.elapsed();
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "sleep child must survive a failed PTY write (no SIGINT)"
    );
    assert!(elapsed.as_millis() < 100, "no settle on failure: {elapsed:?}");
    let _ = child.kill();
    let _ = child.wait();

    // Write-disabled path still signals (JS: signal branch runs
    // regardless of the skipped write), with env settle override 0.
    let mut child2 = std::process::Command::new("sleep")
        .arg("30")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("sleep child2");
    let pid2 = i64::from(child2.id());
    let started = Instant::now();
    default_reset_shell_pty(
        pid2,
        &proc_root,
        &env_map(&[
            ("ROTATE_DISABLE_PTY_WRITE", "1"),
            ("ROTATE_PTY_SETTLE_MS", "0"),
        ]),
    );
    assert!(
        child2.wait().is_ok_and(|st| !st.success()),
        "SIGINT must terminate the sleep child"
    );
    assert!(started.elapsed().as_millis() < 100);

    // Successful PTY write path settles ~120ms by default (only
    // when this process actually has a controlling terminal).
    let tty_writable = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .is_ok();
    if tty_writable {
        let mut child3 = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("sleep child3");
        let pid3 = i64::from(child3.id());
        let fd1_3 = proc_root.join(pid3.to_string()).join("fd").join("1");
        std::fs::create_dir_all(fd1_3.parent().expect("fd dir3")).expect("mkdir");
        std::os::unix::fs::symlink("/dev/tty", &fd1_3).expect("symlink tty");
        let started = Instant::now();
        default_reset_shell_pty(pid3, &proc_root, &HashMap::new());
        let elapsed = started.elapsed();
        let _ = child3.kill();
        let _ = child3.wait();
        assert!(
            elapsed.as_millis() >= 100,
            "successful reset settles 120ms: {elapsed:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// §3.7 hc-get label authority in corpse selection
// ---------------------------------------------------------------------------

#[test]
fn hc_get_labels_are_authoritative_in_corpse_selection() {
    let cwd = "/work/proj";
    let stale_list_labels = vec![corpse_shell(
        None,
        Some("a1"),
        cwd,
        "bash",
        &[("ovis.tab", "leader")],
    )];
    let no_terms: HashSet<String> = HashSet::new();
    // hc get says labels are EMPTY: empty is empty — the stale list
    // label must not resurrect this anonymous shell.
    let empty_detail = |_: &str| -> Option<CorpseTerminalDetail> {
        Some(CorpseTerminalDetail {
            error: false,
            fg_argv: "bash".to_string(),
            labels: BTreeMap::new(),
        })
    };
    assert!(
        select_owned_corpse_shell(
            &stale_list_labels,
            Some("leader"),
            Some("t-leader"),
            Some(cwd),
            &no_terms,
            &no_terms,
            &empty_detail,
        )
        .is_none(),
        "empty hc-get labels must not fall back to list labels"
    );
    // hc get carrying the ownership label -> selected with THAT map.
    let owned_detail = |_: &str| -> Option<CorpseTerminalDetail> {
        Some(CorpseTerminalDetail {
            error: false,
            fg_argv: "bash".to_string(),
            labels: BTreeMap::from([(
                "codinghub.role".to_string(),
                "leader".to_string(),
            )]),
        })
    };
    let picked = select_owned_corpse_shell(
        &stale_list_labels,
        Some("leader"),
        Some("t-leader"),
        Some(cwd),
        &no_terms,
        &no_terms,
        &owned_detail,
    )
    .expect("picked via hc-get labels");
    assert_eq!(
        picked.labels.get("codinghub.role").map(String::as_str),
        Some("leader")
    );
    assert!(
        !picked.labels.contains_key("ovis.tab"),
        "list labels must not leak in: {:?}",
        picked.labels
    );
    // hc get returning nothing at all -> list fallback (JS behavior).
    let none_detail = |_: &str| -> Option<CorpseTerminalDetail> { None };
    let picked = select_owned_corpse_shell(
        &stale_list_labels,
        Some("leader"),
        Some("t-leader"),
        Some(cwd),
        &no_terms,
        &no_terms,
        &none_detail,
    )
    .expect("picked via list fallback");
    assert_eq!(
        picked.labels.get("ovis.tab").map(String::as_str),
        Some("leader")
    );
}

// ---------------------------------------------------------------------------
// §3.8 engines.json hot reload (override loader) + install shims
// ---------------------------------------------------------------------------

#[test]
fn engines_override_reload_and_shims_install_resolution() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let registry = root.join("engines.json");
    let body = |binary: &str| {
        format!(
            "{{\"engines\":{{\"zztest\":{{\"binary\":\"{binary}\",\"matchArgv\":\"zztest\",\"sessionStore\":{{\"type\":\"sqlite\",\"dbPath\":\"~/zz.db\",\"table\":\"session_v2\",\"idCol\":\"id\",\"cwdCol\":\"directory\"}}}}}}}}"
        )
    };
    write_file(&registry, &body("zzbin-one"));
    let first = load_engine_specs_with_override(&registry).expect("load1");
    assert_eq!(first["zztest"].binary, "zzbin-one");
    // Hot reload: edit the registry on disk and load again.
    write_file(&registry, &body("zzbin-two-longer"));
    let second = load_engine_specs_with_override(&registry).expect("load2");
    assert_eq!(second["zztest"].binary, "zzbin-two-longer");
    // The default cached catalog still resolves bundled engines.
    assert!(codinghub_lifecycle::seat_env::get_engine_spec("claude").is_some());

    // Shims: install-prefix candidate beats the home fallback, and
    // (C1464 §9) the install prefix still beats a project-local
    // shims dir — install locations are searched first.
    let home = root.join("home");
    let prefix = root.join("prefix");
    let prefix_shims = prefix.join("share/codinghub/shims");
    let home_shims = home.join(".local/share/codinghub/shims");
    std::fs::create_dir_all(&prefix_shims).expect("prefix shims");
    std::fs::create_dir_all(&home_shims).expect("home shims");
    let env = env_map(&[("CODINGHUB_PREFIX", &prefix.to_string_lossy())]);
    let cmd = apply_host_account_environment(
        "claude --resume x",
        Some("claude"),
        &home,
        None,
        &env,
        Some(root),
    );
    assert!(
        cmd.starts_with(&format!("PATH='{}':$PATH", prefix_shims.to_string_lossy())),
        "prefix shims must win over home: {cmd}"
    );
    let project_shims = root.join("shims");
    std::fs::create_dir_all(&project_shims).expect("project shims");
    let cmd2 = apply_host_account_environment(
        "claude --resume x",
        Some("claude"),
        &home,
        None,
        &env,
        Some(root),
    );
    assert!(
        cmd2.starts_with(&format!("PATH='{}':$PATH", prefix_shims.to_string_lossy())),
        "install-prefix shims must win over project shims (C1464 §9): {cmd2}"
    );
}

// ---------------------------------------------------------------------------
// §3.9 --settings merge across every quoting form (never a second flag)
// ---------------------------------------------------------------------------

#[test]
fn settings_merge_all_quoting_forms() {
    let plan = |json: &str| codinghub_engines::MailInjectPlan {
        argv: vec!["--settings".to_string(), json.to_string()],
        ..Default::default()
    };
    let cases: Vec<(&str, &str, &str)> = vec![
        // (command, inject json, must-contain marker)
        (
            r#"claude --resume x --settings "{\"promptSuggestionEnabled\":false,\"effortLevel\":3}""#,
            "{\"hooks\":{\"Stop\":[]}}",
            "promptSuggestionEnabled",
        ),
        (
            "claude '--settings={\"a\":1}'",
            "{\"b\":2}",
            "\"a\":1",
        ),
        (
            r#"claude "--settings={\"a\":1}""#,
            "{\"b\":2}",
            "\"a\":1",
        ),
        (
            "claude '--settings' '{\"a\": \"hello world\"}'",
            "{\"b\":2}",
            "hello world",
        ),
        (
            "claude --settings '{\"a\":'1}'",
            "{\"b\":2}",
            "\"a\":1",
        ),
        (
            "claude --settings={\"a\":1}",
            "{\"b\":2}",
            "\"a\":1",
        ),
        ("claude --resume x", "{\"b\":2}", "\"b\":2"),
    ];
    for (cmd, inject, marker) in cases {
        let out = apply_mail_inject_to_command(cmd, &plan(inject));
        assert_eq!(
            out.matches("--settings").count(),
            1,
            "exactly one --settings for {cmd:?} -> {out:?}"
        );
        assert!(out.contains(marker), "marker {marker:?} in {out:?} (from {cmd:?})");
        assert!(out.contains("\"b\":2") || out.contains("hooks"), "inject merged in {out:?}");
    }
    // Conflict: existing target settings win over injected ones.
    let out = apply_mail_inject_to_command(
        "claude --settings '{\"effortLevel\":3}'",
        &plan("{\"effortLevel\":5,\"hooks\":{}}"),
    );
    assert!(out.contains("\"effortLevel\":3"), "existing wins: {out}");
    assert!(!out.contains("\"effortLevel\":5"), "{out}");
}

// ---------------------------------------------------------------------------
// §3.10 global rotate settings file is honored (no hardcoded defaults)
// ---------------------------------------------------------------------------

#[test]
fn rotate_settings_read_from_global_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let settings_file = dir.path().join("rotate-settings.json");
    // Distinctive in-range value (default is 5, clamp max is 120).
    write_file(&settings_file, "{\"switchDeadlockMin\":7}\n");
    let env = env_map(&[
        ("CODINGHUB_ROTATE_SETTINGS_FILE", &settings_file.to_string_lossy()),
        ("HOME", &root.join("home").to_string_lossy()),
    ]);
    let settings = effective_rotate_settings(None, &env);
    assert_eq!(settings.switch_deadlock_min, 7, "settings must come from the file");
    // Widest allowed deadlock window (120min) for the needs_heal leg.
    write_file(&settings_file, "{\"switchDeadlockMin\":120}\n");

    // needs_heal: rotating seat whose deadlock window has NOT elapsed
    // under the file settings stays rotating (no heal); with a 1min
    // window the same lock is rotating_blocked and heal proceeds.
    let now = 1_800_000_000_000i64;
    write_file(
        &root
            .join("work")
            .join("handoffs")
            .join("leader")
            .join(".rotate.lock"),
        &format!(
            "{{\"pid\":999999,\"phase\":\"switching\",\"phaseStartedAt\":{}}}\n",
            now - 600_000
        ),
    );
    let mut g = obs_live(&["bash"], &[], None);
    g.state = Some("dead".to_string());
    g.labels
        .insert("codinghub.lifecycle".to_string(), "rotating".to_string());
    let obs = ReviveMemberObs {
        member: member("leader", "claude", "t-leader", "sess-leader"),
        g,
        core_seat_state: None,
        resume_runtime: None,
    };
    let opts = NeedsHealOptions {
        env: Some(env.clone()),
        now_ms: Some(now),
        proc_root: Some(root.join("proc")),
        ..Default::default()
    };
    assert!(
        !needs_heal(&obs, Some(&root), &opts),
        "huge deadlock window from file keeps seat rotating"
    );
    write_file(&settings_file, "{\"switchDeadlockMin\":1}\n");
    assert!(
        needs_heal(&obs, Some(&root), &opts),
        "1min window from file marks rotating_blocked, heal proceeds"
    );
}

// ---------------------------------------------------------------------------
// §4.2/4.3 watchdog tick: shared used-corpses, post-heal fresh recheck,
// fault isolation, and unconditional ledger persistence
// ---------------------------------------------------------------------------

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

fn tick_roster(root: &Path, home: &Path) {
    write_file(
        &root.join("ledger").join("roster.md"),
        &format!(
            "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | {home} | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-sup | sess-sup | {home} | — | local | 在岗 | |\n| architect | architect | claude | t-arch | sess-arch | {home} | — | local | 在岗 | |\n",
            home = home.to_string_lossy()
        ),
    );
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("proc")).expect("proc dir");
}

fn tick_ctx(root: &Path, now: i64) -> codinghub_lifecycle::watchdog::WatchdogTickContext {
    let parsed = roster::parse_roster(root).expect("roster");
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("CODINGHUB_STATE_FOR_WATCHDOG".to_string(), "legacy".to_string());
    env.insert("WATCHDOG_NO_SEND".to_string(), "1".to_string());
    env.insert(
        "HOME".to_string(),
        root.join("home").to_string_lossy().to_string(),
    );
    codinghub_lifecycle::watchdog::WatchdogTickContext {
        root: root.to_path_buf(),
        roster: parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(codinghub_rpc_types::RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

#[test]
fn watchdog_tick_shared_used_corpses_and_fresh_recheck() {
    use codinghub_lifecycle::watchdog::{
        watchdog_tick, HealOutcome, HealRequest, WatchdogDeps,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    tick_roster(&root, &home);
    let fake = FakeTerminalIo::with_snapshots(vec![
        snap("leader", "t-leader", true, Some("idle"), &["claude", "--resume", "sess-leader"]),
        snap("supervisor", "t-sup", false, Some("dead"), &["bash"]),
        snap("architect", "t-arch", false, Some("dead"), &["bash"]),
    ]);
    {
        let mut st = fake.lock();
        st.get_map.insert(
            "t-supervisor-new".to_string(),
            snap("supervisor", "t-supervisor-new", true, Some("idle"), &["claude", "--resume", "sess-sup"]),
        );
        st.get_map.insert(
            "t-architect-new".to_string(),
            snap("architect", "t-architect-new", true, Some("idle"), &["claude", "--resume", "sess-arch"]),
        );
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let mut deps = WatchdogDeps::new(
        Arc::new(fake.clone()) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    deps.heal = Some(Arc::new(move |req: &HealRequest| {
        let used = req.used_corpses.clone().expect("tick shares used_corpses");
        let before = used.lock().expect("used lock").clone();
        seen2
            .lock()
            .expect("seen")
            .push((req.member.role.clone(), before));
        used.lock()
            .expect("used lock")
            .insert(format!("corpse-{}", req.member.role));
        HealOutcome {
            ok: true,
            term: Some(format!("t-{}-new", req.member.role)),
            reason: Some("healed_new".to_string()),
            detail: None,
        }
    }));
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert_eq!(outcome.healed, 2, "events: {:?}", outcome.ledger.events);
    let seen = seen.lock().expect("seen").clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].0, "supervisor");
    assert_eq!(seen[1].0, "architect");
    assert!(
        seen[1].1.contains("corpse-supervisor"),
        "second heal must see first seat's consumed corpse: {seen:?}"
    );
    // Post-heal fresh recheck hit the gateway for both new terminals.
    let calls = fake.calls();
    assert!(calls.iter().any(|c| c == "get:t-supervisor-new"), "{calls:?}");
    assert!(calls.iter().any(|c| c == "get:t-architect-new"), "{calls:?}");
    // Ledger persisted at tick end.
    assert!(root.join("work").join("status").join("watchdog.md").exists());
}

#[test]
fn watchdog_tick_fault_isolation_still_saves_ledger() {
    use codinghub_lifecycle::watchdog::{
        watchdog_tick, HealOutcome, HealRequest, WatchdogDeps,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    tick_roster(&root, &home);
    // jobs dir exists so the reap segment runs (and panics).
    std::fs::create_dir_all(root.join("work").join("subcli").join("jobs")).expect("jobs dir");
    let fake = FakeTerminalIo::with_snapshots(vec![
        snap("leader", "t-leader", true, Some("idle"), &["claude", "--resume", "sess-leader"]),
        snap("supervisor", "t-sup", false, Some("dead"), &["bash"]),
        snap("architect", "t-arch", false, Some("dead"), &["bash"]),
    ]);
    let mut deps = WatchdogDeps::new(
        Arc::new(fake) as Arc<dyn TerminalIo>,
        Arc::new(FakeMailSender) as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    deps.heal = Some(Arc::new(move |req: &HealRequest| {
        if req.member.role == "supervisor" {
            panic!("injected heal failure for supervisor");
        }
        HealOutcome {
            ok: true,
            term: Some(format!("t-{}-new", req.member.role)),
            reason: Some("healed_new".to_string()),
            detail: None,
        }
    }));
    deps.reap = Some(Arc::new(|_, _, _, _| panic!("injected reap failure")));
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    // Architect still healed despite supervisor heal panic + reap panic.
    assert_eq!(outcome.healed, 1, "events: {:?}", outcome.ledger.events);
    assert!(outcome.reaped.is_empty());
    let ledger_path = root.join("work").join("status").join("watchdog.md");
    assert!(ledger_path.exists(), "ledger must be saved at tick end");
    let ledger_text = std::fs::read_to_string(&ledger_path).expect("ledger");
    assert!(
        outcome
            .ledger
            .events
            .iter()
            .any(|e| e.contains("subcli reap 异常")),
        "reap fault ledgered: {:?}",
        outcome.ledger.events
    );
    assert!(ledger_text.contains("supervisor"), "ledger persisted");
}

// ---------------------------------------------------------------------------
// §4.3 overlimit: pre-send re-measurement uses a fresh measurement
// ---------------------------------------------------------------------------

#[test]
fn overlimit_remeasures_before_sending() {
    use codinghub_lifecycle::watchdog::{run_watchdog_overlimit_check, OverlimitCheckParams};
    use codinghub_project::rotate_overlimit::StorageMeasurement;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let sup = member("supervisor", "claude", "t-sup", "sess-sup");
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let measure = move || -> Option<StorageMeasurement> {
        let n = calls2.fetch_add(1, Ordering::SeqCst);
        // First measure: 20MB (require tier at the 16MB default).
        // Re-measure: 1MB (below threshold) -> must NOT send.
        let mb = if n == 0 { 20.0 } else { 1.0 };
        Some(StorageMeasurement {
            jsonl_bytes: Some(mb * 1024.0 * 1024.0),
            ..Default::default()
        })
    };
    let sends: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sends2 = sends.clone();
    let send = move |to: &str, args: &[String]| -> Option<String> {
        sends2
            .lock()
            .expect("sends")
            .push(format!("{to}:{}", args.join(" ")));
        Some("letter-x".to_string())
    };
    let mut st = json!({});
    let out = run_watchdog_overlimit_check(OverlimitCheckParams {
        root: root.clone(),
        member: &sup,
        position: Some("supervisor".to_string()),
        is_s_mode: false,
        native_id: Some("sess-sup".to_string()),
        settings: codinghub_rpc_types::RotateSettings::default(),
        seat_idle: true,
        check_idle_fn: None,
        measure_storage: Some(&measure),
        read_mail_fn: None,
        send_typed_fn: Some(&send),
        on_event: None,
        st: &mut st,
        now_ms: T0,
        env: None,
        kick_fn: None,
    });
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "must re-measure before sending, calls={}",
        calls.load(Ordering::SeqCst)
    );
    assert_ne!(out.action, "send_require", "{out:?}");
    assert_ne!(out.action, "send_advise", "{out:?}");
    assert!(
        sends.lock().expect("sends").is_empty(),
        "no letter may be sent on a stale measurement: {:?}",
        sends.lock().expect("sends")
    );
}

// ---------------------------------------------------------------------------
// §4.4 held-letter release: failures are skipped, never counted
// ---------------------------------------------------------------------------

#[test]
fn release_held_rotate_letters_failure_not_counted() {
    use codinghub_lifecycle::watchdog::release_held_rotate_letters;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let queue = root.join("work").join("mail").join("leader").join("queue");
    let letter = queue.join("m1.json");
    let body = "{\"id\":\"m1\",\"from\":\"leader\",\"state\":\"queued\",\"holdReason\":\"awaiting_rotate\",\"holdSince\":1000,\"lastNotifyAttemptAt\":1000,\"notifiedAt\":1000}\n";
    write_file(&letter, body);

    // Read-only queue dir: the transition write fails.
    std::fs::set_permissions(&queue, std::fs::Permissions::from_mode(0o555))
        .expect("chmod ro");
    let kicks = Arc::new(Mutex::new(0usize));
    let kicks2 = kicks.clone();
    let kick = move |_root: &Path, _role: &str| {
        *kicks2.lock().expect("kicks") += 1;
    };
    let released = release_held_rotate_letters(&root, "leader", Some(&kick));
    std::fs::set_permissions(&queue, std::fs::Permissions::from_mode(0o755))
        .expect("chmod back");
    assert_eq!(released, 0, "failed transition must not count as released");
    assert_eq!(*kicks.lock().expect("kicks"), 0, "no kick without release");
    assert_eq!(
        std::fs::read_to_string(&letter).expect("letter intact"),
        body,
        "markers must remain untouched on failure"
    );

    // Writable again: release lands, markers clear, kick fires once.
    let released = release_held_rotate_letters(&root, "leader", Some(&kick));
    assert_eq!(released, 1);
    assert_eq!(*kicks.lock().expect("kicks"), 1);
    let after: Value =
        serde_json::from_str(&std::fs::read_to_string(&letter).expect("letter")).expect("json");
    assert_eq!(after["holdReason"], Value::Null, "{after}");
    assert_eq!(after["holdSince"], Value::Null, "{after}");
    assert_eq!(after["lastNotifyAttemptAt"], Value::Null, "{after}");
}

// ---------------------------------------------------------------------------
// §4.5 half-dead duration parsing matrix + missing status-file age
// ---------------------------------------------------------------------------

#[test]
fn half_dead_duration_matrix_and_missing_status_age() {
    use codinghub_lifecycle::watchdog::{
        parse_half_dead_reset_until_ms, status_file_age_min,
    };
    let now = T0;
    let minute = 60_000i64;
    // Composite forms, with and without spaces.
    assert_eq!(
        parse_half_dead_reset_until_ms("resets in 2h30m", now),
        Some(now + 150 * minute)
    );
    assert_eq!(
        parse_half_dead_reset_until_ms("resets in 2h 30m", now),
        Some(now + 150 * minute)
    );
    assert_eq!(
        parse_half_dead_reset_until_ms("resets in 2 hours 30 minutes", now),
        Some(now + 150 * minute)
    );
    assert_eq!(
        parse_half_dead_reset_until_ms("try again in 45m", now),
        Some(now + 45 * minute)
    );
    assert_eq!(
        parse_half_dead_reset_until_ms("resets in 90m", now),
        Some(now + 90 * minute)
    );
    // Multiple claims: the earliest in the text wins.
    assert_eq!(
        parse_half_dead_reset_until_ms("available in 30m, resets in 2h", now),
        Some(now + 30 * minute)
    );
    assert_eq!(
        parse_half_dead_reset_until_ms("resets in 2h, available in 30m", now),
        Some(now + 120 * minute)
    );
    // A keyword not followed by `in <amount>` is skipped over.
    assert_eq!(
        parse_half_dead_reset_until_ms("resets at noon, try again in 10m", now),
        Some(now + 10 * minute)
    );
    // Out-of-window and unit-less forms yield nothing.
    assert_eq!(parse_half_dead_reset_until_ms("resets in 48h", now), None);
    assert_eq!(parse_half_dead_reset_until_ms("resets in soon", now), None);
    assert_eq!(parse_half_dead_reset_until_ms("", now), None);

    // Missing status file (mtime 0) ages as 0 minutes, never epoch-span.
    assert_eq!(status_file_age_min(now, 0), 0);
    assert_eq!(status_file_age_min(now, now), 0);
    assert_eq!(status_file_age_min(now, now - 30 * minute), 30);
}

// ---------------------------------------------------------------------------
// §4.6 plugin delegate: env wholesale replacement + visible output
// ---------------------------------------------------------------------------

#[test]
fn delegate_watchdog_env_replacement_and_output_visible() {
    use codinghub_lifecycle::plugin_watchdog_hook::{
        delegate_watchdog_if_overridden, DelegateOptions,
    };
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let base = dir.path();
    let plugins_dir = base.join("plugins");
    write_file(
        &plugins_dir.join("plugins.conf"),
        "plugin_alpha=1\n",
    );
    write_file(
        &plugins_dir.join("alpha").join("plugin.json"),
        r#"{"apiVersion":"plugin-api-v1","name":"alpha","switchKey":"plugin_alpha","overrides":{"watchdog":"hook.sh"}}"#,
    );
    let hook_path = plugins_dir.join("alpha").join("hook.sh");
    write_file(
        &hook_path,
        "#!/bin/sh\n\
         printf 'OUT:%s\\n' \"${DELEGATE_MARKER-missing}\"\n\
         printf 'ERR:%s\\n' \"${HOME-nohome}\" >&2\n\
         printf 'KEYS:%s\\n' \"$(env | cut -d= -f1 | sort | paste -sd,)\"\n\
         exit 3\n",
    );
    std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod");
    let parent_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let env = env_map(&[
        ("CODINGHUB_PLUGINS_DIR", &plugins_dir.to_string_lossy()),
        ("PATH", &parent_path),
        ("DELEGATE_MARKER", "present-123"),
    ]);
    let delegated = delegate_watchdog_if_overridden(
        Some("start"),
        &["--project-root".to_string(), base.to_string_lossy().to_string()],
        &DelegateOptions {
            env: Some(env),
            cwd: Some(base.to_path_buf()),
        },
    )
    .expect("delegated");
    assert_eq!(delegated.status, 3);
    let stdout = delegated.stdout.clone().unwrap_or_default();
    let stderr = delegated.stderr.clone().unwrap_or_default();
    // Output is returned, not swallowed.
    assert!(stdout.contains("OUT:present-123"), "stdout: {stdout}");
    assert!(stderr.contains("ERR:nohome"), "stderr: {stderr}");
    // Parent environment did not leak: HOME (present in the test
    // runner's env) is absent from the child's replaced env, and no
    // CODINGHUB_SUBCLI_* parent variables appear either.
    let keys_line = stdout
        .lines()
        .find(|l| l.starts_with("KEYS:"))
        .expect("keys line");
    assert!(!keys_line.contains("HOME"), "parent HOME leaked: {keys_line}");
    assert!(
        !keys_line.contains("CODINGHUB_SUBCLI"),
        "parent subcli vars leaked: {keys_line}"
    );
    assert!(keys_line.contains("DELEGATE_MARKER"), "{keys_line}");
    assert!(keys_line.contains("PATH"), "{keys_line}");
}


