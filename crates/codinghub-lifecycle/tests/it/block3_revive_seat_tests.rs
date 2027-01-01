//! Stage 185 M2 block-3 integration tests: seat-runtime poll/merge,
//! seat-env resolve/probe/sync/find, revive pure gates + lock +
//! heal/recycle through a `TerminalIo` double, and the RPC caller
//! gates for `seat.env` / `seatRuntime.poll` / `seat.revive`.
//! Everything writes only into `tempfile` isolation dirs (tempfile
//! honours `$TMPDIR`); observations, `/proc` trees and terminal I/O
//! are fakes — no real process, terminal or host config is touched.

use codinghub_lifecycle::revive::{
    CorpseTerminal, HealContext, HealOutcome, IsolatedObs, KeyringLocked, LegacyBusy,
    NeedsHealOptions, RecycleContext, ReviveMemberObs, RuntimeOverride, SendShellOptions,
    WaitReadyOptions, acquire_revive_lock_with, build_preserved_label_args,
    ensure_isolated_script_has_resume_arg, evaluate_recycle_core_gate, heal_member, is_pid_alive,
    maybe_clear_stale_agy_keyring_cache, member_lifecycle_state, needs_heal,
    query_core_seat_state_for_revive, recycle_member, resolve_isolated_revive_command, resume_argv,
    select_owned_corpse_shell, shell_single_quote, update_roster_hc_term, wait_for_engine_ready,
};
use codinghub_lifecycle::seat_env::{
    ProbeOptions, ResolveSeatAccountHomeParams, SyncAllOptions, SyncOptions,
    find_persisted_seat_env, foreground_is_seat_engine, probe_live_seat_env,
    resolve_seat_account_home, sync_all_active_projects_seat_env, sync_project_seat_env,
};
use codinghub_lifecycle::seat_runtime::{
    FreshRuntime, PollAllOptions, PollOptions, get_seat_runtime_path, merge_member_runtime,
    merge_member_runtime_value, poll_all_projects_seat_runtime, poll_project_seat_runtime,
    read_seat_runtime_members,
};
use codinghub_lifecycle::traits::{TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest};
use codinghub_lifecycle::watchdog::TerminalObservation;
use codinghub_lifecycle::{LifecycleService, TerminalIo};
use codinghub_project::roster::{RosterMember, SeatEnv};
use codinghub_rpc_types::CoreRpcError;
use codinghub_rpc_types::caller::VerifiedCaller;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type StringLog = Arc<Mutex<Vec<String>>>;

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

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn test_env(home: &Path) -> HashMap<String, String> {
    env_map(&[("CODINGHUB_TEST", "1"), ("HOME", &home.to_string_lossy())])
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, content).expect("write");
}

const ROSTER_LEADER: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n";

const ROSTER_TWO: &str = "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| supervisor | supervisor | codex | t-sup | sess-sup | — | — | local | 在岗 | |\n";

fn write_roster(root: &Path, text: &str) {
    write_file(&root.join("ledger").join("roster.md"), text);
}

fn member(name: &str, engine: &str, hc_term: &str, native: &str) -> RosterMember {
    RosterMember::new(
        name, name, engine, hc_term, native, "—", "—", "local", "在岗", "",
    )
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

fn scalar(m: &codinghub_rpc_types::SeatRuntimeMember, which: &str) -> Option<String> {
    let f = match which {
        "model" => &m.model,
        "effort" => &m.effort,
        "readAt" => &m.read_at,
        _ => &m.native_id,
    };
    f.clone().flatten()
}

#[derive(Default, Clone)]
struct FakeTerminalIo {
    calls: StringLog,
    screens: HashMap<String, String>,
    start_addr: Option<String>,
    start_name: Option<String>,
    start_status: i32,
    start_out: String,
    start_err: String,
    snapshots: Vec<TerminalSnapshot>,
}

impl FakeTerminalIo {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            screens: HashMap::new(),
            start_addr: Some("a-new".to_string()),
            start_name: Some("leader".to_string()),
            start_status: 0,
            start_out: String::new(),
            start_err: String::new(),
            snapshots: Vec::new(),
        }
    }
    fn log(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }
    fn count_with(&self, prefix: &str) -> usize {
        self.log().iter().filter(|c| c.starts_with(prefix)).count()
    }
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        self.calls.lock().expect("calls").push("list".to_string());
        Ok(self.snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("get:{term}"));
        Ok(self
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
        self.calls
            .lock()
            .expect("calls")
            .push(format!("read:{term}"));
        match self.screens.get(term) {
            Some(t) => Ok(t.clone()),
            None => Err(CoreRpcError::internal("no screen")),
        }
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.calls
            .lock()
            .expect("calls")
            .push(format!("write:{term}:{text}"));
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        self.calls.lock().expect("calls").push(format!(
            "start:{}:{}",
            req.role,
            req.engine.clone().unwrap_or_default()
        ));
        Ok(TerminalStartOutcome {
            terminal: Some(TerminalSnapshot {
                role: req.role.clone(),
                name: self.start_name.clone(),
                hc_term: req.role.clone(),
                address: self.start_addr.clone(),
                engine: req.engine.clone().unwrap_or_default(),
                live: true,
                ..Default::default()
            }),
            stdout: self.start_out.clone(),
            stderr: self.start_err.clone(),
            exit_code: self.start_status,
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

struct FixedSeatStateSource {
    value: Option<serde_json::Value>,
    called: Arc<Mutex<bool>>,
}

impl codinghub_lifecycle::SeatStateSource for FixedSeatStateSource {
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
        *self.called.lock().expect("called") = true;
        Ok(self.value.clone())
    }
}

fn caller(seat: Option<&str>, position: Option<&str>, is_subcli: bool) -> VerifiedCaller {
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

// ---------------------------------------------------------------------------
// seat_runtime
// ---------------------------------------------------------------------------

#[test]
fn merge_member_runtime_matrix() {
    use codinghub_lifecycle::seat_runtime::runtime_member;
    let prev = runtime_member(
        Some("m-old".into()),
        Some("high".into()),
        Some("t0".into()),
        Some("sess-1".into()),
    );
    // Fresh model wins, effort kept (same native), readAt refreshed.
    let merged = merge_member_runtime(
        Some(&prev),
        Some("sess-1"),
        Some(&FreshRuntime {
            model: Some("m-new".into()),
            effort: None,
        }),
        Some("t1"),
    );
    assert_eq!(scalar(&merged, "model").as_deref(), Some("m-new"));
    assert_eq!(scalar(&merged, "effort").as_deref(), Some("high"));
    assert_eq!(scalar(&merged, "readAt").as_deref(), Some("t1"));
    // All-fresh-empty + same native -> prev verbatim.
    let kept = merge_member_runtime(Some(&prev), Some("sess-1"), None, Some("t2"));
    assert_eq!(kept, prev);
    // Native changed + all empty -> voided.
    let voided = merge_member_runtime(
        Some(&prev),
        Some("sess-2"),
        Some(&FreshRuntime::default()),
        Some("t3"),
    );
    assert_eq!(scalar(&voided, "model"), None);
    assert_eq!(scalar(&voided, "readAt"), None);
    assert_eq!(scalar(&voided, "nativeId").as_deref(), Some("sess-2"));
    // No prev + fresh effort only -> model stays null.
    let fresh = merge_member_runtime(
        None,
        Some("sess-9"),
        Some(&FreshRuntime {
            model: None,
            effort: Some("low".into()),
        }),
        Some("t4"),
    );
    assert_eq!(scalar(&fresh, "model"), None);
    assert_eq!(scalar(&fresh, "effort").as_deref(), Some("low"));
    // Placeholder tokens count as empty (JS cleanText).
    let ph = merge_member_runtime(
        Some(&prev),
        Some("sess-1"),
        Some(&FreshRuntime {
            model: Some("—".into()),
            effort: Some("-".into()),
        }),
        Some("t5"),
    );
    assert_eq!(ph, prev);
    // Raw-value form: numeric model stringifies (JS cleanScalar).
    let raw = merge_member_runtime_value(
        None,
        Some(&json!("sess-n")),
        Some(&json!({"model": 123, "effort": "high"})),
        Some(&json!("t6")),
    );
    assert_eq!(scalar(&raw, "model").as_deref(), Some("123"));
    assert_eq!(scalar(&raw, "readAt").as_deref(), Some("t6"));
}

#[test]
fn seat_runtime_persistence_roundtrip_and_corrupt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    // Corrupt / non-object entries sanitize away; numbers stringify.
    write_file(
        &get_seat_runtime_path(&root),
        "{\"updatedAt\":\"t0\",\"members\":{\"leader\":{\"model\":7,\"effort\":\"high\",\"readAt\":\"t0\",\"nativeId\":\"sess-leader\"},\"bad\":[1,2],\"ghost\":\"x\"}}",
    );
    let members = read_seat_runtime_members(&root);
    assert_eq!(members.len(), 1);
    assert_eq!(scalar(&members["leader"], "model").as_deref(), Some("7"));

    let env = test_env(&home);
    let opts = PollOptions {
        env: Some(env.into_iter().collect()),
        home_dir: Some(home.clone()),
        now_iso: Some("2026-12-24T00:00:00.000Z".to_string()),
        get_terminal: Some(Arc::new(|_term| Some(obs_live(&["claude"], &[], Some(10))))),
        resolve_runtime: Some(Arc::new(|_engine, _probe| FreshRuntime {
            model: Some("m1".to_string()),
            effort: Some("high".to_string()),
        })),
        ..Default::default()
    };
    let r1 = poll_project_seat_runtime(&root, &opts);
    assert!(r1.ok, "poll failed: {:?}", r1.error);
    assert!(r1.changed);
    assert_eq!(r1.count, 1);
    assert_eq!(
        scalar(&r1.members["leader"], "model").as_deref(),
        Some("m1")
    );
    let persisted = read_seat_runtime_members(&root);
    assert_eq!(scalar(&persisted["leader"], "model").as_deref(), Some("m1"));
    assert_eq!(
        scalar(&persisted["leader"], "readAt").as_deref(),
        Some("2026-12-24T00:00:00.000Z")
    );
    // found | File ends with newline (JS JSON.stringify + \n).
    let raw = std::fs::read_to_string(get_seat_runtime_path(&root)).expect("read file");
    assert!(raw.ends_with('\n'));
    // Second identical poll: unchanged.
    let r2 = poll_project_seat_runtime(&root, &opts);
    assert!(r2.ok && !r2.changed);
}

#[test]
fn seat_runtime_poll_dead_terminal_preserves_and_all_projects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    write_file(
        &get_seat_runtime_path(&root),
        "{\"updatedAt\":\"t0\",\"members\":{\"leader\":{\"model\":\"m-old\",\"effort\":\"high\",\"readAt\":\"t0\",\"nativeId\":\"sess-leader\"}}}",
    );
    let env = test_env(&home);
    let fake = Arc::new(FakeTerminalIo::new());
    let opts = PollOptions {
        env: Some(env.into_iter().collect()),
        home_dir: Some(home.clone()),
        now_iso: Some("t-new".to_string()),
        terminal_io: Some(fake.clone() as Arc<dyn TerminalIo>),
        get_terminal: Some(Arc::new(|_term| {
            let mut g = obs_live(&["bash"], &[], None);
            g.state = Some("dead".to_string());
            Some(g)
        })),
        resolve_runtime: Some(Arc::new(|_, _| FreshRuntime::default())),
        ..Default::default()
    };
    let r = poll_project_seat_runtime(&root, &opts);
    assert!(r.ok);
    assert!(!r.changed, "dead terminal must not refresh readAt");
    assert_eq!(
        scalar(&r.members["leader"], "model").as_deref(),
        Some("m-old")
    );
    assert_eq!(
        scalar(&r.members["leader"], "readAt").as_deref(),
        Some("t0")
    );

    // --all over a registry with a missing project skipped.
    let root2 = dir.path().join("p2");
    write_roster(&root2, ROSTER_LEADER);
    let registry = dir.path().join("projects.json");
    write_file(
        &registry,
        &serde_json::to_string(&json!({"projects": [{"dir": root.to_string_lossy()}, {"dir": root2.to_string_lossy()}, {"dir": "/tmp/ch185-does-not-exist-xyz"}]})).expect("registry json"),
    );
    let all = poll_all_projects_seat_runtime(&PollAllOptions {
        poll: opts.clone(),
        registry_path: Some(registry),
    });
    assert!(all.ok);
    assert_eq!(all.projects.len(), 2);
    assert_eq!(all.count, 2);
}

// ---------------------------------------------------------------------------
// seat_env
// ---------------------------------------------------------------------------

#[test]
fn resolve_seat_account_home_multi_engine() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).expect("mkdir home");
    let labels = |pairs: &[(&str, String)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    };
    let base = |engine: &str| ResolveSeatAccountHomeParams {
        engine: Some(engine.to_string()),
        labels: BTreeMap::new(),
        proc_config_dir: None,
        persisted_seat_env: None,
        isolated: false,
        host_home: Some(home.clone()),
    };
    // claude: account_home label wins and expands ~.
    let mut p = base("claude");
    p.labels = labels(&[("agent_panel.account_home", "~/acc-claude".into())]);
    assert_eq!(
        resolve_seat_account_home(&p).as_deref(),
        Some(home.join("acc-claude").to_string_lossy().as_ref())
    );
    // codex: instance_dir label is the second candidate.
    let mut p = base("codex");
    p.labels = labels(&[("agent_panel.instance_dir", "~/inst-codex".into())]);
    assert!(resolve_seat_account_home(&p).is_some());
    // kimi: proc config dir candidate.
    let mut p = base("kimi");
    p.proc_config_dir = Some("~/acc-kimi".into());
    assert!(resolve_seat_account_home(&p).is_some());
    // grok: persisted accountHome is the last resort.
    let mut p = base("grok");
    p.persisted_seat_env = Some(SeatEnv {
        name: "x".into(),
        engine: "grok".into(),
        native_id: "n".into(),
        account_home: Some("~/acc-grok".into()),
        instance_dir: None,
    });
    assert!(resolve_seat_account_home(&p).is_some());
    // Isolated / unknown engine / host home / host-native / empty.
    let mut p = base("claude");
    p.isolated = true;
    p.labels = labels(&[("agent_panel.account_home", "~/acc".into())]);
    assert_eq!(resolve_seat_account_home(&p), None);
    let mut p = base("pi");
    p.labels = labels(&[("agent_panel.account_home", "~/acc".into())]);
    assert_eq!(resolve_seat_account_home(&p), None);
    let mut p = base("claude");
    p.labels = labels(&[("agent_panel.account_home", "~".into())]);
    assert_eq!(resolve_seat_account_home(&p), None);
    let mut p = base("claude");
    p.labels = labels(&[("agent_panel.account_home", "~/.claude".into())]);
    assert_eq!(resolve_seat_account_home(&p), None);
    assert_eq!(resolve_seat_account_home(&base("claude")), None);
}

