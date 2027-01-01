use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use ovis_agent_rules::agent_identity::{UntitledShown, OPENCODE_UNTITLED_TITLE};
use ovis_herdr_adapter_core::{
    alternate_screen_at, herdr_code, painted_screen, parse_request, start_line, start_shell_of,
    windows_program, without_plain_trailing_spaces, AcpChildInfo, AcpRegistry, AdapterCore,
    AdapterCoreInfo, AdapterDeps, AdapterHcClient, AdapterHelloInfo, AdapterOptions, Clock,
    HcError, HcEvent, IdGenerator, MachineExecResult, NoopCommandRunner, NoopProcessProbe,
    OpenCodeHooks, OpenCodeSessionTracker, ProcessProbe, Reply, Request, SessionLabeler,
    StartShell, StubFsProbe, TerminalReadResult, VirtualClock, WatchedPaint,
    AGENT_INPUT_DRAFT_MESSAGE, OPENCODE_SESSIONS_LABEL, PAINT_CLEAR, PAINT_END,
};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner};
use ovis_herdr_env::error::CommandError;
use ovis_herdr_layout::layout_doc::OVIS_LAYOUT_DOC;
use ovis_herdr_layout::layout_ops::{DocValue, RunTerminalParams};
use ovis_herdr_layout::snapshot::{LAYOUT_DOC, SPACE_LABEL, TAB_LABEL, WORKSPACE_NAME_LABEL};
use ovis_herdr_layout::types::{HcForeground, HcStatus, HcTerminal, JobProcess};
use ovis_workspace_readers::shell_agent::ProcessRow;
use serde_json::{json, Map, Value};

struct FakeHc {
    hello: RefCell<AdapterHelloInfo>,
    docs: RefCell<HashMap<String, DocValue>>,
    terminals: RefCell<Vec<HcTerminal>>,
    next_num: AtomicU64,
    reads: RefCell<HashMap<String, TerminalReadResult>>,
    paints: RefCell<HashMap<String, WatchedPaint>>,
    typed: RefCell<Vec<(String, String, bool)>>,
    keys_sent: RefCell<Vec<(String, Vec<String>)>>,
    sends: RefCell<Vec<(String, String, bool, u64)>>,
    send_error: RefCell<Option<HcError>>,
    server_status: RefCell<Option<Result<Value, HcError>>>,
    list_calls: AtomicU64,
    poll_sequence: RefCell<VecDeque<HcTerminal>>,
}

impl FakeHc {
    fn new(terminals: Vec<HcTerminal>) -> Self {
        Self {
            hello: RefCell::new(AdapterHelloInfo {
                version: "0.1.23".to_owned(),
                core: AdapterCoreInfo {
                    id: "c1".to_owned(),
                    name: "lab".to_owned(),
                },
                methods: vec![
                    "doc.get".to_owned(),
                    "doc.set".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.label".to_owned(),
                    "terminal.kill".to_owned(),
                    "terminal.rm".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.read".to_owned(),
                    "terminal.keys".to_owned(),
                    "terminal.send".to_owned(),
                    "terminal.attach".to_owned(),
                    "server.status".to_owned(),
                ],
                logout_warning: None,
            }),
            docs: RefCell::new(HashMap::new()),
            terminals: RefCell::new(terminals),
            next_num: AtomicU64::new(100),
            reads: RefCell::new(HashMap::new()),
            paints: RefCell::new(HashMap::new()),
            typed: RefCell::new(Vec::new()),
            keys_sent: RefCell::new(Vec::new()),
            sends: RefCell::new(Vec::new()),
            send_error: RefCell::new(None),
            server_status: RefCell::new(None),
            list_calls: AtomicU64::new(0),
            poll_sequence: RefCell::new(VecDeque::new()),
        }
    }

    fn set_doc(&self, name: &str, value: Option<Value>, version: u64) {
        self.docs
            .borrow_mut()
            .insert(name.to_owned(), DocValue { value, version });
    }
}

impl AdapterHcClient for FakeHc {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError> {
        Ok(self.hello.borrow().clone())
    }

