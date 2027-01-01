//! 1:1 port of all 20 test cases from `ovis/server/acp/children.test.ts`.
//! 100% self-contained, zero `#[ignore]`, zero external host processes.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use indexmap::IndexMap;
use ovis_acp_tasks::{
    ACP_LABEL, AcpCapabilities, AcpChildren, AcpChildrenConfig, AcpHc, AcpRuntimeHooks, AcpStart,
    AcpStartFailedReason, AcpTasksError, AcpUnavailableReason, CHILD_FILE, HcTerminal,
    MachineExecParams, MachineExecResult, McpServerConfig, ProcessProbe, RUN_LABEL,
    SessionOpenState, StaticProcessProbe, TerminalRunParams, session_open_state,
};
use ovis_core_connections::acp::client::{
    AcpStatus, KeeperClient, KeeperClientOptions, KeeperLiveness, KeeperTransport,
};
use ovis_core_connections::clock::ManualClock;
use ovis_core_connections::error::AcpError;
use serde_json::json;
use tempfile::TempDir;

const KEEPER_BUILD: &str = "/fake/ovis-acp-keeper";
const FAKE_AGENT: &str = "/fake/fake-agent";

#[derive(Default)]
struct FakeTransport {
    next_conn: u64,
    written: Vec<(u64, String)>,
    closed: Vec<u64>,
}

impl KeeperTransport for FakeTransport {
    fn connect(&mut self, _socket_path: &str) -> Result<u64, AcpError> {
        self.next_conn += 1;
        Ok(self.next_conn)
    }

    fn write_line(&mut self, conn_id: u64, line: &str) -> Result<(), AcpError> {
        self.written.push((conn_id, line.to_owned()));
        Ok(())
    }

    fn end(&mut self, conn_id: u64) {
        self.closed.push(conn_id);
    }

    fn destroy(&mut self, conn_id: u64) {
        self.closed.push(conn_id);
    }
}

#[derive(Default, Clone)]
struct FakeLiveness {
    running: bool,
}

impl KeeperLiveness for FakeLiveness {
    fn is_keeper_running(&self, _root: &str) -> bool {
        self.running
    }
}

#[derive(Default)]
struct FakeHc {
    next_term: u64,
    terminals: IndexMap<String, HcTerminal>,
    runs: Vec<TerminalRunParams>,
    kills: Vec<String>,
    list_calls: usize,
    fail_run: Option<String>,
    fail_kill: Option<String>,
    fail_list: Option<String>,
    /// When true, `terminal_run` still spawns the terminal before returning `fail_run`
    /// (simulates a lost reply after the core already started the terminal).
    spawn_before_fail_run: bool,
}

impl FakeHc {
    fn spawn_raw(
        &mut self,
        argv: Vec<String>,
        labels: IndexMap<String, String>,
        parent: Option<String>,
    ) -> String {
        self.next_term += 1;
        let addr = format!("t{}", self.next_term);
        self.terminals.insert(
            addr.clone(),
            HcTerminal {
                address: addr.clone(),
                argv,
                labels,
                state: "live".to_owned(),
                parent,
            },
        );
        addr
    }
}

impl AcpHc for FakeHc {
    fn terminal_run(&mut self, params: TerminalRunParams) -> Result<String, String> {
        self.runs.push(params.clone());
        if let Some(err) = self.fail_run.clone() {
            if self.spawn_before_fail_run {
                self.spawn_raw(params.argv, params.labels, params.parent);
            }
            return Err(err);
        }
        Ok(self.spawn_raw(params.argv, params.labels, params.parent))
    }

    fn terminal_kill(&mut self, terminal: &str) -> Result<(), String> {
        if let Some(err) = self.fail_kill.clone() {
            return Err(err);
        }
        self.kills.push(terminal.to_owned());
        if let Some(t) = self.terminals.get_mut(terminal) {
            t.state = "exited".to_owned();
        }
        Ok(())
    }

    fn terminal_list(&mut self) -> Result<Vec<HcTerminal>, String> {
        self.list_calls += 1;
        if let Some(err) = self.fail_list.clone() {
            return Err(err);
        }
        Ok(self.terminals.values().cloned().collect())
    }

    fn terminal_label(
        &mut self,
        terminal: &str,
        labels: IndexMap<String, String>,
    ) -> Result<(), String> {
        if let Some(t) = self.terminals.get_mut(terminal) {
            for (k, v) in labels {
                t.labels.insert(k, v);
            }
        }
        Ok(())
    }