#[test]
fn foreground_is_seat_engine_matrix() {
    let claude = obs_live(&["claude", "--resume", "x"], &[], None);
    assert!(foreground_is_seat_engine(Some("claude"), &claude));
    let bash = obs_live(&["bash"], &[], None);
    assert!(!foreground_is_seat_engine(Some("claude"), &bash));
    let dash_bash = obs_live(&["-bash"], &[], None);
    assert!(!foreground_is_seat_engine(Some("claude"), &dash_bash));
    let codex = obs_live(&["/usr/local/bin/codex", "resume", "x"], &[], None);
    assert!(foreground_is_seat_engine(Some("codex"), &codex));
    let kimi = obs_live(&["kimi-code"], &[], None);
    assert!(foreground_is_seat_engine(Some("kimi"), &kimi));
    let py = obs_live(&["python3"], &[], None);
    assert!(!foreground_is_seat_engine(Some("claude"), &py));
    let empty = obs_live(&[], &[], None);
    assert!(!foreground_is_seat_engine(Some("claude"), &empty));
    assert!(!foreground_is_seat_engine(None, &claude));
}

fn fake_proc_with_environ(proc_root: &Path, pid: i64, entries: &[(&str, &str)]) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).expect("mkdir proc");
    let mut content = String::new();
    for (k, v) in entries {
        content.push_str(&format!("{k}={v}\0"));
    }
    std::fs::write(dir.join("environ"), content).expect("write environ");
}

#[test]
fn probe_live_seat_env_fake_proc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let acc = home.join("acc");
    std::fs::create_dir_all(&acc).expect("mkdir acc");
    let proc_root = dir.path().join("proc");
    let env = test_env(&home);
    let m = member("leader", "claude", "t-leader", "sess-leader");
    let opts = ProbeOptions {
        home_dir: Some(home.clone()),
        proc_root: Some(proc_root.clone()),
        read_proc_env_var: None,
    };
    // Config dir from a readable /proc environ wins.
    fake_proc_with_environ(
        &proc_root,
        4242,
        &[
            ("HOME", &home.to_string_lossy()),
            ("CLAUDE_CONFIG_DIR", &acc.to_string_lossy()),
        ],
    );
    let info = obs_live(&["claude"], &[], Some(4242));
    let probed = probe_live_seat_env(&m, &info, &opts, &env).expect("probed");
    assert_eq!(
        probed.account_home.as_deref(),
        Some(acc.to_string_lossy().as_ref())
    );
    // Unset var + foreground confirmed engine -> native (null).
    fake_proc_with_environ(&proc_root, 4243, &[("HOME", &home.to_string_lossy())]);
    let info2 = obs_live(&["claude"], &[], Some(4243));
    let probed2 = probe_live_seat_env(&m, &info2, &opts, &env).expect("probed2");
    assert_eq!(probed2.account_home, None);
    // Unset var + foreground is a shell -> label fallback retained.
    let info3 = obs_live(
        &["bash"],
        &[("agent_panel.account_home", &acc.to_string_lossy())],
        Some(4243),
    );
    let probed3 = probe_live_seat_env(&m, &info3, &opts, &env).expect("probed3");
    assert_eq!(
        probed3.account_home.as_deref(),
        Some(acc.to_string_lossy().as_ref())
    );
    // Dead observation / human -> None.
    assert!(probe_live_seat_env(&m, &dead_obs(), &opts, &env).is_none());
    let human = member("human", "claude", "t-h", "s-h");
    assert!(probe_live_seat_env(&human, &info, &opts, &env).is_none());
    // agy: HOME from the live fg environ wins.
    let agy_member = member("leader", "agy", "t-leader", "sess-agy");
    fake_proc_with_environ(&proc_root, 4244, &[("HOME", "/some/agyhome")]);
    let info4 = obs_live(&["agy"], &[], Some(4244));
    let probed4 = probe_live_seat_env(&agy_member, &info4, &opts, &env).expect("probed4");
    assert_eq!(probed4.account_home.as_deref(), Some("/some/agyhome"));
}

const SEAT_ENV_SECTION_OLD: &str = "\n## 席位环境\n\n| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n|---|---|---|---|---|\n| leader | claude | sess-leader | ~/acc-old | — |\n";