    fn doc_get(&self, name: &str) -> Result<DocValue, HcError> {
        Ok(self.docs.borrow().get(name).cloned().unwrap_or_default())
    }

    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), HcError> {
        let mut docs = self.docs.borrow_mut();
        let entry = docs.entry(name.to_owned()).or_default();
        if entry.version != version {
            return Err(HcError::reply("conflict", "version mismatch"));
        }
        entry.value = Some(value.clone());
        entry.version += 1;
        Ok(())
    }

    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, HcError> {
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        let terms = self.terminals.borrow();
        if all {
            Ok(terms.clone())
        } else {
            Ok(terms
                .iter()
                .filter(|t| t.state == "live")
                .cloned()
                .collect())
        }
    }

    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        if let Some(next) = self.poll_sequence.borrow_mut().pop_front() {
            return Ok(next);
        }
        self.terminals
            .borrow()
            .iter()
            .find(|t| t.address == terminal)
            .cloned()
            .ok_or_else(|| HcError::reply("not_found", format!("no terminal {terminal}")))
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        let mut terms = self.terminals.borrow_mut();
        let Some(found) = terms.iter_mut().find(|t| t.address == terminal) else {
            return Err(HcError::reply(
                "not_found",
                format!("no terminal {terminal}"),
            ));
        };
        let map = found.labels.get_or_insert_with(IndexMap::new);
        for (k, v) in labels {
            if v.is_empty() {
                map.shift_remove(k);
            } else {
                map.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }

    fn terminal_kill(&self, terminal: &str) -> Result<(), HcError> {
        let mut terms = self.terminals.borrow_mut();
        let Some(found) = terms.iter_mut().find(|t| t.address == terminal) else {
            return Err(HcError::reply(
                "not_found",
                format!("no terminal {terminal}"),
            ));
        };
        found.state = "finished".to_owned();
        Ok(())
    }

    fn terminal_rm(&self, terminal: &str) -> Result<(), HcError> {
        let mut terms = self.terminals.borrow_mut();
        let before = terms.len();
        terms.retain(|t| t.address != terminal);
        if terms.len() == before {
            return Err(HcError::reply(
                "not_found",
                format!("no terminal {terminal}"),
            ));
        }
        Ok(())
    }

    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, HcError> {
        let num = self.next_num.fetch_add(1, Ordering::SeqCst);
        let addr = format!("t{num}");
        let mut term = HcTerminal::live(
            addr.clone(),
            params
                .cwd
                .clone()
                .unwrap_or_else(|| "/home/user".to_owned()),
        );
        term.labels = Some(params.labels.clone());
        self.terminals.borrow_mut().push(term);
        Ok(addr)
    }

    fn terminal_read(&self, terminal: &str, _lines: u64) -> Result<TerminalReadResult, HcError> {
        Ok(self
            .reads
            .borrow()
            .get(terminal)
            .cloned()
            .unwrap_or(TerminalReadResult {
                text: String::new(),
                complete: true,
            }))
    }

    fn terminal_keys(&self, terminal: &str, keys: &[String]) -> Result<(), HcError> {
        self.keys_sent
            .borrow_mut()
            .push((terminal.to_owned(), keys.to_vec()));
        Ok(())
    }

    fn terminal_send(
        &self,
        terminal: &str,
        text: &str,
        force: bool,
        draft_hold_ms: u64,
    ) -> Result<(), HcError> {
        if let Some(err) = self.send_error.borrow().clone() {
            return Err(err);
        }
        self.sends
            .borrow_mut()
            .push((terminal.to_owned(), text.to_owned(), force, draft_hold_ms));
        Ok(())
    }

    fn terminal_attach_write(
        &self,
        terminal: &str,
        _cols: u32,
        _rows: u32,
        bytes: &str,
        automatic: bool,
    ) -> Result<(), HcError> {
        self.typed
            .borrow_mut()
            .push((terminal.to_owned(), bytes.to_owned(), automatic));
        Ok(())
    }

    fn terminal_attach_paint(
        &self,
        terminal: &str,
        _cols: u32,
        rows: u32,
        _history: u32,
        _timeout_ms: u64,
    ) -> Result<WatchedPaint, HcError> {
        Ok(self
            .paints
            .borrow()
            .get(terminal)
            .cloned()
            .unwrap_or(WatchedPaint { paint: None, rows }))
    }

    fn machine_exec(
        &self,
        _argv: &[String],
        _env: &IndexMap<String, String>,
        _timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        Ok(MachineExecResult::default())
    }

    fn server_status(&self) -> Result<Value, HcError> {
        match self.server_status.borrow().clone() {
            Some(res) => res,
            None => Err(HcError::reply("unknown_method", "not configured")),
        }
    }
}