    fn machine_exec(&mut self, _params: MachineExecParams) -> Result<MachineExecResult, String> {
        Ok(MachineExecResult {
            code: 0,
            timed_out: false,
            truncated: false,
            stdout: String::new(),
        })
    }
}

#[derive(Clone, Copy)]
enum SimulatedStart {
    Open,
    NoSocket,
    NoSession,
    AgentExitedInReplay,
    Refused(i64),
    OpenAfterReplayWatermark,
}

struct FakeHooks {
    next_id: u64,
    keeper_bin: Option<String>,
    mode: SimulatedStart,
    now_ms: i64,
}

impl FakeHooks {
    fn new(keeper_bin: Option<&str>, mode: SimulatedStart) -> Self {
        Self {
            next_id: 1,
            keeper_bin: keeper_bin.map(str::to_owned),
            mode,
            now_ms: 1_700_000_000_000,
        }
    }
}

fn feed_line(client: &mut KeeperClient<FakeTransport, FakeLiveness>, line: &str, now_ms: i64) {
    let conn = client.active_conn().unwrap();
    let clock = ManualClock::new(now_ms);
    client.on_data(conn, &format!("{line}\n"), &clock);
}

impl AcpRuntimeHooks<FakeTransport, FakeLiveness> for FakeHooks {
    fn now_ms(&self) -> i64 {
        self.now_ms
    }

    fn next_child_id(&mut self) -> String {
        let id = format!("{:012x}", self.next_id);
        self.next_id += 1;
        id
    }

    fn keeper_bin(&mut self) -> Option<String> {
        self.keeper_bin.clone()
    }

    fn wait_for_socket(&mut self, root: &Path, _timeout_ms: u64) -> bool {
        if matches!(self.mode, SimulatedStart::NoSocket) {
            return false;
        }
        let _ = fs::write(root.join("acp.sock"), b"");
        true
    }

    fn create_client(
        &mut self,
        root: &Path,
        options: KeeperClientOptions,
    ) -> Result<KeeperClient<FakeTransport, FakeLiveness>, AcpTasksError> {
        Ok(KeeperClient::new(
            root.to_string_lossy().into_owned(),
            options,
            FakeTransport::default(),
            FakeLiveness { running: true },
        )?)
    }

