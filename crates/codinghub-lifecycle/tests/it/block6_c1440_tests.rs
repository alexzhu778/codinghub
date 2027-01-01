//! Stage 185 C1440 (contract erratum 24) integration tests:
//! default-assembly end-to-end revive through `watchdog_tick`
//! (only the two external gateways are stubbed), honest-ledger
//! failure accounting, list-thin `get_terminal` re-checks,
//! outbound-mail field passthrough, and the library-internal
//! defaults (plain draft recognition, strict native-id lookup,
//! screen rules, opencode sqlite existence). Everything writes
//! only into `tempfile` isolation dirs.

use codinghub_lifecycle::traits::{
    MailSendError, OutboundMailRequest, OutboundMailResult, ReadMailRequest, ReadMailResult,
    TerminalSnapshot, TerminalStartOutcome, TerminalStartRequest,
};
use codinghub_lifecycle::watchdog::{
    deliver_agent_mail, lookup_native_id_default, match_half_dead_screen_default,
    screen_status_default, send_typed_with_context, watchdog_tick,
    DeliverAgentMailCtx, LookupNativeIdRequest, SendTypedContext, WatchdogDeps,
    WatchdogTickContext,
};
use codinghub_lifecycle::{MailSender, TerminalIo};
use codinghub_project::roster;
use codinghub_rpc_types::{CoreRpcError, RotateSettings};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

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

#[derive(Default)]
struct FakeMailSender {
    sent: Arc<Mutex<Vec<OutboundMailRequest>>>,
    kicks: Arc<Mutex<Vec<String>>>,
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
        Ok(())
    }
}

#[derive(Default)]
struct FakeState {
    snapshots: Vec<TerminalSnapshot>,
    started: Option<TerminalSnapshot>,
    get_override: Option<TerminalSnapshot>,
    start_requests: Vec<TerminalStartRequest>,
    writes: Vec<String>,
    get_calls: Vec<String>,
    fail_start: bool,
}

#[derive(Default, Clone)]
struct FakeTerminalIo {
    state: Arc<Mutex<FakeState>>,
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

impl FakeTerminalIo {
    fn with_snapshots(snapshots: Vec<TerminalSnapshot>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                snapshots,
                ..Default::default()
            })),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake state")
    }
}