struct SeqIdGen(AtomicU64);

impl SeqIdGen {
    fn new() -> Self {
        Self(AtomicU64::new(1))
    }
}

impl IdGenerator for SeqIdGen {
    fn next_id(&self) -> String {
        format!("ovis-id-{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

fn req(method: &str, params: Value) -> Request {
    let map = params.as_object().cloned().unwrap_or_else(Map::new);
    Request {
        id: "1".to_owned(),
        method: method.to_owned(),
        params: map,
    }
}

fn ok_result(reply: Reply) -> Value {
    match reply {
        Reply::Result { result } => result,
        Reply::Error { error } => panic!(
            "expected Ok reply, got error {}: {}",
            error.code, error.message
        ),
    }
}

fn err_code(reply: Reply) -> String {
    match reply {
        Reply::Error { error } => error.code,
        Reply::Result { result } => panic!("expected Error reply, got result {result}"),
    }
}

fn default_deps<'a>(
    clock: &'a VirtualClock,
    fs: &'a StubFsProbe,
    procs: &'a NoopProcessProbe,
    git: &'a NoopCommandRunner,
    ids: &'a SeqIdGen,
) -> AdapterDeps<'a> {
    AdapterDeps {
        clock,
        fs,
        processes: procs,
        git_runner: git,
        acp: None,
        opencode: None,
        id_gen: ids,
    }
}

fn labeled_term(addr: &str, ws: &str, tab: &str, ws_name: &str, cwd: &str) -> HcTerminal {
    let mut t = HcTerminal::live(addr, cwd);
    let mut labels = IndexMap::new();
    labels.insert(SPACE_LABEL.to_owned(), ws.to_owned());
    labels.insert(TAB_LABEL.to_owned(), tab.to_owned());
    labels.insert(WORKSPACE_NAME_LABEL.to_owned(), ws_name.to_owned());
    t.labels = Some(labels);
    t
}

#[test]
fn ping_reports_capabilities_for_app_owned_vs_ovis_owned_core() {
    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let hc = FakeHc::new(vec![HcTerminal::live("t1", "/work")]);
    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });

    // Ovis owns layout (no herdr-app doc) and doc.set is advertised.
    let res = ok_result(core.answer(&hc, &deps, &req("ping", json!({}))));
    assert_eq!(res["protocol"], 22);
    assert_eq!(res["capabilities"]["runtime"], "herdr-core");
    assert_eq!(res["capabilities"]["restore_screen"], true);
    assert_eq!(
        res["capabilities"]["layout"],
        json!({ "rename": true, "split": true, "move": true, "arrange": true, "worktrees": true })
    );

    // Herdr app owns layout -> all layout mutations false.
    hc.set_doc(LAYOUT_DOC, Some(json!({ "spaces": [] })), 1);
    let res2 = ok_result(core.answer(&hc, &deps, &req("ping", json!({}))));
    assert_eq!(
        res2["capabilities"]["layout"],
        json!({ "rename": false, "split": false, "move": false, "arrange": false, "worktrees": false })
    );

    // Foreign ovis-layout schema -> split & arrange false, rename & move true.
    hc.set_doc(LAYOUT_DOC, None, 0);
    hc.set_doc(OVIS_LAYOUT_DOC, Some(json!({ "schema": 99 })), 1);
    let res3 = ok_result(core.answer(&hc, &deps, &req("ping", json!({}))));
    assert_eq!(
        res3["capabilities"]["layout"],
        json!({ "rename": true, "split": false, "move": true, "arrange": false, "worktrees": true })
    );
}