#[test]
fn sync_project_seat_env_and_find_persisted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    let acc_old = home.join("acc-old");
    let acc_new = home.join("acc-new");
    std::fs::create_dir_all(&acc_old).expect("mkdir old");
    std::fs::create_dir_all(&acc_new).expect("mkdir new");
    write_roster(&root, &format!("{ROSTER_LEADER}{SEAT_ENV_SECTION_OLD}"));
    let proc_root = root.join("proc");
    let env = test_env(&home);
    let labels_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let labels_sink = labels_log.clone();
    let mk_opts = |proc_pid: i64, labels_sink: Arc<Mutex<Vec<String>>>| SyncOptions {
        env: Some(env.clone()),
        home_dir: Some(home.clone()),
        proc_root: Some(proc_root.clone()),
        read_proc_env_var: None,
        terminal_io: None,
        get_terminal: Some(Arc::new(move |_term| {
            Some(obs_live(&["claude"], &[], Some(proc_pid)))
        })),
        set_label: Some(Arc::new(move |term, key, value| {
            labels_sink
                .lock()
                .expect("labels")
                .push(format!("{term}:{key}={value}"));
            codinghub_lifecycle::LabelSetResult::success()
        })),
    };
    fake_proc_with_environ(
        &proc_root,
        7001,
        &[("CLAUDE_CONFIG_DIR", &acc_old.to_string_lossy())],
    );
    let r1 = sync_project_seat_env(&root, &mk_opts(7001, labels_sink.clone()));
    assert!(r1.ok, "sync1: {:?}", r1.error);
    assert_eq!(r1.seats.len(), 1);
    assert_eq!(
        r1.seats[0].account_home.as_deref(),
        Some(acc_old.to_string_lossy().as_ref())
    );
    // Switch the live config dir -> sync calibrates label + roster.
    fake_proc_with_environ(
        &proc_root,
        7002,
        &[("CLAUDE_CONFIG_DIR", &acc_new.to_string_lossy())],
    );
    let r2 = sync_project_seat_env(&root, &mk_opts(7002, labels_sink.clone()));
    assert!(r2.ok, "sync2: {:?}", r2.error);
    assert!(r2.changed);
    assert!(
        r2.labels_updated
            .iter()
            .any(|l| l.to == acc_new.to_string_lossy())
    );
    let roster_text =
        std::fs::read_to_string(root.join("ledger").join("roster.md")).expect("roster");
    assert!(roster_text.contains("~/acc-new"), "roster: {roster_text}");
    // Dead terminal retains the persisted record.
    let dead_opts = SyncOptions {
        get_terminal: Some(Arc::new(|_t| Some(dead_obs()))),
        ..mk_opts(7002, labels_sink.clone())
    };
    let r3 = sync_project_seat_env(&root, &dead_opts);
    assert!(r3.ok);
    let roster_text =
        std::fs::read_to_string(root.join("ledger").join("roster.md")).expect("roster");
    assert!(roster_text.contains("~/acc-new"));

    // findPersistedSeatEnv: root/text/list sources + strict matching.
    let hit = find_persisted_seat_env(
        &codinghub_lifecycle::seat_env::PersistedSeatEnvSource::Root(root.clone()),
        Some("leader"),
        Some("claude"),
        Some("sess-leader"),
        &home,
        &env,
    );
    assert!(hit.is_some());
    assert_eq!(
        hit.expect("hit").account_home.as_deref(),
        Some(acc_new.to_string_lossy().as_ref())
    );
    assert!(
        find_persisted_seat_env(
            &codinghub_lifecycle::seat_env::PersistedSeatEnvSource::Root(root.clone()),
            Some("leader"),
            Some("codex"),
            None,
            &home,
            &env,
        )
        .is_none()
    );
    assert!(
        find_persisted_seat_env(
            &codinghub_lifecycle::seat_env::PersistedSeatEnvSource::Root(root.clone()),
            Some("human"),
            None,
            None,
            &home,
            &env,
        )
        .is_none()
    );
    let from_text = find_persisted_seat_env(
        &codinghub_lifecycle::seat_env::PersistedSeatEnvSource::RosterText(roster_text),
        Some("leader"),
        None,
        None,
        &home,
        &env,
    );
    assert!(from_text.is_some());
    let _ = labels_log;
}

#[test]
fn sync_all_active_projects_skips_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root1 = dir.path().join("p1");
    let root2 = dir.path().join("p2");
    write_roster(&root1, ROSTER_LEADER);
    write_roster(&root2, ROSTER_LEADER);
    let home = dir.path().join("home");
    let registry = dir.path().join("projects.json");
    write_file(
        &registry,
        &serde_json::to_string(&json!({"projects": [{"dir": root1.to_string_lossy()}, {"dir": root2.to_string_lossy()}, {"dir": "/tmp/ch185-nope-xyz"}]})).expect("registry json"),
    );
    let env = test_env(&home);
    let result = sync_all_active_projects_seat_env(&SyncAllOptions {
        sync: SyncOptions {
            env: Some(env),
            home_dir: Some(home),
            get_terminal: Some(Arc::new(|_t| Some(dead_obs()))),
            ..Default::default()
        },
        registry_path: Some(registry),
    });
    assert!(result.ok);
    assert_eq!(result.projects.len(), 2);
}

// ---------------------------------------------------------------------------
// revive: pure functions
// ---------------------------------------------------------------------------

#[test]
fn revive_core_gate_and_query() {
    let env = env_map(&[]);
    assert_eq!(
        codinghub_lifecycle::revive::revive_core_state_mode(&env),
        "core"
    );
    let legacy_env = env_map(&[("CODINGHUB_STATE_FOR_REVIVE", " Legacy ")]);
    assert_eq!(
        codinghub_lifecycle::revive::revive_core_state_mode(&legacy_env),
        "legacy"
    );

    let busy = LegacyBusy {
        busy: true,
        why: Some("hc status=working".into()),
    };
    let g = evaluate_recycle_core_gate(None, Some(&busy), "legacy");
    assert!(!g.allow && g.busy && g.source == "legacy" && g.why == "hc status=working");
    let g = evaluate_recycle_core_gate(None, None, "legacy");
    assert!(g.allow && g.why == "legacy_idle");
    let g = evaluate_recycle_core_gate(None, None, "core");
    assert!(!g.allow && g.source == "core_unavailable" && g.why.contains("fail-closed"));
    let g = evaluate_recycle_core_gate(
        Some(&json!({"state":"idle","probeTier":"degraded"})),
        None,
        "core",
    );
    assert!(!g.allow && g.source == "core_degraded");
    let g = evaluate_recycle_core_gate(
        Some(&json!({"state":"unknown","unknownReason":"no-proc"})),
        None,
        "core",
    );
    assert!(
        !g.allow
            && g.source == "core_unknown"
            && g.why == "core state=unknown:no-proc（fail-closed）"
    );
    let g = evaluate_recycle_core_gate(
        Some(&json!({"state":"idle","probeTier":"ok"})),
        None,
        "core",
    );
    assert!(g.allow && g.source == "core" && g.why == "core state=idle");
    let g = evaluate_recycle_core_gate(
        Some(&json!({"state":"working","reasons":["a","b"]})),
        None,
        "core",
    );
    assert!(!g.allow && g.why == "core state=working (a,b)");

    let m = member("leader", "claude", "t1", "s1");
    // Legacy short-circuits the source (never queried).
    let called = Arc::new(Mutex::new(false));
    let source = FixedSeatStateSource {
        value: Some(json!({"state": "idle"})),
        called: Arc::clone(&called),
    };
    assert!(query_core_seat_state_for_revive(
        &m,
        &source,
        std::path::Path::new("/x"),
        &legacy_env,
        None
    )
    .is_none());
    assert!(!*called.lock().expect("called"));
    let got = query_core_seat_state_for_revive(
        &m,
        &source,
        std::path::Path::new("/x"),
        &env,
        None,
    )
    .expect("record");
    assert_eq!(got["state"], json!("idle"));
    let bad_source = FixedSeatStateSource {
        value: Some(json!(["not-object"])),
        called: Arc::new(Mutex::new(false)),
    };
    assert!(query_core_seat_state_for_revive(
        &m,
        &bad_source,
        std::path::Path::new("/x"),
        &env,
        None
    )
    .is_none());
    let empty_source = FixedSeatStateSource {
        value: None,
        called: Arc::new(Mutex::new(false)),
    };
    assert!(query_core_seat_state_for_revive(
        &m,
        &empty_source,
        std::path::Path::new("/x"),
        &env,
        None
    )
    .is_none());
}