impl TerminalIo for FakeTerminalIo {
    fn list_terminals(&self, _project_root: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> {
        Ok(self.lock().snapshots.clone())
    }
    fn get_terminal(&self, term: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
        let mut st = self.lock();
        st.get_calls.push(term.to_string());
        if let Some(started) = &st.started
            && (started.hc_term == term
                || started.address.as_deref() == Some(term)
                || started.name.as_deref() == Some(term)
                || started.role == term)
        {
            return Ok(Some(started.clone()));
        }
        if let Some(over) = &st.get_override
            && (over.hc_term == term
                || over.address.as_deref() == Some(term)
                || over.role == term)
        {
            return Ok(Some(over.clone()));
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
    fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
        Ok(String::new())
    }
    fn write_terminal(&self, term: &str, text: &str) -> Result<(), CoreRpcError> {
        self.lock().writes.push(format!("{term}:{text}"));
        Ok(())
    }
    fn send_keys(&self, _term: &str, _key: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn set_label(&self, _term: &str, _key: &str, _value: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
    fn start_terminal(
        &self,
        req: &TerminalStartRequest,
    ) -> Result<TerminalStartOutcome, CoreRpcError> {
        let mut st = self.lock();
        st.start_requests.push(req.clone());
        if st.fail_start {
            return Err(CoreRpcError::internal("start boom".to_string()));
        }
        let started = TerminalSnapshot {
            role: req.role.clone(),
            name: Some(req.role.clone()),
            hc_term: req.role.clone(),
            address: Some("addr-sup-new".to_string()),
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
    fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
        Ok(())
    }
}

fn roster_text(home: &Path) -> String {
    format!(
        "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | {home} | — | local | 在岗 | |\n| supervisor | supervisor | claude | t-sup | sess-sup | {home} | — | local | 在岗 | |\n",
        home = home.to_string_lossy()
    )
}

fn make_project(root: &Path, home: &Path) {
    write_file(
        &root.join("ledger").join("roster.md"),
        &roster_text(home),
    );
    std::fs::create_dir_all(root.join("work").join("status")).expect("status dir");
    std::fs::create_dir_all(root.join("proc")).expect("proc dir");
    // Supervisor's native claude transcript exists under the fake home
    // so the real `native_file_exists` default finds it.
    write_file(
        &home
            .join(".claude")
            .join("projects")
            .join("proj")
            .join("sess-sup.jsonl"),
        "{}\n",
    );
}

fn tick_ctx(root: &Path, now: i64) -> WatchdogTickContext {
    let parsed = roster::parse_roster(root).expect("roster");
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("CODINGHUB_STATE_FOR_WATCHDOG".to_string(), "legacy".to_string());
    env.insert(
        "HOME".to_string(),
        root.join("home").to_string_lossy().to_string(),
    );
    WatchdogTickContext {
        root: root.to_path_buf(),
        roster: parsed,
        is_s_mode: false,
        now_ms: now,
        env,
        proc_root: root.join("proc"),
        rotate_settings_path: None,
        rotate_settings_override: Some(RotateSettings::default()),
        health_probe_log_path: Some(root.join("health-probe.log")),
        health_probe_port: Some("7320".to_string()),
    }
}

fn leader_snap() -> TerminalSnapshot {
    snap("leader", "t-leader", true, Some("idle"), &["claude", "--resume", "sess-leader"])
}

fn dead_sup_snap() -> TerminalSnapshot {
    snap("supervisor", "t-sup", false, Some("dead"), &[])
}

/// Default assembly end-to-end: dead supervisor -> real
/// `revive::heal_member` -> roster rewritten, new terminal started
/// with cwd/labels/keep in the start request, accurate counters.
#[test]
fn default_assembly_tick_revives_dead_seat_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    make_project(&root, &home);
    let terminal = FakeTerminalIo::with_snapshots(vec![leader_snap(), dead_sup_snap()]);
    let mail = Arc::new(FakeMailSender::default());
    let deps = WatchdogDeps::new(
        Arc::new(terminal.clone()) as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert!(outcome.save_error.is_none(), "{:?}", outcome.save_error);
    assert_eq!(outcome.healed, 1, "events: {:?}", outcome.ledger.events);

    // The start request carried cwd/labels/keep with the shell.
    let st = terminal.lock();
    assert_eq!(st.start_requests.len(), 1, "starts: {:?}", st.start_requests);
    let req = &st.start_requests[0];
    assert_eq!(req.cwd.as_deref(), Some(home.as_path()));
    assert!(req.keep, "keep must ride the start request");
    assert_eq!(req.labels.get("codinghub.keep").map(String::as_str), Some("1"));
    assert_eq!(req.labels.get("herdr.seen").map(String::as_str), Some("0"));
    assert!(
        st.writes.iter().any(|w| w.contains("sess-sup")),
        "resume line must be written to the new shell: {:?}",
        st.writes
    );
    drop(st);

    // Roster rewritten with the new terminal name.
    let roster_after =
        std::fs::read_to_string(root.join("ledger").join("roster.md")).expect("roster");
    assert!(
        roster_after.contains("| supervisor | supervisor | claude | supervisor | sess-sup |"),
        "roster not rewritten:\n{roster_after}"
    );

    // Honest counters: exactly one real attempt, failure slate clean.
    let member = &outcome.ledger.machine["members"]["supervisor"];
    assert_eq!(member["healCount"], serde_json::json!(1));
    assert_eq!(member["healFailures"], serde_json::json!(0));
    assert_eq!(member["st"], serde_json::json!("normal"));
    let events = outcome.ledger.events.join("\n");
    assert!(!events.contains("复活失败"), "{events}");

    // Revived letters reached the mail gateway with full routing fields.
    let sent = mail.sent.lock().expect("sent").clone();
    let revived = sent
        .iter()
        .find(|r| r.to == "supervisor" && r.mail_type.as_deref() == Some("watchdog_revived"))
        .expect("revived letter");
    assert!(revived.system && revived.bypass_rotate_queue);
    let alert = sent
        .iter()
        .find(|r| r.system_code.as_deref() == Some("revived"))
        .expect("revived alert to leader");
    assert_eq!(alert.to, "leader");
    assert!(alert.urgent && alert.system && alert.bypass_rotate_queue);
}

/// Failed heal: the ledger must never claim recovery; counters only
/// move for the attempt that really ran; roster stays untouched.
#[test]
fn failed_heal_never_claims_recovery_in_ledger() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    make_project(&root, &home);
    let terminal = FakeTerminalIo::with_snapshots(vec![leader_snap(), dead_sup_snap()]);
    terminal.lock().fail_start = true;
    let mail = Arc::new(FakeMailSender::default());
    let deps = WatchdogDeps::new(
        Arc::new(terminal.clone()) as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert_eq!(outcome.healed, 0);
    let member = &outcome.ledger.machine["members"]["supervisor"];
    assert_eq!(member["healCount"], serde_json::json!(1), "one real attempt");
    assert_eq!(member["healFailures"], serde_json::json!(1));
    assert_eq!(member["st"], serde_json::json!("down"));
    let events = outcome.ledger.events.join("\n");
    assert!(!events.contains("已拉起"), "{events}");
    assert!(!events.contains("恢复监控"), "{events}");
    assert!(!events.contains("回到在线"), "{events}");
    let roster_after =
        std::fs::read_to_string(root.join("ledger").join("roster.md")).expect("roster");
    assert!(roster_after.contains("| t-sup |"), "roster must be untouched:\n{roster_after}");
    let sent = mail.sent.lock().expect("sent").clone();
    assert!(
        sent.iter().any(|r| r.system_code.as_deref() == Some("down")),
        "down alert must be sent: {sent:?}"
    );
}

/// Explicitly clearing the heal hook means "do not attempt": no
/// counter moves and no outcome is claimed.
#[test]
fn cleared_heal_hook_attempts_nothing_and_counts_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    make_project(&root, &home);
    let terminal = FakeTerminalIo::with_snapshots(vec![leader_snap(), dead_sup_snap()]);
    let mail = Arc::new(FakeMailSender::default());
    let mut deps = WatchdogDeps::new(
        Arc::new(terminal.clone()) as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    deps.heal = None;
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert_eq!(outcome.healed, 0);
    let member = &outcome.ledger.machine["members"]["supervisor"];
    assert!(
        member.get("healCount").is_none_or(|v| v.is_null()),
        "no attempt, no count: {member}"
    );
    assert_eq!(terminal.lock().start_requests.len(), 0);
}

/// Thin list snapshot (no state, no argv): the tick must re-check via
/// `get_terminal` once and trust the live answer instead of healing.
#[test]
fn thin_list_snapshot_rechecks_get_terminal_before_declaring_death() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    make_project(&root, &home);
    let mut thin = snap("supervisor", "t-sup", false, None, &[]);
    thin.argv = Vec::new();
    thin.fg_argv = Vec::new();
    // The single-terminal fetch disagrees with the thin list row: live.
    let live_sup = snap(
        "supervisor",
        "t-sup",
        true,
        Some("idle"),
        &["claude", "--resume", "sess-sup"],
    );
    let terminal = FakeTerminalIo::with_snapshots(vec![leader_snap(), thin]);
    terminal.lock().get_override = Some(live_sup);
    let mail = Arc::new(FakeMailSender::default());
    let deps = WatchdogDeps::new(
        Arc::new(terminal.clone()) as Arc<dyn TerminalIo>,
        mail.clone() as Arc<dyn MailSender>,
        Arc::new(StubSeatStateSource),
    );
    let mut ctx = tick_ctx(&root, T0);
    let outcome = watchdog_tick(&mut ctx, &deps);
    assert_eq!(outcome.healed, 0, "live re-check must prevent healing");
    assert_eq!(terminal.lock().start_requests.len(), 0);
    assert!(
        terminal.lock().get_calls.iter().any(|c| c == "t-sup"),
        "get_terminal re-check must run: {:?}",
        terminal.lock().get_calls
    );
    let member = &outcome.ledger.machine["members"]["supervisor"];
    assert_ne!(member["st"], serde_json::json!("down"), "{member}");
}

/// Outbound routing fields reach the gateway verbatim on both the
/// M-mode typed path and the S-mode system-letter path.
#[test]
fn outbound_routing_fields_pass_through_verbatim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("proj");
    let home = root.join("home");
    make_project(&root, &home);
    let parsed = roster::parse_roster(&root).expect("roster");
    let mail = FakeMailSender::default();

    let id = send_typed_with_context(
        "supervisor",
        &[
            "--type".to_string(),
            "watchdog_inquiry".to_string(),
            "--role".to_string(),
            "supervisor".to_string(),
        ],
        &SendTypedContext {
            root: root.clone(),
            is_s_mode: false,
            roster: Some(&parsed),
            mail_sender: &mail,
            no_send: false,
        },
    );
    assert_eq!(id.as_deref(), Some("mail-1"));
    let sent = mail.sent.lock().expect("sent");
    let req = &sent[0];
    assert!(req.urgent, "inquiry is urgent");
    assert!(req.session_scoped, "inquiry is session-scoped");
    assert_eq!(req.bound_native_id.as_deref(), Some("sess-sup"));
    assert_eq!(req.system_code, None);
    assert!(req.bypass_rotate_queue && req.system);
    assert_eq!(req.mail_type.as_deref(), Some("watchdog_inquiry"));
    drop(sent);

    let id = send_typed_with_context(
        "supervisor",
        &[
            "--type".to_string(),
            "watchdog_alert".to_string(),
            "--code".to_string(),
            "broken".to_string(),
            "--role".to_string(),
            "supervisor".to_string(),
        ],
        &SendTypedContext {
            root: root.clone(),
            is_s_mode: false,
            roster: Some(&parsed),
            mail_sender: &mail,
            no_send: false,
        },
    );
    assert!(id.is_some());
    let sent = mail.sent.lock().expect("sent");
    let req = &sent[1];
    assert!(req.urgent && !req.session_scoped && req.bound_native_id.is_none());
    assert_eq!(req.system_code.as_deref(), Some("broken"));
    assert!(req.bypass_rotate_queue && req.system);
    drop(sent);

    // S-mode system letter: no bypass, still system + session bound.
    let id = deliver_agent_mail(
        "supervisor",
        &[
            "--type".to_string(),
            "watchdog_alert".to_string(),
            "--code".to_string(),
            "rotate_warn".to_string(),
            "--role".to_string(),
            "supervisor".to_string(),
            "--metric".to_string(),
            "x".to_string(),
        ],
        &DeliverAgentMailCtx {
            root: root.clone(),
            roster: Some(&parsed),
            mail_sender: &mail,
        },
    );
    assert!(id.is_some());
    let sent = mail.sent.lock().expect("sent");
    let req = sent.last().expect("s-mode letter");
    assert!(req.system && !req.bypass_rotate_queue);
    assert!(req.session_scoped && req.urgent);
    assert_eq!(req.bound_native_id.as_deref(), Some("sess-sup"));
    assert_eq!(req.system_code.as_deref(), Some("rotate_warn"));
}

/// Strict pid-registry native-id lookup (claudeJson branch of the
/// JS `lookupNativeIdStrictProcUnique`).
#[test]
fn strict_lookup_claude_pid_registry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let proc_root = root.join("proc");
    write_file(
        &home.join(".claude").join("sessions").join("4242.json"),
        "{\"pid\":4242,\"sessionId\":\"sess-xyz\"}",
    );
    write_file(
        &proc_root.join("4242").join("environ"),
        &format!("HOME={}\0", home.to_string_lossy()),
    );
    let req = LookupNativeIdRequest {
        engine: Some("claude".to_string()),
        pid: 4242,
        fg_pid: Some(4242),
        term_pid: None,
        fg_argv: Vec::new(),
        proc_root: proc_root.clone(),
    };
    let out = lookup_native_id_default(&req).expect("lookup");
    assert_eq!(out.native_id.as_deref(), Some("sess-xyz"), "{out:?}");
    assert_eq!(out.how.as_deref(), Some("pid注册表精确"));

    // Missing pid -> miss with the JS label, never a guess.
    let req2 = LookupNativeIdRequest {
        pid: 0,
        ..req.clone()
    };
    let out2 = lookup_native_id_default(&req2).expect("lookup2");
    assert_eq!(out2.native_id.as_deref(), Some("?"));
    assert_eq!(out2.how.as_deref(), Some("缺少进程 pid"));
}

/// Screen-rule defaults from the bundled catalog: zcode blocked
/// recognition and codex half-dead matching.
#[test]
fn screen_rule_defaults_from_bundled_catalog() {
    let (state, _msg) =
        screen_status_default("zcode", "banner\nApproval required: allow this?\n").expect("blocked");
    assert_eq!(state, "blocked");
    let (state, _) = screen_status_default("zcode", "❯\nType a prompt\n").expect("idle");
    assert_eq!(state, "idle");
    assert!(screen_status_default("claude", "anything").is_none());

    let hit = match_half_dead_screen_default("codex", "noise\nReconnect failed\nmore\n")
        .expect("half-dead hit");
    assert!(hit.matched);
    assert_eq!(hit.pattern, "Reconnect failed");
    assert!(match_half_dead_screen_default("codex", "all quiet\n").is_none());
    assert!(match_half_dead_screen_default("claude", "Reconnect failed\n").is_none());
}

/// Opencode sqlite existence (`native_file_exists` sqlite branch
/// over `session_v2` through the read-only opener).
#[test]
fn opencode_sqlite_session_existence_probe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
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
        con.execute(\"CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, time_archived INTEGER)\")\n\
        con.execute(\"INSERT INTO session_v2 VALUES ('ses-oc-1', NULL, NULL)\")\n\
        con.execute(\"INSERT INTO session_v2 VALUES ('ses-oc-archived', NULL, 123)\")\n\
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
        return;
    }
    let probe = codinghub_lifecycle::revive::NativeProbe {
        claude_config_dir: None,
        codex_home: None,
        kimi_home: None,
        grok_home: None,
        agy_home: None,
        home: Some(home.to_string_lossy().to_string()),
        host_home: Some(home.clone()),
        proc_root: root.join("proc"),
    };
    assert!(codinghub_lifecycle::revive::native_file_exists(
        Some("opencode"),
        Some("ses-oc-1"),
        &probe
    ));
    // Archived rows are excluded by the store `whereSql` guard.
    assert!(!codinghub_lifecycle::revive::native_file_exists(
        Some("opencode"),
        Some("ses-oc-archived"),
        &probe
    ));
    assert!(!codinghub_lifecycle::revive::native_file_exists(
        Some("opencode"),
        Some("ses-oc-missing"),
        &probe
    ));
}