#[test]
fn session_snapshot_pane_get_and_agent_get_with_acp_and_logout_warning() {
    struct StaticAcp(AcpChildInfo);
    impl AcpRegistry for StaticAcp {
        fn for_pane(&self, pane_id: &str) -> Option<AcpChildInfo> {
            if pane_id == self.0.terminal {
                Some(self.0.clone())
            } else {
                None
            }
        }
    }

    let mut t1 = labeled_term("t1", "ws1", "tab1", "api", "/work/api");
    t1.status = Some(HcStatus {
        state: "blocked".to_owned(),
        app: Some("claude".to_owned()),
        ..Default::default()
    });
    let mut t2 = labeled_term("t2", "ws1", "tab2", "api", "/work/api");
    t2.labels
        .get_or_insert_with(IndexMap::new)
        .insert("ovis.acp".to_owned(), "child-1".to_owned());

    let hc = FakeHc::new(vec![t1, t2]);
    *hc.server_status.borrow_mut() = Some(Ok(json!({
        "keeps_running_after_logout": false,
        "logout_linger_user": "alice"
    })));

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let acp = StaticAcp(AcpChildInfo {
        id: "child-1".to_owned(),
        harness: "codex".to_owned(),
        terminal: "t2".to_owned(),
        status: "working".to_owned(),
        agent_gone: false,
        terminal_ready: false,
        plan: None,
        hold_generation: Some(2),
    });
    let deps = AdapterDeps {
        clock: &clock,
        fs: &fs,
        processes: &procs,
        git_runner: &git,
        acp: Some(&acp),
        opencode: None,
        id_gen: &ids,
    };

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    let snap = ok_result(core.answer(&hc, &deps, &req("session.snapshot", json!({}))));
    assert_eq!(snap["snapshot"]["logout_warning"]["linger_user"], "alice");
    let panes = snap["snapshot"]["panes"].as_array().unwrap();
    assert_eq!(panes.len(), 2);
    let p2 = panes.iter().find(|p| p["pane_id"] == "t2").unwrap();
    assert_eq!(p2["agent"], "codex");
    assert_eq!(p2["acp_child"], true);
    assert_eq!(p2["acp_hold"]["generation"], 2);

    let agent = ok_result(core.answer(&hc, &deps, &req("agent.get", json!({ "target": "t1" }))));
    assert_eq!(agent["type"], "agent_info");
    assert_eq!(agent["agent"]["agent"], "claude");

    // Remote machine address rejected as not found.
    assert_eq!(
        err_code(core.answer(
            &hc,
            &deps,
            &req("pane.get", json!({ "pane_id": "other/t1" }))
        )),
        "pane_not_found"
    );
}

#[test]
fn pane_read_handles_ansi_paint_recent_alternate_screen_and_pane_places_cache() {
    let t1 = labeled_term("t1", "ws1", "tab1", "api", "/work/api");
    let hc = FakeHc::new(vec![t1]);
    hc.reads.borrow_mut().insert(
        "t1".to_owned(),
        TerminalReadResult {
            text: "line1\nline2\nline3\nline4".to_owned(),
            complete: true,
        },
    );
    hc.paints.borrow_mut().insert(
        "t1".to_owned(),
        WatchedPaint {
            paint: Some(format!("{PAINT_CLEAR}\x1b[32mgreen \x1b[0m   {PAINT_END}")),
            rows: 24,
        },
    );

    let clock = VirtualClock::new(10_000);
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    core.places_mut().hearing_changed(true);
    let _ = ok_result(core.answer(&hc, &deps, &req("session.snapshot", json!({}))));
    let lists_after_snap = hc.list_calls.load(Ordering::SeqCst);

    // ANSI visible read uses watched paint & reuses PanePlaces without re-listing terminals.
    let ansi = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.read",
            json!({ "pane_id": "t1", "format": "ansi", "source": "visible" }),
        ),
    ));
    assert_eq!(ansi["read"]["text"], "\x1b[32mgreen \x1b[0m");
    assert_eq!(hc.list_calls.load(Ordering::SeqCst), lists_after_snap);

    // Recent read trims to requested line count.
    let recent = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.read",
            json!({ "pane_id": "t1", "source": "recent", "lines": 2 }),
        ),
    ));
    assert_eq!(recent["read"]["text"], "line3\nline4");
    assert_eq!(recent["read"]["truncated"], false);

    // Place-keeping event does not invalidate cache; turn event on t1 does.
    core.places_mut().hear(&HcEvent {
        event_type: "title".to_owned(),
        terminal: Some("t1".to_owned()),
        machine: None,
        data: None,
    });
    assert!(core.places().pane("t1", clock.now_ms()).is_some());
    core.places_mut().hear(&HcEvent {
        event_type: "turn".to_owned(),
        terminal: Some("t1".to_owned()),
        machine: None,
        data: None,
    });
    assert!(core.places().pane("t1", clock.now_ms()).is_none());
}