fn corpse(
    name: Option<&str>,
    addr: Option<&str>,
    cwd: &str,
    fg: &str,
    labels: &[(&str, &str)],
) -> CorpseTerminal {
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

#[test]
fn select_owned_corpse_shell_matrix() {
    let cwd = "/work/proj";
    let terminals = vec![
        // Label-owned candidate first in list order.
        corpse(
            None,
            Some("a-label"),
            cwd,
            "bash",
            &[("codinghub.role", "leader")],
        ),
        // Exact own shell (priority 1) must win over list order.
        corpse(Some("t-leader"), Some("t-leader"), cwd, "zsh", &[]),
        // Foreign named shell.
        corpse(
            Some("t-other"),
            Some("a-other"),
            cwd,
            "bash",
            &[("ovis.tab", "other")],
        ),
        // Anonymous shell with no ownership labels.
        corpse(None, Some("a-anon"), cwd, "bash", &[]),
        // Own name but foreground is the engine itself.
        corpse(
            Some("leader"),
            Some("a-busy"),
            cwd,
            "claude --resume x",
            &[("codinghub.role", "leader")],
        ),
    ];
    let detail = |addr: &str| -> Option<codinghub_lifecycle::revive::CorpseTerminalDetail> {
        let fg = if addr == "a-busy" {
            "claude --resume x"
        } else {
            "bash"
        };
        Some(codinghub_lifecycle::revive::CorpseTerminalDetail {
            error: false,
            fg_argv: fg.to_string(),
            labels: if addr == "a-label" {
                [("codinghub.role".to_string(), "leader".to_string())]
                    .into_iter()
                    .collect()
            } else {
                BTreeMap::new()
            },
        })
    };
    let picked = select_owned_corpse_shell(
        &terminals,
        Some("leader"),
        Some("t-leader"),
        Some(cwd),
        &HashSet::new(),
        &HashSet::new(),
        &detail,
    )
    .expect("picked");
    assert_eq!(picked.terminal.address.as_deref(), Some("t-leader"));
    // Used corpses are skipped: fall to the label-owned candidate.
    let used: HashSet<String> = ["t-leader".to_string()].into_iter().collect();
    let picked2 = select_owned_corpse_shell(
        &terminals,
        Some("leader"),
        Some("t-leader"),
        Some(cwd),
        &HashSet::new(),
        &used,
        &detail,
    )
    .expect("picked2");
    assert_eq!(picked2.terminal.address.as_deref(), Some("a-label"));
    assert_eq!(
        picked2.labels.get("codinghub.role").map(String::as_str),
        Some("leader")
    );
    // Other seats' terminals are excluded by name/address.
    let others: HashSet<String> = ["a-label".to_string(), "t-leader".to_string()]
        .into_iter()
        .collect();
    assert!(
        select_owned_corpse_shell(
            &terminals,
            Some("leader"),
            Some("t-leader"),
            Some(cwd),
            &others,
            &HashSet::new(),
            &detail,
        )
        .is_none()
    );
    // No seat identity -> nothing.
    assert!(
        select_owned_corpse_shell(
            &terminals,
            None,
            None,
            Some(cwd),
            &HashSet::new(),
            &HashSet::new(),
            &detail
        )
        .is_none()
    );
    // cwd mismatch -> nothing.
    assert!(
        select_owned_corpse_shell(
            &terminals,
            Some("leader"),
            Some("t-leader"),
            Some("/elsewhere"),
            &HashSet::new(),
            &HashSet::new(),
            &detail
        )
        .is_none()
    );
}

#[test]
fn shell_single_quote_and_format_tokens() {
    assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
    assert_eq!(shell_single_quote(""), "''");
    assert_eq!(shell_single_quote("plain"), "'plain'");
    assert_eq!(
        codinghub_lifecycle::revive::format_resume_tokens(&[
            "--resume".into(),
            "a b".into(),
            "x=1".into()
        ]),
        "--resume 'a b' x=1"
    );
}

#[test]
fn ensure_isolated_script_has_resume_arg_cases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("run-session.sh");
    write_file(&script, "#!/bin/bash\nexport X=1\nexec claude --model m\n");
    let r = ensure_isolated_script_has_resume_arg(&script, Some("claude"), Some("sess-1"));
    assert!(
        r.ok && r.changed && r.reason == "inserted_resume_arg",
        "{r:?}"
    );
    let text = std::fs::read_to_string(&script).expect("read");
    assert!(
        text.contains("exec claude --model m --resume sess-1"),
        "{text}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&script)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let before = std::fs::read_to_string(&script).expect("read2");
    let r2 = ensure_isolated_script_has_resume_arg(&script, Some("claude"), Some("sess-1"));
    assert!(r2.ok && !r2.changed && r2.reason == "already_has_resume");
    assert_eq!(std::fs::read_to_string(&script).expect("read3"), before);
    // codex subcommand shape.
    let script2 = dir.path().join("codex-session.sh");
    write_file(&script2, "exec codex\n");
    let r3 = ensure_isolated_script_has_resume_arg(&script2, Some("codex"), Some("thr-1"));
    assert!(r3.changed);
    assert!(
        std::fs::read_to_string(&script2)
            .expect("read4")
            .contains("exec codex resume thr-1")
    );
    // No exec line / empty native / missing file / unknown engine.
    let script3 = dir.path().join("noexec.sh");
    write_file(&script3, "echo hi\n");
    let r4 = ensure_isolated_script_has_resume_arg(&script3, Some("claude"), Some("s"));
    assert!(r4.ok && r4.reason == "no_exec_line");
    let r5 = ensure_isolated_script_has_resume_arg(&script3, Some("claude"), Some("  "));
    assert!(r5.ok && r5.reason == "no_native_id");
    let r6 = ensure_isolated_script_has_resume_arg(
        &dir.path().join("missing.sh"),
        Some("claude"),
        Some("s"),
    );
    assert!(!r6.ok && r6.reason.starts_with("read_failed:"));
    let r7 = ensure_isolated_script_has_resume_arg(&script3, Some("no-such-engine"), Some("s"));
    assert!(r7.ok && r7.reason == "no_session_arg_template");
    // Quoted exec style -> inserted tokens are quoted too.
    let script4 = dir.path().join("quoted.sh");
    write_file(&script4, "exec \"claude\"\n");
    let r8 = ensure_isolated_script_has_resume_arg(&script4, Some("claude"), Some("sess-2"));
    assert!(r8.changed);
    let text4 = std::fs::read_to_string(&script4).expect("read5");
    assert!(text4.contains("'--resume' 'sess-2'"), "{text4}");
    // resume_argv over the bundled catalog.
    assert_eq!(
        resume_argv(Some("claude"), Some("sess-9"), false, false).as_deref(),
        Some("claude --resume sess-9")
    );
    assert_eq!(
        resume_argv(Some("claude"), Some("bad id!"), true, false),
        None
    );
    assert_eq!(resume_argv(Some("nope"), Some("x"), true, false), None);
}

#[test]
fn resolve_isolated_revive_command_sources() {
    let dir = tempfile::tempdir().expect("tempdir");
    let inst = dir.path().join("inst");
    let script = inst.join("run-session.sh");
    write_file(&script, "exec claude\n");
    let obs = IsolatedObs {
        engine: Some("claude".into()),
        native_id: Some("sess-1".into()),
        labels: [(
            "agent_panel.instance_dir".to_string(),
            inst.to_string_lossy().to_string(),
        )]
        .into_iter()
        .collect(),
        argv: String::new(),
        fg_argv: String::new(),
    };
    let r = resolve_isolated_revive_command(&obs, Some("fallback".into()), None);
    assert!(r.isolated && !r.from_persisted_seat_env);
    assert_eq!(
        r.cmd.as_deref(),
        Some(format!("bash '{}'", script.to_string_lossy()).as_str())
    );
    assert!(
        std::fs::read_to_string(&script)
            .expect("script")
            .contains("--resume sess-1")
    );
    // argv fallback.
    let obs2 = IsolatedObs {
        engine: Some("claude".into()),
        native_id: Some("sess-1".into()),
        labels: BTreeMap::new(),
        argv: format!("bash {}", script.to_string_lossy()),
        fg_argv: String::new(),
    };
    let r2 = resolve_isolated_revive_command(&obs2, Some("fallback".into()), None);
    assert!(r2.isolated && !r2.from_persisted_seat_env);
    // Persisted seat-env fallback (strict match).
    let persisted = SeatEnv {
        name: "leader".into(),
        engine: "claude".into(),
        native_id: "sess-1".into(),
        account_home: None,
        instance_dir: Some(inst.to_string_lossy().to_string()),
    };
    let obs3 = IsolatedObs {
        labels: BTreeMap::new(),
        ..obs2.clone()
    };
    let obs3 = IsolatedObs {
        argv: String::new(),
        ..obs3
    };
    let r3 = resolve_isolated_revive_command(&obs3, Some("fallback".into()), Some(&persisted));
    assert!(r3.isolated && r3.from_persisted_seat_env);
    let mut wrong = persisted.clone();
    wrong.engine = "codex".into();
    let r4 = resolve_isolated_revive_command(&obs3, Some("fallback".into()), Some(&wrong));
    assert!(!r4.isolated && r4.cmd.as_deref() == Some("fallback"));
}

#[test]
fn build_preserved_label_args_matrix() {
    let mut inherit = BTreeMap::new();
    inherit.insert("herdr.space".to_string(), "sp1".to_string());
    inherit.insert("agent_panel.x".to_string(), "1".to_string());
    inherit.insert("codinghub.lifecycle".to_string(), "rotating".to_string());
    inherit.insert("other".to_string(), "drop".to_string());
    let mut orig = BTreeMap::new();
    orig.insert(
        "codinghub.lifecycle".to_string(),
        "rotating_blocked".to_string(),
    );
    orig.insert("agent_panel.y".to_string(), "2".to_string());
    orig.insert("codinghub.agy_home".to_string(), "/h".to_string());
    orig.insert("herdr.space".to_string(), "orig-space".to_string());
    let args = build_preserved_label_args(Some(&inherit), &orig);
    assert_eq!(args[0..2], ["--label", "herdr.seen=0"]);
    assert_eq!(args[args.len() - 2..], ["--label", "codinghub.keep=1"]);
    assert!(args.contains(&"herdr.space=sp1".to_string()));
    assert!(args.contains(&"agent_panel.x=1".to_string()));
    assert!(args.contains(&"agent_panel.y=2".to_string()));
    assert!(args.contains(&"codinghub.agy_home=/h".to_string()));
    assert!(args.contains(&"codinghub.lifecycle=rotating_blocked".to_string()));
    assert!(!args.contains(&"codinghub.lifecycle=rotating".to_string()));
    assert!(!args.contains(&"other=drop".to_string()));
    assert!(!args.contains(&"herdr.space=orig-space".to_string()));
    let bare = build_preserved_label_args(None, &BTreeMap::new());
    assert_eq!(
        bare,
        vec!["--label", "herdr.seen=0", "--label", "codinghub.keep=1"]
    );
}

#[test]
fn maybe_clear_stale_agy_keyring_cache_cases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let host = dir.path().join("host");
    let marker = host.join(".gemini/antigravity-cli/cache/antigravity-keyring-unavailable");
    // No marker.
    let r = maybe_clear_stale_agy_keyring_cache(Some(&host), None, None);
    assert!(!r.cleared && r.reason == "no_marker");
    write_file(&marker, "");
    // Unknown probe verdict -> unknown, retained. (The no-probe path
    // now runs the real busctl probe whose verdict is
    // environment-dependent, so the deterministic case injects it.)
    let unknown: Arc<dyn Fn() -> KeyringLocked + Send + Sync> =
        Arc::new(|| KeyringLocked::Unknown);
    let r = maybe_clear_stale_agy_keyring_cache(Some(&host), Some(&unknown), None);
    assert!(!r.cleared && r.reason == "unknown" && marker.exists());
    // Locked -> retained.
    let locked: Arc<dyn Fn() -> KeyringLocked + Send + Sync> = Arc::new(|| KeyringLocked::Locked);
    let r = maybe_clear_stale_agy_keyring_cache(Some(&host), Some(&locked), None);
    assert!(!r.cleared && r.reason == "locked" && marker.exists());
    // Unlocked -> cleared + log.
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = logs.clone();
    let unlocked: Arc<dyn Fn() -> KeyringLocked + Send + Sync> =
        Arc::new(|| KeyringLocked::Unlocked);
    let r = maybe_clear_stale_agy_keyring_cache(
        Some(&host),
        Some(&unlocked),
        Some(&move |e: &str, d: &str| sink.lock().expect("logs").push(format!("{e}:{d}"))),
    );
    assert!(r.cleared && r.reason == "cleared" && !marker.exists());
    assert_eq!(logs.lock().expect("logs").len(), 1);
    // File-token host short-circuits before probing.
    write_file(&marker, "");
    write_file(
        &host.join(".gemini/antigravity-cli/antigravity-oauth-token"),
        "tok",
    );
    let r = maybe_clear_stale_agy_keyring_cache(Some(&host), Some(&unlocked), None);
    assert!(!r.cleared && r.reason == "file_token" && marker.exists());
    // Empty host.
    let r = maybe_clear_stale_agy_keyring_cache(None, None, None);
    assert!(!r.cleared && r.reason == "no_host");
}