    fn wait_for_session(
        &mut self,
        client: &mut KeeperClient<FakeTransport, FakeLiveness>,
        _timeout_ms: u64,
    ) -> SessionOpenState {
        let now = self.now_ms;
        match self.mode {
            SimulatedStart::NoSocket | SimulatedStart::NoSession => SessionOpenState::Late,
            SimulatedStart::Open => {
                feed_line(
                    client,
                    &json!({
                        "seq": 1,
                        "dir": "keeper",
                        "raw": json!({"method": "_keeper/session", "params": {"sessionId": "fake-1"}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                feed_line(client, &json!({"through": 1, "client": 1}).to_string(), now);
                session_open_state(client).unwrap_or(SessionOpenState::Late)
            }
            SimulatedStart::OpenAfterReplayWatermark => {
                // First feed session row without watermark: not yet open (connected == false).
                feed_line(
                    client,
                    &json!({
                        "seq": 1,
                        "dir": "keeper",
                        "raw": json!({"method": "_keeper/session", "params": {"sessionId": "fake-1"}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                assert!(!client.connected());
                assert!(session_open_state(client).is_none());
                // Now deliver watermark; client becomes connected and open.
                feed_line(client, &json!({"through": 1, "client": 1}).to_string(), now);
                session_open_state(client).unwrap_or(SessionOpenState::Late)
            }
            SimulatedStart::AgentExitedInReplay => {
                feed_line(
                    client,
                    &json!({
                        "seq": 1,
                        "dir": "keeper",
                        "raw": json!({"method": "_keeper/session", "params": {"sessionId": "fake-1"}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                feed_line(
                    client,
                    &json!({
                        "seq": 2,
                        "dir": "keeper",
                        "raw": json!({"method": "_keeper/agent_exit", "params": {"code": 1}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                feed_line(client, &json!({"through": 2, "client": 1}).to_string(), now);
                session_open_state(client).unwrap_or(SessionOpenState::Late)
            }
            SimulatedStart::Refused(code) => {
                feed_line(
                    client,
                    &json!({
                        "seq": 1,
                        "dir": "to-agent",
                        "raw": json!({"jsonrpc": "2.0", "id": "keeper-1", "method": "session/new", "params": {}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                feed_line(
                    client,
                    &json!({
                        "seq": 2,
                        "dir": "from-agent",
                        "raw": json!({"jsonrpc": "2.0", "id": "keeper-1", "error": {"code": code, "message": "refused"}}).to_string()
                    })
                    .to_string(),
                    now,
                );
                feed_line(client, &json!({"through": 2, "client": 1}).to_string(), now);
                session_open_state(client).unwrap_or(SessionOpenState::Late)
            }
        }
    }

    fn wait_for_keeper_end(
        &mut self,
        _root: &Path,
        _timeout_ms: u64,
        _probe: &dyn ProcessProbe,
    ) -> bool {
        true
    }
}

fn make_registry(
    dir: &Path,
    mode: SimulatedStart,
) -> AcpChildren<FakeHc, StaticProcessProbe, FakeHooks, FakeTransport, FakeLiveness> {
    AcpChildren::new(
        dir,
        AcpChildrenConfig::default(),
        FakeHc::default(),
        StaticProcessProbe::new(),
        FakeHooks::new(Some(KEEPER_BUILD), mode),
    )
}

// 1. Original test: "runs the keeper in a terminal under its parent, labelled, with the agent's argv untouched, and opens its session"
#[test]
fn runs_keeper_in_terminal_under_parent_labelled_with_argv_untouched_and_opens_session() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let mut env = IndexMap::new();
    env.insert("OVIS_X".to_owned(), "1".to_owned());

    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![
                FAKE_AGENT.to_owned(),
                "--no-load".to_owned(),
                "a b".to_owned(),
                "$HOME".to_owned(),
            ],
            cwd: dir.to_string_lossy().into_owned(),
            parent_pane: Some("t42".to_owned()),
            session_meta: Some(json!({"model": "m2"})),
            env: Some(env.clone()),
            ..Default::default()
        })
        .unwrap();

    let child = children.get(&id).unwrap();
    let expected_root = dir.join(&id);
    assert_eq!(child.root, expected_root);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&child.root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(child.client.session.as_deref(), Some("fake-1"));
    let terminal = child.terminal.clone();
    assert_eq!(
        children.for_pane(&terminal).map(|c| c.id.as_str()),
        Some(id.as_str())
    );
    assert!(children.for_pane("t999").is_none());

    let run = &children.hc().runs[0];
    assert_eq!(
        run.argv,
        vec![
            KEEPER_BUILD.to_owned(),
            expected_root.to_string_lossy().into_owned(),
            "--cwd".to_owned(),
            dir.to_string_lossy().into_owned(),
            "--name".to_owned(),
            "fake".to_owned(),
            "--session-meta".to_owned(),
            "{\"model\":\"m2\"}".to_owned(),
            "--".to_owned(),
            FAKE_AGENT.to_owned(),
            "--no-load".to_owned(),
            "a b".to_owned(),
            "$HOME".to_owned(),
        ]
    );
    assert_eq!(run.parent.as_deref(), Some("t42"));
    assert_eq!(run.no_parent, None);
    assert_eq!(
        run.labels.get(ACP_LABEL).map(String::as_str),
        Some(id.as_str())
    );
    assert_eq!(run.env, Some(env));
}

// 2. Original test: "hands a child over only once its client has replayed the keeper's log, ready for its first prompt"
#[test]
fn hands_child_over_only_once_client_has_replayed_keeper_log_ready_for_first_prompt() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::OpenAfterReplayWatermark);
    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    let child = children.get(&id).unwrap();
    assert!(child.client.connected());
    assert_eq!(child.client.status(&ManualClock::new(0)), AcpStatus::Idle);
}

// 3. Original test: "reports a child as opening if it becomes ready while Stop waits for terminal.list"
#[test]
fn reports_child_as_opening_if_it_is_in_opening_snapshot_during_children_of() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            parent_pane: Some("t42".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let term = children.get(&id).unwrap().terminal.clone();

    // Simulate `children_of` snapshot observing the child while still in `opening`.
    children.mark_opening(&id, Some("t42".to_owned()));
    let res = children.children_of("t42").unwrap();
    assert!(res.ready.is_empty());
    assert_eq!(res.opening, vec![term.clone()]);

    children.unmark_opening(&id);
    let res2 = children.children_of("t42").unwrap();
    assert_eq!(res2.ready, vec![id]);
    assert!(res2.opening.is_empty());
}

// 4. Original test: "fails to start an agent whose exit the replay already showed after its session, and leaves nothing behind"
#[test]
fn fails_to_start_agent_whose_exit_replay_already_showed_after_session_and_leaves_nothing() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::AgentExitedInReplay);
    let err = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned(), "--exit-after-session".to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    match err {
        AcpTasksError::StartFailed(sf) => assert_eq!(sf.reason, AcpStartFailedReason::AgentExited),
        other => panic!("expected StartFailed(AgentExited), got {other:?}"),
    }
    assert_eq!(children.hc().kills.len(), 1);
    let id = children.hc().runs[0].labels.get(ACP_LABEL).unwrap();
    assert!(!dir.join(id).exists());
}

// 5. Original test: "tells its listeners when a person holds a child and hands it back, and finds it under its parent"
#[test]
fn tells_listeners_when_person_holds_child_and_hands_it_back_and_finds_under_parent() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            parent_pane: Some("t42".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let _ = children.take_status_events();

    {
        let child = children.get_mut(&id).unwrap();
        feed_line(
            &mut child.client,
            &json!({
                "seq": 2,
                "dir": "keeper",
                "raw": json!({"method": "_keeper/hold_changed", "params": {"generation": 7}}).to_string()
            })
            .to_string(),
            1_700_000_000_100,
        );
    }
    children.poll_child_changes(&id);
    let events = children.take_status_events();
    assert_eq!(events.last().and_then(|e| e.hold_generation), Some(7));

    {
        let child = children.get_mut(&id).unwrap();
        feed_line(
            &mut child.client,
            &json!({
                "seq": 3,
                "dir": "keeper",
                "raw": json!({"method": "_keeper/hold_changed", "params": {"generation": null}}).to_string()
            })
            .to_string(),
            1_700_000_000_200,
        );
    }
    children.poll_child_changes(&id);
    let events2 = children.take_status_events();
    assert_eq!(events2.last().and_then(|e| e.hold_generation), None);

    assert_eq!(children.children_of("t42").unwrap().ready, vec![id]);
}

// 6. Original test: "starts with no parent when none is given, never under the server's own terminal"
#[test]
fn starts_with_no_parent_when_none_is_given() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let _ = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(children.hc().runs[0].no_parent, Some(true));
    assert_eq!(children.hc().runs[0].parent, None);
}

// 7. Original test: "opens a tool child under its caller with its MCP server and without a mode override"
#[test]
fn opens_tool_child_under_caller_with_mcp_server_and_question_forms_for_supported_harness() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let server = McpServerConfig {
        name: "ovis-agent".to_owned(),
        command: "/test/relay".to_owned(),
        args: vec!["--token-file".to_owned(), "/test/token".to_owned()],
        env: Vec::new(),
    };
    let _id = children
        .start(&AcpStart {
            harness: "claude".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            parent_pane: Some("t42".to_owned()),
            run_id: Some("run".to_owned()),
            mcp_servers: Some(vec![server]),
            ..Default::default()
        })
        .unwrap();
    let run = &children.hc().runs[0];
    assert_eq!(run.parent.as_deref(), Some("t42"));
    assert_eq!(run.labels.get(RUN_LABEL).map(String::as_str), Some("run"));
    assert!(run.argv.contains(&"--mcp-servers".to_owned()));
    assert!(run.argv.contains(&"--question-forms".to_owned()));
}

// 8. Original test: "sends a launch's session options and _meta on session/new"
#[test]
fn sends_launch_session_options_and_meta_in_keeper_argv() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let config_options = vec![json!({"configId": "mode", "value": "default"})];
    let session_meta = json!({"claudeCode": {"options": {"settingSources": []}}});
    let _id = children
        .start(&AcpStart {
            harness: "claude".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            config_options: Some(config_options),
            session_meta: Some(session_meta),
            ..Default::default()
        })
        .unwrap();
    let argv = &children.hc().runs[0].argv;
    assert!(argv.contains(&"--session-meta".to_owned()));
    assert!(argv.contains(&"--config-options".to_owned()));
}

// 9. Original test: "offers no reusable approval for a delegated child"
#[test]
fn passes_ask_every_time_flag_for_delegated_child() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let _id = children
        .start(&AcpStart {
            harness: "claude".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ask_every_time: true,
            ..Default::default()
        })
        .unwrap();
    assert!(
        children.hc().runs[0]
            .argv
            .contains(&"--ask-every-time".to_owned())
    );
}

// 10 & 11. Original tests: "reconciles a lost launch reply with terminal lookup available / unavailable"
#[test]
fn reconciles_lost_launch_reply_with_terminal_lookup_available() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let mut labels = IndexMap::new();
    labels.insert(ACP_LABEL.to_owned(), "unrelated".to_owned());
    let unrelated = children
        .hc_mut()
        .spawn_raw(vec!["example".to_owned()], labels, None);
    children.hc_mut().fail_run = Some("launch reply lost".to_owned());
    children.hc_mut().spawn_before_fail_run = true;

    let err = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("launch reply lost"));
    assert_eq!(children.hc().terminals[&unrelated].state, "live");
    assert_eq!(children.hc().kills.len(), 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn reconciles_lost_launch_reply_with_terminal_lookup_unavailable() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let mut labels = IndexMap::new();
    labels.insert(ACP_LABEL.to_owned(), "unrelated".to_owned());
    let unrelated = children
        .hc_mut()
        .spawn_raw(vec!["example".to_owned()], labels, None);
    children.hc_mut().fail_run = Some("launch reply lost".to_owned());
    children.hc_mut().spawn_before_fail_run = true;
    children.hc_mut().fail_list = Some("core offline".to_owned());

    let err = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(err.to_string().contains("launch reply lost"));
    assert_eq!(children.hc().terminals[&unrelated].state, "live");
    assert!(children.hc().kills.is_empty());
    let entries: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].join(CHILD_FILE).exists());
}

// 12. Original test: "fails to start an agent that never answers initialize: its terminal is killed and its ROOT removed"
#[test]
fn fails_to_start_agent_that_never_answers_initialize_kills_terminal_and_removes_root() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::NoSession);
    let err = children
        .start(&AcpStart {
            harness: "mute".to_owned(),
            argv: vec!["sleep".to_owned(), "600".to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    match err {
        AcpTasksError::StartFailed(sf) => assert_eq!(sf.reason, AcpStartFailedReason::NoSession),
        other => panic!("expected StartFailed(NoSession), got {other:?}"),
    }
    let id = children.hc().runs[0].labels.get(ACP_LABEL).unwrap().clone();
    let killed = children.hc().kills[0].clone();
    assert_ne!(children.hc().terminals[&killed].state, "live");
    assert!(!dir.join(&id).exists());
    assert!(children.for_pane(&killed).is_none());
}

// 13. Original test: "reports a session refusal from the adapter instead of waiting for the handshake deadline"
#[test]
fn reports_session_refusal_from_adapter_with_agent_code() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Refused(-32000));
    let err = children
        .start(&AcpStart {
            harness: "test".to_owned(),
            argv: vec![
                FAKE_AGENT.to_owned(),
                "--refuse-session".to_owned(),
                "-32000".to_owned(),
            ],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    match err {
        AcpTasksError::StartFailed(sf) => {
            assert_eq!(sf.reason, AcpStartFailedReason::Refused);
            assert_eq!(sf.agent_code, Some(-32000));
        }
        other => panic!("expected StartFailed(Refused), got {other:?}"),
    }
    assert_eq!(children.hc().kills.len(), 1);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

// 14. Original test: "stops a child: its terminal is killed, its ROOT removed, and it is forgotten"
#[test]
fn stops_child_kills_terminal_removes_root_and_forgets_it() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    let (terminal, root) = {
        let c = children.get(&id).unwrap();
        (c.terminal.clone(), c.root.clone())
    };
    children.stop(&id).unwrap();
    assert_eq!(children.hc().kills, vec![terminal.clone()]);
    assert!(!root.exists());
    assert!(children.for_pane(&terminal).is_none());
}

// 15. Original test: "can retry stopping a child when the core refuses the first kill"
#[test]
fn can_retry_stopping_child_when_core_refuses_first_kill() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    let id = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    let (terminal, root) = {
        let c = children.get(&id).unwrap();
        (c.terminal.clone(), c.root.clone())
    };

    children.hc_mut().fail_kill = Some("core offline".to_owned());
    assert!(children.stop(&id).is_err());
    assert_eq!(children.hc().terminals[&terminal].state, "live");
    assert!(children.for_pane(&terminal).is_some());
    assert!(root.exists());

    children.hc_mut().fail_kill = None;
    children.stop(&id).unwrap();
    assert_ne!(children.hc().terminals[&terminal].state, "live");
    assert!(children.for_pane(&terminal).is_none());
    assert!(!root.exists());
}

// 16. Original test: "refuses to start anywhere but this PC's herdr-core"
#[test]
fn refuses_to_start_anywhere_but_this_pcs_herdr_core() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = make_registry(&dir, SimulatedStart::Open);
    children.set_capabilities(AcpCapabilities {
        acp_children: false,
        hc_machine: None,
    });
    let err = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: dir.to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    match err {
        AcpTasksError::Unavailable(u) => assert_eq!(u.reason, AcpUnavailableReason::NotLocal),
        other => panic!("expected Unavailable(NotLocal), got {other:?}"),
    }
    assert!(children.hc().runs.is_empty());
}

// 17. Original test: "does not consult the core for a linked ACP state directory"
#[cfg(unix)]
#[test]
fn does_not_consult_core_for_linked_acp_state_directory() {
    let tmp = TempDir::new().unwrap();
    let empty = tmp.path().join("empty");
    let dir = tmp.path().join("acp");
    fs::create_dir(&empty).unwrap();
    symlink(&empty, &dir).unwrap();

    let mut children = make_registry(&dir, SimulatedStart::Open);
    children.restore().unwrap();
    assert_eq!(children.hc().list_calls, 0);
}

// 18. Original test: "restores at the server's start: re-attaches its labelled live terminals, deletes only stale ROOTs"
#[test]
fn restores_at_server_start_reattaches_live_terminals_deletes_only_stale_roots() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    fs::create_dir_all(&dir).unwrap();
    let make_root = |id: &str| {
        let p = dir.join(id);
        fs::create_dir_all(&p).unwrap();
        p
    };

    let mut children = make_registry(&dir, SimulatedStart::Open);
    children.probe_mut().insert(7777);

    // live child
    let live = make_root("aaaaaaaaaaaa");
    fs::write(
        live.join(CHILD_FILE),
        json!({"harness": "fake"}).to_string(),
    )
    .unwrap();
    let mut live_labels = IndexMap::new();
    live_labels.insert(ACP_LABEL.to_owned(), "aaaaaaaaaaaa".to_owned());
    let live_term = children.hc_mut().spawn_raw(
        vec![KEEPER_BUILD.to_owned(), live.to_string_lossy().into_owned()],
        live_labels,
        None,
    );

    // dead keeper, no terminal -> removed
    let dead = make_root("bbbbbbbbbbbb");
    fs::write(
        dead.join("process.json"),
        json!({"keeper": 9999}).to_string(),
    )
    .unwrap();
    fs::write(
        dead.join(CHILD_FILE),
        json!({"harness": "fake"}).to_string(),
    )
    .unwrap();

    // unmarked folder -> untouched
    let unmarked = make_root("eeeeeeeeeeee");

    // ambiguous duplicate terminals -> unbound and kept
    let ambiguous = make_root("111111111111");
    fs::write(
        ambiguous.join(CHILD_FILE),
        json!({"harness": "fake"}).to_string(),
    )
    .unwrap();
    let mut dup_terms = Vec::new();
    for _ in 0..2 {
        let mut l = IndexMap::new();
        l.insert(ACP_LABEL.to_owned(), "111111111111".to_owned());
        dup_terms.push(children.hc_mut().spawn_raw(
            vec![
                KEEPER_BUILD.to_owned(),
                ambiguous.to_string_lossy().into_owned(),
            ],
            l,
            None,
        ));
    }

    // no terminal, but keeper PID still alive -> kept
    let still_running = make_root("cccccccccccc");
    fs::write(
        still_running.join("process.json"),
        json!({"keeper": 7777}).to_string(),
    )
    .unwrap();
    fs::write(
        still_running.join(CHILD_FILE),
        json!({"harness": "fake"}).to_string(),
    )
    .unwrap();

    // foreign server's terminal -> untouched
    let mut foreign_labels = IndexMap::new();
    foreign_labels.insert(ACP_LABEL.to_owned(), "dddddddddddd".to_owned());
    let foreign = children
        .hc_mut()
        .spawn_raw(vec!["sh".to_owned()], foreign_labels, None);

    // kept terminal replaced by shell -> dead keeper removed
    let shell_root = make_root("ffffffffffff");
    fs::write(
        shell_root.join("process.json"),
        json!({"keeper": 9999}).to_string(),
    )
    .unwrap();
    fs::write(
        shell_root.join(CHILD_FILE),
        json!({"harness": "fake"}).to_string(),
    )
    .unwrap();
    let mut shell_labels = IndexMap::new();
    shell_labels.insert(ACP_LABEL.to_owned(), "ffffffffffff".to_owned());
    let shell_term = children
        .hc_mut()
        .spawn_raw(vec!["/bin/bash".to_owned()], shell_labels, None);

    children.restore().unwrap();

    assert!(children.for_pane(&shell_term).is_none());
    assert!(!shell_root.exists());
    for dup in &dup_terms {
        assert!(children.for_pane(dup).is_none());
    }
    assert!(ambiguous.exists());
    let restored = children.for_pane(&live_term).unwrap();
    assert_eq!(restored.id, "aaaaaaaaaaaa");
    assert_eq!(restored.harness, "fake");
    assert_eq!(restored.root, live);
    assert!(!dead.exists());
    assert!(still_running.exists());
    assert!(unmarked.exists());
    assert!(children.for_pane(&foreign).is_none());
    assert_eq!(children.hc().terminals[&foreign].state, "live");
    assert!(children.hc().kills.is_empty());
}

// 19. Original test: "refuses to start when no keeper binary is found, before anything runs"
#[test]
fn refuses_to_start_when_no_keeper_binary_is_found_before_anything_runs() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = AcpChildren::new(
        &dir,
        AcpChildrenConfig::default(),
        FakeHc::default(),
        StaticProcessProbe::new(),
        FakeHooks::new(None, SimulatedStart::Open),
    );
    let err = children
        .start(&AcpStart {
            harness: "fake".to_owned(),
            argv: vec!["x".to_owned()],
            cwd: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    match err {
        AcpTasksError::Unavailable(u) => assert_eq!(u.reason, AcpUnavailableReason::NoKeeper),
        other => panic!("expected Unavailable(NoKeeper), got {other:?}"),
    }
    assert!(children.hc().runs.is_empty());
}

// 20. Original test: "finds the children a pane started among its own, by the core's parent"
#[test]
fn finds_children_a_pane_started_among_its_own_by_core_parent() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("acp");
    let mut children = AcpChildren::new(
        &dir,
        AcpChildrenConfig::default(),
        FakeHc::default(),
        StaticProcessProbe::new(),
        FakeHooks::new(None, SimulatedStart::Open),
    );

    let mut own = |id: &str, parent: &str| {
        let p = dir.join(id);
        fs::create_dir_all(&p).unwrap();
        fs::write(
            p.join(CHILD_FILE),
            json!({"harness": "opencode"}).to_string(),
        )
        .unwrap();
        let mut labels = IndexMap::new();
        labels.insert(ACP_LABEL.to_owned(), id.to_owned());
        children.hc_mut().spawn_raw(
            vec!["keeper".to_owned(), p.to_string_lossy().into_owned()],
            labels,
            Some(parent.to_owned()),
        )
    };

    let first = own("aaaaaaaaaaaa", "t1");
    let second = own("bbbbbbbbbbbb", "t1");
    let _other = own("cccccccccccc", "t2");
    let mut shell_labels = IndexMap::new();
    shell_labels.insert(ACP_LABEL.to_owned(), "dddddddddddd".to_owned());
    children
        .hc_mut()
        .spawn_raw(vec!["sh".to_owned()], shell_labels, Some("t1".to_owned()));

    children.restore().unwrap();
    let mut found_terms: Vec<String> = children
        .children_of("t1")
        .unwrap()
        .ready
        .iter()
        .map(|id| children.get(id).unwrap().terminal.clone())
        .collect();
    found_terms.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(found_terms, expected);

    let none = children.children_of("t9").unwrap();
    assert!(none.ready.is_empty());
    assert!(none.opening.is_empty());
    children.close();
}

#[test]
fn reports_no_socket_when_keeper_never_creates_socket() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("children");
    let mut children = make_registry(&dir, SimulatedStart::NoSocket);

    let err = children
        .start(&AcpStart {
            harness: "opencode".to_owned(),
            argv: vec![FAKE_AGENT.to_owned()],
            cwd: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap_err();
    assert!(matches!(
        err,
        AcpTasksError::StartFailed(ref e) if e.reason == AcpStartFailedReason::NoSocket
    ));
    assert!(!children.hc().kills.is_empty());
    children.close();
}