#[test]
fn server_agent_manifests_lists_only_9_supported_engines() {
    let hc = FakeHc::new(vec![]);
    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    let res = ok_result(core.answer(&hc, &deps, &req("server.agent_manifests", json!({}))));
    let agents: Vec<&str> = res["manifests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["agent"].as_str().unwrap())
        .collect();
    assert_eq!(
        agents,
        vec!["claude", "codex", "omp", "pi", "opencode", "kimi", "grok", "agy", "zcode"]
    );

    // Windows + other_machine hides manifests.
    let mut remote_win = AdapterCore::new(AdapterOptions {
        platform: "win32".to_owned(),
        other_machine: true,
        ..Default::default()
    });
    let res2 = ok_result(remote_win.answer(&hc, &deps, &req("server.agent_manifests", json!({}))));
    assert_eq!(res2["manifests"].as_array().unwrap().len(), 0);
}

#[test]
fn agent_start_types_quoted_command_and_polls_until_agent_in_front() {
    let mut shell = labeled_term("t1", "ws1", "tab1", "api", "/work");
    shell.pid = Some(42);
    shell.argv = Some(vec!["/bin/zsh".to_owned(), "-l".to_owned()]);
    shell.foreground = Some(HcForeground {
        pid: 42,
        name: "zsh".to_owned(),
        argv: Some(vec!["-zsh".to_owned()]),
        cwd: None,
    });

    let mut running_claude = shell.clone();
    running_claude.foreground = Some(HcForeground {
        pid: 99,
        name: "claude".to_owned(),
        argv: Some(vec![
            "claude".to_owned(),
            "--resume".to_owned(),
            "s1".to_owned(),
        ]),
        cwd: None,
    });

    let hc = FakeHc::new(vec![shell.clone()]);
    // First terminal_get (validation) + second terminal_get (type_bytes) see idle shell;
    // third terminal_get (poll) sees claude in front.
    hc.poll_sequence.borrow_mut().push_back(shell.clone());
    hc.poll_sequence.borrow_mut().push_back(shell);
    hc.poll_sequence.borrow_mut().push_back(running_claude);

    let clock = VirtualClock::new(1000);
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    let reply = core.answer(
        &hc,
        &deps,
        &req(
            "agent.start",
            json!({
                "pane_id": "t1",
                "kind": "claude",
                "args": ["--resume", "s1"],
                "ovis_browser_url": "http://127.0.0.1:9222",
                "ovis_browser_token_file": "/tmp/tok"
            }),
        ),
    );
    let res = ok_result(reply);
    assert_eq!(res, json!({ "type": "agent_started", "pane_id": "t1" }));
    let typed = hc.typed.borrow();
    assert_eq!(typed.len(), 1);
    assert!(typed[0].1.starts_with('\u{0015}'));
    assert!(typed[0]
        .1
        .contains("OVIS_BROWSER_CDP_URL=http://127.0.0.1:9222"));
    assert!(typed[0].1.contains("claude"));
}

#[test]
fn send_keys_batches_printable_and_named_keys_and_agent_prompt_handles_draft_and_agy_force() {
    let mut t1 = labeled_term("t1", "ws1", "tab1", "api", "/work");
    t1.status = Some(HcStatus {
        state: "blocked".to_owned(),
        app: Some("antigravity".to_owned()),
        kind: Some("permission".to_owned()),
        msg: Some("Approve plan".to_owned()),
        ..Default::default()
    });
    let hc = FakeHc::new(vec![t1]);
    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });

    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.send_keys",
            json!({ "pane_id": "t1", "keys": ["a", "b", "Up", "c", "Ctrl+c"] }),
        ),
    ));
    assert_eq!(hc.typed.borrow().len(), 2);
    assert_eq!(hc.typed.borrow()[0].1, "ab");
    assert_eq!(hc.typed.borrow()[1].1, "c");
    assert_eq!(hc.keys_sent.borrow().len(), 2);

    // agy plan review sets force = true.
    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req("agent.prompt", json!({ "target": "t1", "text": "approve" })),
    ));
    assert!(hc.sends.borrow()[0].2);

    // Cancelled reply translates to input_draft with AGENT_INPUT_DRAFT_MESSAGE.
    *hc.send_error.borrow_mut() = Some(HcError::reply("cancelled", "cancelled"));
    let reply = core.answer(
        &hc,
        &deps,
        &req("agent.prompt", json!({ "target": "t1", "text": "hi" })),
    );
    match reply {
        Reply::Error { error } => {
            assert_eq!(error.code, "input_draft");
            assert_eq!(error.message, AGENT_INPUT_DRAFT_MESSAGE);
        }
        Reply::Result { .. } => panic!("expected input_draft"),
    }
}