#[test]
fn member_lifecycle_and_needs_heal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let rotating: BTreeMap<String, String> =
        [("codinghub.lifecycle".to_string(), "rotating".to_string())]
            .into_iter()
            .collect();
    assert_eq!(
        member_lifecycle_state(Some(&root), Some("leader"), &rotating).as_deref(),
        Some("rotating")
    );
    let blocked: BTreeMap<String, String> = [(
        "codinghub.lifecycle".to_string(),
        "rotating_blocked".to_string(),
    )]
    .into_iter()
    .collect();
    assert_eq!(
        member_lifecycle_state(Some(&root), Some("leader"), &blocked).as_deref(),
        Some("rotating_blocked")
    );
    assert_eq!(
        member_lifecycle_state(Some(&root), Some("leader"), &BTreeMap::new()),
        None
    );
    assert_eq!(
        member_lifecycle_state(None, Some("leader"), &rotating),
        None
    );

    let env = env_map(&[]);
    let mk_obs = |labels: BTreeMap<String, String>, fg: &[&str]| -> ReviveMemberObs {
        let mut g = obs_live(fg, &[], None);
        g.labels = labels;
        g.status_present = true;
        g.status_state = Some("working".to_string());
        ReviveMemberObs {
            member: member("leader", "claude", "t1", "s1"),
            g,
            core_seat_state: None,
            resume_runtime: None,
        }
    };
    // rotating yields to watchdog.
    assert!(!needs_heal(
        &mk_obs(rotating.clone(), &["bash"]),
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
    // core offline -> heal even though the pane looks working.
    let mut o = mk_obs(BTreeMap::new(), &["claude"]);
    o.core_seat_state = Some(json!({"state":"offline","probeTier":"ok","terminalLive":false}));
    assert!(needs_heal(
        &o,
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
    // core working + terminalLive -> no heal.
    let mut o = mk_obs(BTreeMap::new(), &["bash"]);
    o.core_seat_state = Some(json!({"state":"working","probeTier":"ok","terminalLive":true}));
    assert!(!needs_heal(
        &o,
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
    // status null + shell fg -> heal; engine fg -> no heal.
    let mut o = mk_obs(BTreeMap::new(), &["bash"]);
    o.g.status_present = false;
    o.g.status_state = None;
    assert!(needs_heal(
        &o,
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
    let mut o2 = mk_obs(BTreeMap::new(), &["claude"]);
    o2.g.status_present = false;
    o2.g.status_state = None;
    assert!(!needs_heal(
        &o2,
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
    // paused status wins over everything.
    let mut o3 = mk_obs(BTreeMap::new(), &["bash"]);
    o3.member.status = Some("⏸ 暂停".to_string());
    o3.g.error = true;
    assert!(!needs_heal(
        &o3,
        Some(&root),
        &NeedsHealOptions {
            env: Some(env.clone()),
            ..Default::default()
        }
    ));
}

#[test]
fn acquire_revive_lock_lifecycle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let proc_root = root.join("proc");
    // Fake live pid 424242.
    let pdir = proc_root.join("424242");
    std::fs::create_dir_all(&pdir).expect("mkdir proc pid");
    std::fs::write(pdir.join("stat"), "424242 (fake) S 0 0 0").expect("stat");
    assert!(is_pid_alive(424242, &proc_root));
    assert!(!is_pid_alive(424243, &proc_root));

    let mut first = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        1000,
        424242,
        &proc_root,
    );
    assert!(first.acquired);
    let owner_path = root.join("work/runtime/.revive-leader.lock/owner.json");
    assert!(owner_path.exists(), "owner file in work/runtime fallback");
    let owner: Value =
        serde_json::from_str(&std::fs::read_to_string(&owner_path).expect("owner")).expect("json");
    assert_eq!(owner["pid"], json!(424242));
    assert_eq!(owner["ts"], json!(1000));
    // Fresh + alive + different pid -> refused with holder pid.
    let second =
        acquire_revive_lock_with(Some(&root), Some("leader"), 180_000, 1100, 777, &proc_root);
    assert!(!second.acquired);
    assert_eq!(second.holder_pid, Some(424242));
    // Stale -> takeover.
    let third = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        1000 + 180_001,
        777,
        &proc_root,
    );
    assert!(third.acquired);
    let owner: Value = serde_json::from_str(&std::fs::read_to_string(&owner_path).expect("owner2"))
        .expect("json2");
    assert_eq!(owner["pid"], json!(777));
    // Dead holder (no proc entry) -> takeover even when fresh timestamps.
    let mut stale = acquire_revive_lock_with(
        Some(&root),
        Some("supervisor"),
        180_000,
        5000,
        999999,
        &proc_root,
    );
    assert!(stale.acquired);
    stale.release();
    let takeover = acquire_revive_lock_with(
        Some(&root),
        Some("supervisor"),
        180_000,
        5100,
        777,
        &proc_root,
    );
    // Lock dir was released above, so this is a fresh acquire.
    assert!(takeover.acquired);
    drop(takeover);
    // Broken lock dir (no owner.json) -> cleaned and re-acquired.
    let broken_dir = root.join("work/runtime/.revive-ghost.lock");
    std::fs::create_dir_all(&broken_dir).expect("mkdir broken");
    let recovered =
        acquire_revive_lock_with(Some(&root), Some("ghost"), 180_000, 6000, 777, &proc_root);
    assert!(recovered.acquired);
    drop(recovered);
    // Token-checked release: after the stale takeover above, `third`
    // owns the lock, so the previous holder's release must leave the
    // successor's lock directory untouched; the current owner's
    // drop is what removes it.
    first.release();
    assert!(
        root.join("work/runtime/.revive-leader.lock").exists(),
        "old holder release must not delete the successor's lock"
    );
    drop(third);
    assert!(!root.join("work/runtime/.revive-leader.lock").exists());
    // Missing root/role -> acquired no-op.
    let noop = acquire_revive_lock_with(None, Some("leader"), 180_000, 0, 1, &proc_root);
    assert!(noop.acquired && noop.holder_pid.is_none());
    let noop2 = acquire_revive_lock_with(Some(&root), Some(""), 180_000, 0, 1, &proc_root);
    assert!(noop2.acquired);
}

#[test]
fn update_roster_hc_term_write_and_miss() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let env = test_env(&home);
    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = logs.clone();
    update_roster_hc_term(
        &root,
        "leader",
        Some("t-leader"),
        "t-new",
        &env,
        &move |e, d| {
            sink.lock().expect("logs").push(format!("{e}|{d}"));
        },
    );
    let text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
    assert!(text.contains("t-new") && !text.contains("t-leader"));
    let logs = logs.lock().expect("logs");
    assert!(
        logs.iter()
            .any(|l| l.contains("映射回写") && l.contains("hcTerm t-leader → t-new")),
        "{logs:?}"
    );
    drop(logs);
    // Missing member logs a failure and leaves the file untouched.
    let before = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster2");
    let logs2: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink2 = logs2.clone();
    update_roster_hc_term(&root, "ghost", Some("t-x"), "t-y", &env, &move |e, d| {
        sink2.lock().expect("logs2").push(format!("{e}|{d}"));
    });
    assert_eq!(
        std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster3"),
        before
    );
    assert!(
        logs2
            .lock()
            .expect("logs2")
            .iter()
            .any(|l| l.contains("roster 回写"))
    );
}

#[test]
fn wait_for_engine_ready_outcomes() {
    // Non-herdrNative (unknown engine) skips.
    let r = wait_for_engine_ready("t1", "no-such-engine", &WaitReadyOptions::default());
    assert!(r.ready && r.skipped);
    // working -> idle (+settle) through the injected provider.
    let queue: Arc<Mutex<Vec<TerminalObservation>>> = Arc::new(Mutex::new({
        let mut working = obs_live(&["claude"], &[], None);
        working.status_present = true;
        working.status_state = Some("working".to_string());
        let mut idle = obs_live(&["claude"], &[], None);
        idle.status_present = true;
        idle.status_state = Some("idle".to_string());
        vec![working, idle]
    }));
    let queue2 = queue.clone();
    let sleeps: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let sleeps2 = sleeps.clone();
    let r = wait_for_engine_ready(
        "t1",
        "claude",
        &WaitReadyOptions {
            get_terminal: Some(Arc::new(move |_t| queue2.lock().expect("q").pop())),
            sleep_ms: Some(Arc::new(move |ms| sleeps2.lock().expect("s").push(ms))),
            poll_ms: Some(3),
            settle_ms: Some(7),
            max_ms: Some(5000),
            ..Default::default()
        },
    );
    assert!(r.ready && r.status.as_deref() == Some("idle"));
    assert!(sleeps.lock().expect("s").contains(&7));
    // blocked -> instant failure with the status string kept.
    let blocked = obs_live(&["claude"], &[], None);
    let mut blocked = blocked;
    blocked.status_present = true;
    blocked.status_state = Some("blocked".to_string());
    let r = wait_for_engine_ready(
        "t1",
        "claude",
        &WaitReadyOptions {
            get_terminal: Some(Arc::new(move |_t| Some(blocked.clone()))),
            sleep_ms: Some(Arc::new(|_| panic!("blocked must not sleep"))),
            ..Default::default()
        },
    );
    assert!(!r.ready && r.status.as_deref() == Some("blocked"));
    // Always working with maxMs=0 -> timed out.
    let working = {
        let mut g = obs_live(&["claude"], &[], None);
        g.status_present = true;
        g.status_state = Some("working".to_string());
        g
    };
    let r = wait_for_engine_ready(
        "t1",
        "claude",
        &WaitReadyOptions {
            get_terminal: Some(Arc::new(move |_t| Some(working.clone()))),
            sleep_ms: Some(Arc::new(|_| {})),
            max_ms: Some(0),
            ..Default::default()
        },
    );
    assert!(!r.ready && r.timed_out);
}

// ---------------------------------------------------------------------------
// heal / recycle through TerminalIo doubles
// ---------------------------------------------------------------------------

fn heal_ctx_base(root: &Path, home: &Path, fake: Arc<FakeTerminalIo>) -> HealContext {
    let env = test_env(home);
    let mut ctx = HealContext::new(fake as Arc<dyn TerminalIo>, true);
    ctx.root = root.to_path_buf();
    ctx.members = vec![member("leader", "claude", "t-leader", "sess-leader")];
    ctx.env = Some(env);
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

struct StubMailSender;

impl codinghub_lifecycle::MailSender for StubMailSender {
    fn send_mail(
        &self,
        _req: &codinghub_lifecycle::traits::OutboundMailRequest,
    ) -> Result<codinghub_lifecycle::traits::OutboundMailResult, codinghub_lifecycle::traits::MailSendError>
    {
        Ok(codinghub_lifecycle::traits::OutboundMailResult {
            mail_id: "mail-test".to_string(),
        })
    }
    fn read_mail(
        &self,
        _req: &codinghub_lifecycle::traits::ReadMailRequest,
    ) -> Result<codinghub_lifecycle::traits::ReadMailResult, codinghub_lifecycle::traits::MailSendError>
    {
        Ok(codinghub_lifecycle::traits::ReadMailResult::default())
    }
    fn kick_mail(
        &self,
        _project_root: &Path,
        _to: &str,
    ) -> Result<(), codinghub_lifecycle::traits::MailSendError> {
        Ok(())
    }
}

#[test]
fn heal_member_new_shell_via_terminal_io() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let fake = Arc::new(FakeTerminalIo::new());
    let mut ctx = heal_ctx_base(&root, &home, fake.clone());
    let reset_seen: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(Vec::new()));
    let reset_sink = reset_seen.clone();
    ctx.reset_pty = Some(Arc::new(move |pid| {
        reset_sink.lock().expect("reset").push(pid)
    }));
    let keys_seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let keys_sink = keys_seen.clone();
    ctx.send_keys = Some(Arc::new(move |term, key| {
        keys_sink
            .lock()
            .expect("keys")
            .push(format!("{term}:{key}"));
    }));
    ctx.get_terminal = Some(Arc::new(|_term| {
        // New shell poll (fg bash, pid 555) + startup verify (engine fg).
        let mut g = obs_live(&["bash"], &[], Some(555));
        g.pid = Some(555);
        Some(g)
    }));
    // The verify loop needs an engine foreground: sequence via a
    // stateful provider keyed on call count.
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |_term| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        if *n <= 1 {
            let g = obs_live(&["bash"], &[], Some(555));
            Some(g)
        } else {
            let mut g = obs_live(&["claude"], &[], Some(556));
            g.status_present = true;
            g.status_state = Some("working".to_string());
            Some(g)
        }
    }));
    ctx.set_label = Some(Arc::new(|_, _, _| {
        codinghub_lifecycle::LabelSetResult::success()
    }));
    ctx.seat_env_sync = Some(true);
    let mut obs = ReviveMemberObs {
        member: member("leader", "claude", "t-leader", "sess-leader"),
        g: dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    obs.member.home = None;
    let outcome = heal_member(&obs, &ctx).expect("heal");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.reason, "healed_new");
    assert_eq!(outcome.term.as_deref(), Some("leader"));
    assert_eq!(fake.count_with("start:"), 1);
    assert_eq!(fake.count_with("write:"), 1);
    let writes: Vec<String> = fake
        .log()
        .into_iter()
        .filter(|c| c.starts_with("write:"))
        .collect();
    assert!(writes[0].contains("--resume sess-leader"), "{}", writes[0]);
    assert!(writes[0].contains("printf"), "{}", writes[0]);
    assert!(writes[0].contains("a-new"), "{}", writes[0]);
    assert_eq!(
        fake.count_with("stop:"),
        0,
        "dead obs must not stop the old term"
    );
    assert!(reset_seen.lock().expect("reset").contains(&555));
    // Roster hcTerm rewritten to the started terminal name.
    let text = std::fs::read_to_string(root.join("ledger/roster.md")).expect("roster");
    assert!(text.contains("| leader |"));
    // Lock released on every path.
    assert!(!root.join("work/runtime/.revive-leader.lock").exists());
    let _ = keys_seen;
}

#[test]
fn heal_member_corpse_reuse_via_terminal_io() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let fake = Arc::new(FakeTerminalIo::new());
    let mut ctx = heal_ctx_base(&root, &home, fake.clone());
    let root_s = root.to_string_lossy().to_string();
    ctx.list_corpses = Some(Arc::new(move || {
        vec![corpse(
            Some("t-leader"),
            Some("a-corpse"),
            &root_s,
            "bash",
            &[("codinghub.role", "leader")],
        )]
    }));
    // Provider calls: corpse detail fetch, still-shell recheck, then
    // startup verify (engine foreground from the third call on).
    let calls = Arc::new(Mutex::new(0usize));
    let calls2 = calls.clone();
    ctx.get_terminal = Some(Arc::new(move |term| {
        let mut n = calls2.lock().expect("calls");
        *n += 1;
        if term == "a-corpse" && *n <= 2 {
            // `hc get` is authoritative for labels: the corpse detail
            // carries its codinghub.role label (empty would mean empty).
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
    let obs = ReviveMemberObs {
        member: member("leader", "claude", "t-leader", "sess-leader"),
        g: dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    let outcome = heal_member(&obs, &ctx).expect("heal reuse");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(outcome.reason, "healed_reuse");
    assert_eq!(outcome.term.as_deref(), Some("t-leader"));
    assert_eq!(
        fake.count_with("start:"),
        0,
        "corpse reuse must not start a shell"
    );
    assert_eq!(fake.count_with("write:a-corpse"), 1);
    assert!(!root.join("work/runtime/.revive-leader.lock").exists());
}

#[test]
fn heal_member_early_rejects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let fake = Arc::new(FakeTerminalIo::new());
    let mut ctx = heal_ctx_base(&root, &home, fake.clone());
    ctx.get_terminal = Some(Arc::new(|_t| None));
    let base_obs = |m: RosterMember, g: TerminalObservation| ReviveMemberObs {
        member: m,
        g,
        core_seat_state: None,
        resume_runtime: None,
    };
    // paused
    let mut paused_member = member("leader", "claude", "t-leader", "sess-leader");
    paused_member.status = Some("⏸".to_string());
    let out = heal_member(&base_obs(paused_member, dead_obs()), &ctx).expect("paused");
    assert!(!out.ok && out.reason == "paused", "{out:?}");
    // rotating
    let mut g = dead_obs();
    g.labels
        .insert("codinghub.lifecycle".to_string(), "rotating".to_string());
    let out = heal_member(
        &base_obs(member("leader", "claude", "t-leader", "sess-leader"), g),
        &ctx,
    )
    .expect("rotating");
    assert!(!out.ok && out.reason == "rotating", "{out:?}");
    // broken: no scoped native file
    let mut ctx_broken = ctx.clone();
    ctx_broken.native_file_exists = Some(Arc::new(|_, _, _| false));
    let out = heal_member(
        &base_obs(
            member("leader", "claude", "t-leader", "sess-leader"),
            dead_obs(),
        ),
        &ctx_broken,
    )
    .expect("broken");
    assert!(
        !out.ok && out.reason == "broken" && out.detail.contains("在盘上找不到"),
        "{out:?}"
    );
    // survivor: native process still alive
    let mut ctx_survivor = ctx.clone();
    ctx_survivor.native_process_alive = Some(Arc::new(|_, _, _| true));
    let out = heal_member(
        &base_obs(
            member("leader", "claude", "t-leader", "sess-leader"),
            dead_obs(),
        ),
        &ctx_survivor,
    )
    .expect("survivor");
    assert!(!out.ok && out.reason == "survivor", "{out:?}");
    // account_home_missing: labelled home does not exist
    let mut g = dead_obs();
    g.labels.insert(
        "agent_panel.account_home".to_string(),
        root.join("missing-acc").to_string_lossy().to_string(),
    );
    let out = heal_member(
        &base_obs(member("leader", "claude", "t-leader", "sess-leader"), g),
        &ctx,
    )
    .expect("missing");
    assert!(!out.ok && out.reason == "account_home_missing", "{out:?}");
    assert_eq!(fake.count_with("start:"), 0);
}

#[test]
fn heal_member_locked_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let proc_root = root.join("proc");
    let pdir = proc_root.join("424242");
    std::fs::create_dir_all(&pdir).expect("mkdir");
    std::fs::write(pdir.join("stat"), "424242 (fake) S 0 0 0").expect("stat");
    let now = codinghub_lifecycle::traits::now_ms();
    let holder = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        now,
        424242,
        &proc_root,
    );
    assert!(holder.acquired);
    let fake = Arc::new(FakeTerminalIo::new());
    let mut ctx = heal_ctx_base(&root, &home, fake);
    ctx.proc_root = proc_root.clone();
    let obs = ReviveMemberObs {
        member: member("leader", "claude", "t-leader", "sess-leader"),
        g: dead_obs(),
        core_seat_state: None,
        resume_runtime: None,
    };
    // heal_member acquires with the real /proc; the fake holder pid
    // 424242 is absent there, so instead pre-seed the lock with the
    // current wall-clock pid of a controlled child… simpler: use
    // pid 1 in the fake proc AND rely on heal's /proc check seeing
    // pid 1 alive on this host. The seeded owner uses pid 1.
    drop(holder);
    std::fs::remove_dir_all(root.join("work/runtime/.revive-leader.lock")).ok();
    let holder = acquire_revive_lock_with(
        Some(&root),
        Some("leader"),
        180_000,
        now,
        1,
        Path::new("/proc"),
    );
    assert!(holder.acquired);
    let out = heal_member(&obs, &ctx).expect("locked heal");
    assert!(
        !out.ok && out.reason == "locked" && out.detail.contains("pid=1"),
        "{out:?}"
    );
    drop(holder);
}

#[test]
fn recycle_member_gate_and_force() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_LEADER);
    let make = |getter_value: Value, force: bool| -> (HealOutcome, Arc<FakeTerminalIo>) {
        write_roster(&root, ROSTER_LEADER); let fake = Arc::new(FakeTerminalIo::new());
        let mut heal = heal_ctx_base(&root, &home, fake.clone());
        let calls = Arc::new(Mutex::new(0usize));
        let calls2 = calls.clone();
        heal.get_terminal = Some(Arc::new(move |_t| {
            let mut n = calls2.lock().expect("calls");
            *n += 1;
            if *n <= 1 {
                Some(obs_live(&["bash"], &[], Some(555)))
            } else {
                let mut g = obs_live(&["claude"], &[], Some(556));
                g.status_present = true;
                g.status_state = Some("working".to_string());
                Some(g)
            }
        }));
        heal.set_label = Some(Arc::new(|_, _, _| {
            codinghub_lifecycle::LabelSetResult::success()
        }));
        let rctx = RecycleContext {
            heal,
            force,
            seat_state_source: Arc::new(FixedSeatStateSource {
                value: Some(getter_value.clone()),
                called: Arc::new(Mutex::new(false)),
            }),
            core_state_timeout_ms: None,
        };
        let mut g = obs_live(&["claude"], &[], Some(900));
        g.status_present = true;
        g.status_state = Some("idle".to_string());
        let obs = ReviveMemberObs {
            member: member("leader", "claude", "t-leader", "sess-leader"),
            g,
            core_seat_state: None,
            resume_runtime: None,
        };
        (recycle_member(&obs, &rctx).expect("recycle"), fake)
    };
    // Busy core state -> refused before any stop.
    let (out, fake) = make(json!({"state":"working","probeTier":"ok"}), false);
    assert!(
        !out.ok && out.reason == "busy" && out.detail.contains("不可回收"),
        "{out:?}"
    );
    assert_eq!(fake.count_with("stop:"), 0);
    // Idle -> recycled through heal (old terminal stopped once).
    let (out, fake) = make(json!({"state":"idle","probeTier":"ok"}), false);
    assert!(out.ok && out.reason == "healed_new", "{out:?}");
    assert_eq!(fake.count_with("stop:t-leader"), 1);
    assert_eq!(fake.count_with("write:"), 1);
    // Force overrides a busy gate.
    let (out, _fake) = make(json!({"state":"working","probeTier":"ok"}), true);
    assert!(out.ok, "{out:?}");
}

#[test]
fn send_shell_command_clean_wraps_and_skips() {
    let fake = Arc::new(FakeTerminalIo::new());
    let keys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let keys_sink = keys.clone();
    let r = codinghub_lifecycle::revive::send_shell_command_clean(
        "t1",
        "  claude --resume x",
        fake.as_ref(),
        &SendShellOptions {
            env: Some(env_map(&[])),
            send_keys: Some(Arc::new(move |term, key| {
                keys_sink
                    .lock()
                    .expect("keys")
                    .push(format!("{term}:{key}"));
            })),
            reset_pty: Some(Arc::new(|_pid| {})),
            shell_pid: Some(4242),
            ..Default::default()
        },
    );
    assert_eq!(r.status, 0);
    let writes = fake.log();
    assert!(
        writes.iter().any(|w| w.contains("write:t1:")
            && w.contains("printf")
            && w.contains(" claude --resume x")),
        "{writes:?}"
    );
    assert_eq!(keys.lock().expect("keys").as_slice(), ["t1:ctrl+c"]);
    // HC_BIN harness: draft keys are skipped entirely.
    let fake2 = Arc::new(FakeTerminalIo::new());
    let r2 = codinghub_lifecycle::revive::send_shell_command_clean(
        "t1",
        "echo hi",
        fake2.as_ref(),
        &SendShellOptions {
            env: Some(env_map(&[("HC_BIN", "/fake/hc")])),
            ..Default::default()
        },
    );
    assert_eq!(r2.status, 0);
    assert_eq!(fake2.count_with("write:"), 1);
}