#[test]
fn layout_commands_create_split_resize_swap_zoom_rename_move_and_close() {
    let hc = FakeHc::new(vec![]);
    let clock = VirtualClock::default();
    let fs = StubFsProbe {
        home: "/home/u".to_owned(),
        existing: vec!["/work".to_owned()],
    };
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = default_deps(&clock, &fs, &procs, &git, &ids);

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });

    let ws = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "workspace.create",
            json!({ "label": "main", "cwd": "/work" }),
        ),
    ));
    let ws_id = ws["workspace"]["workspace_id"].as_str().unwrap().to_owned();
    let tab_id = ws["tab"]["tab_id"].as_str().unwrap().to_owned();
    let p1 = ws["root_pane"]["pane_id"].as_str().unwrap().to_owned();

    let split = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.split",
            json!({ "target_pane_id": p1, "direction": "right" }),
        ),
    ));
    let p2 = split["pane"]["pane_id"].as_str().unwrap().to_owned();

    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "layout.set_split_ratio",
            json!({ "tab_id": tab_id, "path": [], "ratio": 0.4 }),
        ),
    ));
    let resized = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.resize",
            json!({ "pane_id": p1, "direction": "right", "amount": 0.1 }),
        ),
    ));
    assert_eq!(resized["resize"]["changed"], true);

    let swapped = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.swap",
            json!({ "source_pane_id": p1, "target_pane_id": p2 }),
        ),
    ));
    assert_eq!(swapped["swap"]["changed"], true);

    let zoomed = ok_result(core.answer(
        &hc,
        &deps,
        &req("pane.zoom", json!({ "pane_id": p1, "mode": "on" })),
    ));
    assert_eq!(zoomed["zoom"]["zoomed"], true);

    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "workspace.rename",
            json!({ "workspace_id": ws_id, "label": "renamed" }),
        ),
    ));
    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req("pane.rename", json!({ "pane_id": p1, "label": null })),
    ));
    let moved = ok_result(core.answer(
        &hc,
        &deps,
        &req(
            "pane.move",
            json!({ "pane_id": p2, "destination": { "type": "new_tab", "workspace_id": ws_id, "label": "tab2" } }),
        ),
    ));
    assert_eq!(moved["move_result"]["pane"]["pane_id"], p2);

    let _ = ok_result(core.answer(&hc, &deps, &req("pane.close", json!({ "pane_id": p2 }))));
    let _ = ok_result(core.answer(
        &hc,
        &deps,
        &req("workspace.close", json!({ "workspace_id": ws_id })),
    ));
    assert!(hc.terminals.borrow().is_empty());
}