// ---------------------------------------------------------------------------
// RPC gates + dispatch
// ---------------------------------------------------------------------------

#[test]
fn rpc_gates_and_dispatch_block3() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let home = root.join("home");
    write_roster(&root, ROSTER_TWO);
    let env = test_env(&home);
    let fake = Arc::new(FakeTerminalIo::new());
    let service = LifecycleService::new(
        root.clone(),
        root.join("rotate-settings.json"),
        fake as Arc<dyn TerminalIo>,
        Arc::new(StubMailSender),
        Arc::new(StubSeatStateSource),
    )
    .with_watchdog_env(env);
    let human = caller(None, None, false);
    let sub = caller(Some("leader"), Some("leader"), true);

    // seat.env gates.
    let p = codinghub_rpc_types::SeatEnvParams::default();
    let err = service.seat_env_sync(None, &p).expect_err("missing caller");
    assert_eq!(err.code, "CALLER_UNVERIFIED");
    assert_eq!(err.exit_code, 4);
    let err = service
        .seat_env_sync(Some(&sub), &p)
        .expect_err("subcli caller");
    assert_eq!(err.code, "SUBCLI_FORBIDDEN");
    assert_eq!(err.exit_code, 2);
    // seat.revive gates.
    let rp = codinghub_rpc_types::ReviveParams {
        name: Some("leader".to_string()),
        ..Default::default()
    };
    assert_eq!(
        service
            .seat_revive(None, &rp)
            .expect_err("missing")
            .exit_code,
        4
    );
    assert_eq!(
        service
            .seat_revive(Some(&sub), &rp)
            .expect_err("subcli")
            .exit_code,
        2
    );
    // seatRuntime.poll gates.
    assert_eq!(
        service
            .seat_runtime_poll_json(None, &json!({}))
            .expect_err("missing")
            .exit_code,
        4
    );
    assert_eq!(
        service
            .seat_runtime_poll_json(Some(&sub), &json!({}))
            .expect_err("subcli")
            .exit_code,
        2
    );

    // dispatch_json human paths.
    let v = service
        .dispatch_json(
            "seat.env",
            Some(&human),
            json!({"projectRoot": root.to_string_lossy()}),
        )
        .expect("seat.env dispatch");
    assert_eq!(v["ok"], json!(true));
    let v = service
        .dispatch_json(
            "seatRuntime.poll",
            Some(&human),
            json!({"projectRoot": root.to_string_lossy()}),
        )
        .expect("seatRuntime.poll dispatch");
    assert_eq!(v["ok"], json!(true));
    assert!(get_seat_runtime_path(&root).exists());
    // seat.revive unknown member -> INVALID_PARAMS exit 3.
    let err = service
        .dispatch_json(
            "seat.revive",
            Some(&human),
            json!({"projectRoot": root.to_string_lossy(), "name": "ghost"}),
        )
        .expect_err("unknown member");
    assert_eq!(err.exit_code, 3);
    // Unknown method still 2.
    let err = service
        .dispatch_json("seat.nope", Some(&human), json!({}))
        .expect_err("unknown");
    assert_eq!(err.exit_code, 2);
}