#[test]
fn worktree_list_and_other_machine_refusal() {
    struct StubGit;
    impl CommandRunner for StubGit {
        fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
            let stdout = if req.args.iter().any(|a| a == "rev-parse") {
                "/srv/repo\n/srv/repo/.git\n/srv/repo/.git\n"
            } else {
                "worktree /srv/repo\0HEAD abc\0branch refs/heads/main\0\0worktree /srv/repo-wt\0HEAD def\0branch refs/heads/feat/x\0\0"
            };
            Ok(CommandOutput {
                code: Some(0),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
                timed_out: false,
                truncated: false,
            })
        }
    }

    let t1 = labeled_term("t1", "ws1", "tab1", "repo", "/srv/repo");
    let hc = FakeHc::new(vec![t1]);
    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = StubGit;
    let ids = SeqIdGen::new();
    let deps = AdapterDeps {
        clock: &clock,
        fs: &fs,
        processes: &procs,
        git_runner: &git,
        acp: None,
        opencode: None,
        id_gen: &ids,
    };

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    let listed = ok_result(core.answer(
        &hc,
        &deps,
        &req("worktree.list", json!({ "workspace_id": "ws1" })),
    ));
    assert_eq!(listed["source"]["repo_name"], "repo");
    assert_eq!(listed["worktrees"].as_array().unwrap().len(), 2);
    assert_eq!(listed["worktrees"][1]["label"], "feat-x");
    assert_eq!(listed["worktrees"][1]["is_linked_worktree"], true);

    // other_machine refuses all worktree.* calls.
    let mut remote = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        other_machine: true,
        ..Default::default()
    });
    assert_eq!(
        err_code(remote.answer(
            &hc,
            &deps,
            &req("worktree.list", json!({ "workspace_id": "ws1" })),
        )),
        "unsupported"
    );
}

#[test]
fn session_labeler_opencode_tracker_and_protocol_helpers() {
    let hc = FakeHc::new(vec![HcTerminal::live("t1", "/work")]);
    let mut labeler = SessionLabeler::new();
    assert!(labeler.label(&hc, "t1", "", &["s1".to_owned(), "s2".to_owned()]));
    assert!(!labeler.label(&hc, "t1", "", &["s1".to_owned(), "s2".to_owned()]));
    labeler.stop(false);
    assert!(!labeler.label(&hc, "t1", "", &["s3".to_owned()]));

    struct Hooks;
    impl OpenCodeHooks for Hooks {
        fn titled(&self, title: &str) -> Vec<String> {
            if title == "OC | first" {
                vec!["ses_1".to_owned()]
            } else {
                vec![]
            }
        }
        fn roots(&self, ids: &[String], _pid: Option<i64>) -> Option<Vec<UntitledShown>> {
            Some(
                ids.iter()
                    .map(|id| UntitledShown {
                        id: id.clone(),
                        untitled: true,
                    })
                    .collect(),
            )
        }
    }

    let mut tracker = OpenCodeSessionTracker::new();
    let mut term = HcTerminal::live("t1", "/work");
    term.status = Some(HcStatus {
        state: "working".to_owned(),
        app: Some("opencode".to_owned()),
        ..Default::default()
    });
    term.records = Some(json!({ "ses_1": { "app": "opencode" } }));
    term.title = Some(OPENCODE_UNTITLED_TITLE.to_owned());
    let sess = tracker.session_of(&hc, &term, Some(&Hooks)).unwrap();
    assert_eq!(sess.value, "ses_1");
    assert_eq!(
        hc.terminals.borrow()[0]
            .labels
            .as_ref()
            .and_then(|l| l.get(OPENCODE_SESSIONS_LABEL))
            .map(String::as_str),
        Some("ses_1")
    );

    // Pure helpers
    assert!(parse_request("not json").is_none());
    assert_eq!(
        windows_program(r"C:\Windows\System32\PowerShell.EXE"),
        "powershell"
    );
    assert_eq!(
        start_shell_of(&["/bin/bash".to_owned(), "-l".to_owned()], "linux"),
        Some(StartShell::Posix)
    );
    assert_eq!(
        start_shell_of(
            &[
                "pwsh.exe".to_owned(),
                "-NoLogo".to_owned(),
                "-Command".to_owned(),
                "$global:__hc_prompt = $function:prompt; foo".to_owned()
            ],
            "win32"
        ),
        Some(StartShell::Pwsh)
    );
    assert_eq!(
        start_shell_of(
            &["cmd.exe".to_owned(), "/c".to_owned(), "dir".to_owned()],
            "win32"
        ),
        None
    );
    assert_eq!(
        start_line(StartShell::Cmd, "claude", &["--flag", "a b"]).unwrap(),
        "claude \"--flag\" \"a b\"\r"
    );
    assert_eq!(
        herdr_code(&HcError::new("closed", "eof"), "pane_not_found"),
        "connect_failed"
    );
    assert_eq!(
        herdr_code(&HcError::reply("blocked", "busy"), "pane_not_found"),
        "agent_blocked"
    );
    assert_eq!(without_plain_trailing_spaces("hi   "), "hi");
    assert_eq!(
        without_plain_trailing_spaces("\x1b[44m \x1b[0m   "),
        "\x1b[44m \x1b[0m"
    );

    let alt_paint = format!("{PAINT_CLEAR}main\x1b[?1049halt line  {PAINT_END}");
    assert!(alternate_screen_at(&alt_paint).is_some());
    assert_eq!(painted_screen(&alt_paint, 10).as_deref(), Some("alt line"));
}

#[test]
fn pane_process_info_uses_foreground_job_and_windows_process_probe() {
    struct MockProcs;
    impl ProcessProbe for MockProcs {
        fn windows_process_table(&self, _timeout_ms: u64) -> Vec<ProcessRow> {
            vec![
                ProcessRow {
                    pid: 10,
                    parent: 1,
                    path: Some(
                        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe".to_owned(),
                    ),
                    command_line: Some("powershell.exe".to_owned()),
                    started: Some(100),
                },
                ProcessRow {
                    pid: 20,
                    parent: 10,
                    path: Some("C:\\Windows\\System32\\conhost.exe".to_owned()),
                    command_line: Some("conhost.exe".to_owned()),
                    started: Some(101),
                },
            ]
        }
        fn job_processes_below(&self, pid: i64) -> Option<Vec<JobProcess>> {
            if pid == 50 {
                Some(vec![JobProcess {
                    pid: 51,
                    name: "claude".to_owned(),
                    argv: vec!["claude".to_owned()],
                }])
            } else {
                None
            }
        }
    }

    let mut t1 = HcTerminal::live("t1", "/work");
    t1.pid = Some(10);
    t1.foreground = Some(HcForeground {
        pid: 50,
        name: "sh".to_owned(),
        argv: Some(vec!["sh".to_owned(), "-c".to_owned(), "claude".to_owned()]),
        cwd: None,
    });
    let hc = FakeHc::new(vec![t1]);
    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = MockProcs;
    let git = NoopCommandRunner;
    let ids = SeqIdGen::new();
    let deps = AdapterDeps {
        clock: &clock,
        fs: &fs,
        processes: &procs,
        git_runner: &git,
        acp: None,
        opencode: None,
        id_gen: &ids,
    };

    let mut core = AdapterCore::new(AdapterOptions {
        platform: "linux".to_owned(),
        ..Default::default()
    });
    let info = ok_result(core.answer(
        &hc,
        &deps,
        &req("pane.process_info", json!({ "pane_id": "t1" })),
    ));
    let fg = info["process_info"]["foreground_processes"]
        .as_array()
        .unwrap();
    assert!(fg.iter().any(|p| p["name"] == "claude"));
}