#[test]
fn i546_revive_offline_bare_shell_and_gates() {
    let dir = tempfile::tempdir().unwrap();
    let (root, home, pr) = (dir.path().to_path_buf(), dir.path().join("home"), dir.path().join("proc"));
    write_roster(&root, ROSTER_LEADER); write_file(&pr.join("uptime"), "1000.00 1000.00\n");
    for (pid, ticks) in [(5001u32, 95500u64), (5002u32, 99000u64)] {
        write_file(&pr.join(format!("{pid}/stat")), &format!("{pid} (bash) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {ticks}\n")); write_file(&pr.join(format!("{pid}/cmdline")), "bash\0");
    }
    let gate = evaluate_recycle_core_gate(Some(&json!({"state":"offline","probeTier":"degraded"})), None, "core");
    assert_eq!((gate.allow, gate.busy, gate.source.as_str()), (true, false, "core"));
    let mk = |pid: i64, core: Option<Value>| {
        let mut g = obs_live(&["bash"], &[], Some(pid)); (g.pid, g.status_present, g.status_state) = (Some(pid), true, Some("idle".into()));
        ReviveMemberObs { member: member("leader", "claude", "t-leader", "sess-leader"), g, core_seat_state: core, resume_runtime: None }
    };
    let opts = NeedsHealOptions { env: Some(test_env(&home)), proc_root: Some(pr), ..Default::default() };
    assert!(needs_heal(&mk(5002, Some(json!({"state":"offline","probeTier":"degraded","terminalLive":true}))), Some(&root), &opts) && !needs_heal(&mk(5002, None), Some(&root), &opts) && needs_heal(&mk(5001, None), Some(&root), &opts));
    let (fake, c2) = (Arc::new(FakeTerminalIo::new()), Arc::new(Mutex::new(0usize)));
    let mut tpl = heal_ctx_base(&root, &home, fake.clone());
    tpl.get_terminal = Some(Arc::new(move |_| {
        let mut n = c2.lock().unwrap(); *n += 1;
        let mut g = obs_live(if *n <= 2 { &["bash"] } else { &["claude"] }, &[], Some(5001)); (g.pid, g.status_present, g.status_state) = (Some(5001), true, Some("idle".into())); Some(g)
    }));
    tpl.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
    let svc = LifecycleService::new(root, dir.path().join("rot.json"), fake.clone(), Arc::new(StubMailSender), Arc::new(FixedSeatStateSource { value: Some(json!({"state":"offline","probeTier":"certified","terminalLive":true})), called: Arc::new(Mutex::new(false)) })).with_watchdog_env(test_env(&home)).with_revive_template(tpl);
    let res = svc.seat_revive(Some(&caller(None, None, false)), &codinghub_rpc_types::ReviveParams { name: Some("leader".into()), ..Default::default() }).unwrap();
    assert!(res.ok == Some(true) && fake.count_with("write:") >= 1, "{res:?}");
}

#[test]
fn i558_restart_matrix_and_seat_runtime_screen_cache() {
    use codinghub_lifecycle::rotate::{RotateDeps, surgery::{RuntimeProbeInputs, extract_session_runtime}};
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = (dir.path().to_path_buf(), dir.path().join("home"));
    let roster_agy = |sid: &str| format!("mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| sup | supervisor | agy | t-sup | {sid} | — | — | local | 在岗 | |\n");
    write_roster(&root, &roster_agy("sid-m1"));
    write_file(&home.join(".gemini/antigravity-cli/settings.json"), "{\"model\":\"Gemini Helium (High)\"}");
    write_file(&get_seat_runtime_path(&root), "{\"updatedAt\":\"t0\",\"members\":{\"sup\":{\"model\":\"gemini-helium\",\"effort\":\"high\",\"readAt\":\"t0\",\"nativeId\":\"sid-m1\"}}}");
    let poll = |scr: &str, live: bool| poll_project_seat_runtime(&root, &PollOptions {
        env: Some(test_env(&home).into_iter().collect()), home_dir: Some(home.clone()), now_iso: Some("t1".into()),
        get_terminal: Some(Arc::new(move |_| Some(if live { obs_live(&["agy"], &[], None) } else { dead_obs() }))),
        read_screen: Some(Arc::new({ let s = scr.to_string(); move |_| s.clone() })), ..Default::default()
    });
    let r1 = poll("? for shortcuts  auto · Orchestrator · Gemini Neon · medium · 1 task(s) · /tasks", true);
    assert_eq!((scalar(&r1.members["sup"], "model").as_deref(), scalar(&r1.members["sup"], "effort"), r1.members["sup"].extra.get("screenModel").and_then(Value::as_str)), (Some("gemini-pro-orchestrator-neon"), None, Some("gemini-pro-orchestrator-neon")));
    assert_eq!(poll("user@host:~$ ", true).members["sup"].extra.get("screenModel").and_then(Value::as_str), Some("gemini-pro-orchestrator-neon"));
    write_roster(&root, &roster_agy("sid-m2"));
    assert!(poll("", false).members["sup"].extra.get("screenModel").is_none());
    for &(label, sid, screen, cached_sm, fg_argv, tr_model, exp_model, exp_args) in &[
        ("screen-orch-neon", "sid-c1", "auto · Orchestrator · Gemini Neon · medium · 1 subagent · /agents · 1 task(s) · /tasks", None, &["agy", "--model", "gemini-helium"][..], "gemini-4-neon-medium", "gemini-pro-orchestrator-neon", &["--settings", "{\"model\":\"Orchestrator (Neon)\"}"][..]),
        ("shell-cache-orch-carbon", "sid-c2", "user@host:~$ ", Some("gemini-pro-orchestrator"), &["bash"][..], "gemini-4-carbon-high", "gemini-pro-orchestrator", &["--settings", "{\"model\":\"Orchestrator (Carbon)\"}"][..]),
        ("argv-helium-medium", "sid-c3", "", None, &["agy", "--model", "gemini-helium"][..], "gemini-helium-medium", "gemini-helium", &["--settings", "{\"model\":\"Gemini Helium (Medium)\"}"][..]),
    ] {
        let sub = tempfile::tempdir().unwrap();
        let (r, h) = (sub.path().join("proj"), sub.path().join("home"));
        write_roster(&r, &roster_agy(sid)); write_file(&h.join(".gemini/antigravity-cli/settings.json"), "{\"model\":\"Gemini Helium (High)\"}");
        let tr = h.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs/transcript_full.jsonl");
        write_file(&tr, &format!("{{\"type\":\"PLANNER_RESPONSE\",\"model\":\"{tr_model}\",\"thinking\":\"prose must not mask effort\"}}\n"));
        if let Some(sm) = cached_sm { write_file(&get_seat_runtime_path(&r), &format!("{{\"members\":{{\"sup\":{{\"nativeId\":\"{sid}\",\"screenModel\":\"{sm}\"}}}}}}")); }
        let mut fake_io = FakeTerminalIo::new(); fake_io.screens.insert("t-sup".into(), screen.into()); fake_io.start_name = Some("sup".into());
        let fake = Arc::new(fake_io); let mut deps = RotateDeps::new(fake.clone(), Arc::new(StubMailSender)); deps.runtime_env_override = Some(test_env(&h).into_iter().collect());
        let (rm, re) = extract_session_runtime("agy", &RuntimeProbeInputs { fg_argv: fg_argv.join(" "), jsonl_path: Some(tr), session_id: Some(sid.into()), cwd: Some(r.clone()), home: Some(h.clone()), screen_text: Some(screen.into()), read_settings: true, ..Default::default() }, &deps);
        assert_eq!((rm.as_deref(), codinghub_engines::build_model_effort_args("agy", rm.as_deref(), re.as_deref())), (Some(exp_model), exp_args.iter().map(|s| s.to_string()).collect()), "rotate {label}");
        let mut ctx = heal_ctx_base(&r, &h, fake.clone());
        ctx.members = vec![member("sup", "agy", "t-sup", sid)]; ctx.resolve_runtime = None; ctx.get_terminal = Some(Arc::new(|_| Some(obs_live(&["agy"], &[], Some(999))))); ctx.set_label = Some(Arc::new(|_, _, _| codinghub_lifecycle::LabelSetResult::success()));
        let mut obs = ReviveMemberObs { member: member("sup", "agy", "t-sup", sid), g: obs_live(fg_argv, &[], None), core_seat_state: None, resume_runtime: None }; obs.member.home = Some(h.to_string_lossy().into());
        assert!(heal_member(&obs, &ctx).expect("heal").ok, "revive {label}");
        let cmd = fake.log().into_iter().find(|l| l.starts_with("write:")).expect("write cmd");
        for arg in exp_args { assert!(cmd.contains(arg), "revive {label}: {cmd}"); }
        let pr = codinghub_engines::resolve_panel_resume_runtime("agy", sid, &r, &codinghub_engines::ResumeRuntimeProbe { fg_argv: fg_argv.iter().map(|s| s.to_string()).collect(), screen_text: Some(screen.into()), home: Some(h), env: Some(test_env(&sub.path().join("home")).into_iter().collect()), read_settings: true, ..Default::default() });
        assert_eq!((pr.model.as_deref(), pr.extra_args), (Some(exp_model), exp_args.iter().map(|s| s.to_string()).collect()), "panel {label}");
    }
}
