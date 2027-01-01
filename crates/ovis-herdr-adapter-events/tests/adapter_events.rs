//! Self-contained integration tests porting the event-stream, subscribe, backpressure,
//! disconnect cleanup, and reconnect portions of `work/ovis/server/herdr-core/adapter.test.ts`.

use std::cell::RefCell;

use indexmap::IndexMap;
use ovis_herdr_adapter_core::traits::NoopOpenCodeHooks;
use ovis_herdr_adapter_events::{
    start_herdr_core_adapter, AcpChildInfo, AcpRegistry, AdapterCoreInfo, AdapterDeps,
    AdapterEventsError, AdapterHcClient, AdapterHelloInfo, AdapterOptions, BufferSink,
    ConnectionState, DefaultIdGenerator, EventStreamOpenResult, HcError, HcEventStreamClient,
    HerdrCoreAdapter, MachineExecResult, NoopCommandRunner, NoopProcessProbe, OpenCodeHooks,
    StopOptions, StubFsProbe, StubSocketProbe, TerminalReadResult, VirtualClock, WatchedPaint,
    EVENT_LINE_BYTES,
};
use ovis_herdr_layout::layout_ops::{DocValue, RunTerminalParams};
use ovis_herdr_layout::types::HcTerminal;
use serde_json::{json, Value};

#[derive(Default)]
struct MockHcState {
    version: String,
    terminals: Vec<HcTerminal>,
    seed_terminals: Vec<Value>,
    fail_open: bool,
    fail_hello: bool,
    next_channel: u64,
    closed_channels: Vec<u64>,
    terminal_list_calls: usize,
    terminal_read_calls: usize,
    label_writes: Vec<(String, IndexMap<String, String>)>,
}

struct MockHc {
    state: RefCell<MockHcState>,
}

impl MockHc {
    fn new(version: &str, terminals: Vec<HcTerminal>, seed_terminals: Vec<Value>) -> Self {
        Self {
            state: RefCell::new(MockHcState {
                version: version.to_owned(),
                terminals,
                seed_terminals,
                next_channel: 1,
                ..MockHcState::default()
            }),
        }
    }
}

impl AdapterHcClient for MockHc {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError> {
        let s = self.state.borrow();
        if s.fail_hello {
            return Err(HcError::new("closed", "hc could not be started"));
        }
        Ok(AdapterHelloInfo {
            version: s.version.clone(),
            core: AdapterCoreInfo {
                id: "core-1".to_owned(),
                name: "local".to_owned(),
            },
            methods: vec!["doc.get".to_owned(), "doc.set".to_owned()],
            logout_warning: None,
        })
    }

    fn doc_get(&self, _name: &str) -> Result<DocValue, HcError> {
        Ok(DocValue {
            value: None,
            version: 1,
        })
    }

    fn doc_set(&self, _name: &str, _value: &Value, _version: u64) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_list(&self, _all: bool) -> Result<Vec<HcTerminal>, HcError> {
        let mut s = self.state.borrow_mut();
        s.terminal_list_calls += 1;
        Ok(s.terminals.clone())
    }

    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        let s = self.state.borrow();
        s.terminals
            .iter()
            .find(|t| t.address == terminal)
            .cloned()
            .ok_or_else(|| HcError::new("not_found", format!("terminal {terminal} not found")))
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        let mut s = self.state.borrow_mut();
        s.label_writes.push((terminal.to_owned(), labels.clone()));
        Ok(())
    }

    fn terminal_kill(&self, _terminal: &str) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_rm(&self, _terminal: &str) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_run(&self, _params: &RunTerminalParams) -> Result<String, HcError> {
        Ok("t-new".to_owned())
    }

    fn terminal_read(&self, _terminal: &str, _lines: u64) -> Result<TerminalReadResult, HcError> {
        let mut s = self.state.borrow_mut();
        s.terminal_read_calls += 1;
        Ok(TerminalReadResult {
            text: "ok".to_owned(),
            complete: true,
        })
    }

    fn terminal_keys(&self, _terminal: &str, _keys: &[String]) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_send(
        &self,
        _terminal: &str,
        _text: &str,
        _force: bool,
        _draft_hold_ms: u64,
    ) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_attach_write(
        &self,
        _terminal: &str,
        _cols: u32,
        _rows: u32,
        _bytes: &str,
        _automatic: bool,
    ) -> Result<(), HcError> {
        Ok(())
    }

    fn terminal_attach_paint(
        &self,
        _terminal: &str,
        _cols: u32,
        rows: u32,
        _history: u32,
        _timeout_ms: u64,
    ) -> Result<WatchedPaint, HcError> {
        Ok(WatchedPaint { paint: None, rows })
    }

    fn machine_exec(
        &self,
        _argv: &[String],
        _env: &IndexMap<String, String>,
        _timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        Ok(MachineExecResult::default())
    }
}

impl HcEventStreamClient for MockHc {
    fn open_event_stream(&self) -> Result<EventStreamOpenResult, HcError> {
        let mut s = self.state.borrow_mut();
        if s.fail_open {
            return Err(HcError::new("closed", "hc stream unavailable"));
        }
        let ch = s.next_channel;
        s.next_channel += 1;
        Ok(EventStreamOpenResult {
            channel_id: ch,
            seq: Some(1),
            terminals: s.seed_terminals.clone(),
        })
    }

    fn close_event_stream(&self, channel_id: u64) -> Result<(), HcError> {
        self.state.borrow_mut().closed_channels.push(channel_id);
        Ok(())
    }
}

fn default_deps<'a>(
    clock: &'a VirtualClock,
    fs: &'a StubFsProbe,
    procs: &'a NoopProcessProbe,
    git: &'a NoopCommandRunner,
    id_gen: &'a DefaultIdGenerator,
    acp: Option<&'a dyn AcpRegistry>,
    opencode: Option<&'a dyn OpenCodeHooks>,
) -> AdapterDeps<'a> {
    AdapterDeps {
        clock,
        fs,
        processes: procs,
        git_runner: git,
        acp,
        opencode,
        id_gen,
    }
}

fn notify_line(method: &str, params: Value) -> String {
    format!("{}\n", json!({ "method": method, "params": params }))
}

#[test]
fn streams_subscribed_panes_finish_variants_and_ends_on_missed() {
    let hc = MockHc::new(
        "0.1.22",
        vec![
            HcTerminal::live("t1", "/work"),
            HcTerminal::live("t2", "/work"),
        ],
        vec![],
    );
    let probe = StubSocketProbe::new(false, false);
    let mut facade =
        start_herdr_core_adapter("/tmp/test.sock", AdapterOptions::default(), &probe).unwrap();

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let id_gen = DefaultIdGenerator;
    let deps = default_deps(&clock, &fs, &procs, &git, &id_gen, None, None);

    let mut conn = ConnectionState::new();
    let mut sink = BufferSink::new();
    let req = format!(
        "{}\n",
        json!({
            "id": "sub-1",
            "method": "events.subscribe",
            "params": {
                "subscriptions": [
                    {"type": "pane.created"},
                    {"type": "pane.agent_status_changed", "pane_id": "t1"}
                ]
            }
        })
    );
    let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};
    let sub_id = facade
        .handle_connection_data(
            &mut conn,
            &mut sink,
            req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap()
        .unwrap();

    assert_eq!(facade.active_subscription_count(), 1);
    assert_eq!(facade.layout_watcher_count(), 1);

    let payload = [
        notify_line(
            "event",
            json!({"seq": 2, "type": "status", "terminal": "t2", "data": {"status": {"app": "codex", "state": "working"}}}),
        ),
        notify_line(
            "event",
            json!({"seq": 3, "type": "status", "terminal": "t1", "data": {"status": {"app": "claude-code", "state": "working"}}}),
        ),
        notify_line(
            "event",
            json!({"seq": 4, "type": "status", "terminal": "t1", "data": {"status": {"app": "omp", "state": "error"}}}),
        ),
        notify_line(
            "event",
            json!({"seq": 5, "type": "finished", "terminal": "t1", "data": {"reason": "exited"}}),
        ),
        notify_line(
            "event",
            json!({"seq": 6, "type": "finished", "terminal": "t2", "data": {"reason": "killed"}}),
        ),
        notify_line("missed", json!({"seq": 9, "terminals": []})),
    ]
    .concat();

    facade
        .feed_hc_event_chunk(
            sub_id,
            payload.as_bytes(),
            &hc,
            &mut conn,
            &mut sink,
            Some(&mut no_obs),
            None,
        )
        .unwrap();

    assert!(sink.is_ended());
    assert_eq!(facade.active_subscription_count(), 0);
    assert_eq!(hc.state.borrow().closed_channels, vec![1]);

    let frames = sink.json_frames().unwrap();
    assert_eq!(
        frames,
        vec![
            json!({"id": "sub-1", "result": {"type": "subscription_started"}}),
            json!({"event": "pane.agent_status_changed", "data": {"pane_id": "t1", "agent_status": "working", "agent": "claude"}}),
            json!({"event": "pane.agent_status_changed", "data": {"pane_id": "t1", "agent_status": "unknown", "agent": "omp"}}),
            json!({"event": "pane.exited", "data": {"type": "pane_exited", "pane_id": "t1"}}),
            json!({"event": "pane.closed", "data": {"type": "pane_closed", "pane_id": "t1"}}),
            json!({"event": "pane.closed", "data": {"type": "pane_closed", "pane_id": "t2"}}),
        ]
    );
}

#[test]
fn acknowledges_before_event_bundled_with_subscribe_response() {
    let hc = MockHc::new("0.1.23", vec![HcTerminal::live("t1", "/work")], vec![]);
    let probe = StubSocketProbe::new(false, false);
    let mut facade =
        start_herdr_core_adapter("/tmp/test.sock", AdapterOptions::default(), &probe).unwrap();

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let id_gen = DefaultIdGenerator;
    let deps = default_deps(&clock, &fs, &procs, &git, &id_gen, None, None);

    let mut conn = ConnectionState::new();
    let mut sink = BufferSink::new();
    let req = format!(
        "{}\n",
        json!({
            "id": "sub-order",
            "method": "events.subscribe",
            "params": {"subscriptions": [{"type": "pane.created"}]}
        })
    );
    let bundled = notify_line("event", json!({"type": "created", "terminal": "t1"}));
    let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};

    let _sub_id = facade
        .handle_connection_data(
            &mut conn,
            &mut sink,
            req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[bundled.as_bytes()],
        )
        .unwrap()
        .unwrap();

    let frames = sink.json_frames().unwrap();
    assert_eq!(
        frames,
        vec![
            json!({"id": "sub-order", "result": {"type": "subscription_started"}}),
            json!({"event": "pane.created", "data": {"type": "pane_created", "pane_id": "t1"}}),
        ]
    );
}

#[test]
fn oversized_event_line_closes_with_bad_frame_with_and_without_newline() {
    for suffix in ["", "\n"] {
        let hc = MockHc::new("0.1.23", vec![], vec![]);
        let probe = StubSocketProbe::new(false, false);
        let mut facade =
            start_herdr_core_adapter("/tmp/test.sock", AdapterOptions::default(), &probe).unwrap();

        let clock = VirtualClock::default();
        let fs = StubFsProbe::default();
        let procs = NoopProcessProbe;
        let git = NoopCommandRunner;
        let id_gen = DefaultIdGenerator;
        let deps = default_deps(&clock, &fs, &procs, &git, &id_gen, None, None);

        let mut conn = ConnectionState::new();
        let mut sink = BufferSink::new();
        let req = format!(
            "{}\n",
            json!({
                "id": "sub-big",
                "method": "events.subscribe",
                "params": {"subscriptions": [{"type": "pane.created"}]}
            })
        );
        let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};
        let sub_id = facade
            .handle_connection_data(
                &mut conn,
                &mut sink,
                req.as_bytes(),
                &hc,
                &deps,
                Some(&mut no_obs),
                &[],
            )
            .unwrap()
            .unwrap();

        let part1 = vec![b' '; 3 * 1024 * 1024];
        let mut part2 = vec![b' '; 1024 * 1024 + 1];
        part2.extend_from_slice(suffix.as_bytes());

        facade
            .feed_hc_event_chunk(
                sub_id,
                &part1,
                &hc,
                &mut conn,
                &mut sink,
                Some(&mut no_obs),
                None,
            )
            .unwrap();
        facade
            .feed_hc_event_chunk(
                sub_id,
                &part2,
                &hc,
                &mut conn,
                &mut sink,
                Some(&mut no_obs),
                None,
            )
            .unwrap();

        assert!(sink.is_ended());
        assert_eq!(facade.active_subscription_count(), 0);
        assert_eq!(hc.state.borrow().closed_channels, vec![1]);

        let frames = sink.json_frames().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[1],
            json!({
                "id": "sub-big",
                "error": {
                    "code": "bad_frame",
                    "message": format!("hc event line exceeds {EVENT_LINE_BYTES} bytes")
                }
            })
        );
    }
}

#[test]
fn reconnect_after_connect_failed_and_stream_close_cleans_up_resources() {
    let hc = MockHc::new("0.1.23", vec![HcTerminal::live("t1", "/work")], vec![]);
    hc.state.borrow_mut().fail_open = true;
    let probe = StubSocketProbe::new(false, false);
    let mut facade =
        start_herdr_core_adapter("/tmp/test.sock", AdapterOptions::default(), &probe).unwrap();

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let id_gen = DefaultIdGenerator;
    let deps = default_deps(&clock, &fs, &procs, &git, &id_gen, None, None);
    let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};

    // First attempt fails with connect_failed.
    let mut conn1 = ConnectionState::new();
    let mut sink1 = BufferSink::new();
    let req = format!(
        "{}\n",
        json!({
            "id": "sub-r1",
            "method": "events.subscribe",
            "params": {"subscriptions": [{"type": "pane.created"}]}
        })
    );
    let res1 = facade
        .handle_connection_data(
            &mut conn1,
            &mut sink1,
            req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap();
    assert!(res1.is_none());
    assert!(sink1.is_ended());
    assert_eq!(
        sink1.json_frames().unwrap(),
        vec![json!({
            "id": "sub-r1",
            "error": {"code": "connect_failed", "message": "hc stream unavailable"}
        })]
    );

    // Reconnect succeeds once hc recovers.
    hc.state.borrow_mut().fail_open = false;
    let mut conn2 = ConnectionState::new();
    let mut sink2 = BufferSink::new();
    let sub2 = facade
        .handle_connection_data(
            &mut conn2,
            &mut sink2,
            req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap()
        .unwrap();
    assert_eq!(facade.active_subscription_count(), 1);

    // Client disconnects -> channel closed, no leaked subscription or layout watcher.
    facade.disconnect_connection(&mut conn2, &hc).unwrap();
    assert_eq!(facade.active_subscription_count(), 0);
    assert_eq!(facade.layout_watcher_count(), 0);
    assert_eq!(hc.state.borrow().closed_channels, vec![1]);
    let _ = sub2;
}

#[test]
fn backpressure_preserves_order_and_never_swallows_write_errors() {
    let mut conn = ConnectionState::new();
    let mut sink = BufferSink::new();
    sink.set_max_write_per_call(Some(5));

    let msg1 = "{\"event\":\"a\",\"n\":1}\n";
    let msg2 = "{\"event\":\"b\",\"n\":2}\n";
    conn.send(&mut sink, msg1, false).unwrap();
    conn.send(&mut sink, msg2, true).unwrap();

    // Still queued due to 5-byte write limit; not ended yet.
    assert!(conn.queued_bytes() > 0);
    assert!(!sink.is_ended());

    // Simulate zero-byte write (kernel buffer full).
    sink.set_max_write_per_call(Some(0));
    conn.flush(&mut sink).unwrap();
    assert!(conn.queued_bytes() > 0);
    assert!(!sink.is_ended());

    // Drain in 7-byte increments.
    sink.set_max_write_per_call(Some(7));
    while conn.queued_bytes() > 0 || !sink.is_ended() {
        conn.flush(&mut sink).unwrap();
    }
    assert_eq!(sink.text(), format!("{msg1}{msg2}"));
    assert!(sink.is_ended());
    assert!(conn.is_closed());

    // Write error must propagate and close connection cleanly.
    let mut conn2 = ConnectionState::new();
    let mut bad_sink = BufferSink::new();
    bad_sink.set_fail_writes(true);
    let err = conn2.send(&mut bad_sink, "hello\n", false).unwrap_err();
    assert!(matches!(err, AdapterEventsError::WriteFailed { .. }));
    assert!(conn2.is_closed());
    assert_eq!(conn2.queued_bytes(), 0);
}

#[test]
fn pane_places_avoids_terminal_list_while_hearing_and_invalidates_on_events() {
    let hc = MockHc::new(
        "0.1.23",
        vec![
            HcTerminal::live("t1", "/work"),
            HcTerminal::live("t2", "/work"),
        ],
        vec![
            json!({"address": "t1", "turn": 1}),
            json!({"address": "t2", "turn": 1}),
        ],
    );
    let probe = StubSocketProbe::new(false, false);
    let mut facade =
        start_herdr_core_adapter("/tmp/test.sock", AdapterOptions::default(), &probe).unwrap();

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let id_gen = DefaultIdGenerator;
    let deps = default_deps(&clock, &fs, &procs, &git, &id_gen, None, None);
    let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};

    // Open subscription so PanePlaces is hearing.
    let mut sub_conn = ConnectionState::new();
    let mut sub_sink = BufferSink::new();
    let sub_req = format!(
        "{}\n",
        json!({"id": "s1", "method": "events.subscribe", "params": {"subscriptions": [{"type": "pane.created"}]}})
    );
    let sub_id = facade
        .handle_connection_data(
            &mut sub_conn,
            &mut sub_sink,
            sub_req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap()
        .unwrap();

    // Take initial snapshot (1 terminal.list).
    let mut c_snap = ConnectionState::new();
    let mut s_snap = BufferSink::new();
    facade
        .handle_connection_data(
            &mut c_snap,
            &mut s_snap,
            b"{\"id\":\"r1\",\"method\":\"session.snapshot\",\"params\":{}}\n",
            &hc,
            &deps,
            None::<&mut fn(&str, u64, &IndexMap<String, String>)>,
            &[],
        )
        .unwrap();
    assert_eq!(hc.state.borrow().terminal_list_calls, 1);

    // pane.read uses cached place -> 0 additional terminal.list calls.
    let mut c_read = ConnectionState::new();
    let mut s_read = BufferSink::new();
    facade
        .handle_connection_data(
            &mut c_read,
            &mut s_read,
            b"{\"id\":\"r2\",\"method\":\"pane.read\",\"params\":{\"pane_id\":\"t1\",\"source\":\"detection\",\"format\":\"text\"}}\n",
            &hc,
            &deps,
            None::<&mut fn(&str, u64, &IndexMap<String, String>)>,
            &[],
        )
        .unwrap();
    assert_eq!(hc.state.borrow().terminal_list_calls, 1);
    assert_eq!(hc.state.borrow().terminal_read_calls, 1);

    // Turn event for t1 invalidates t1 alone, not t2.
    let turn_ev = notify_line(
        "event",
        json!({"seq": 2, "type": "turn", "terminal": "t1", "data": {"turn": 2}}),
    );
    facade
        .feed_hc_event_chunk(
            sub_id,
            turn_ev.as_bytes(),
            &hc,
            &mut sub_conn,
            &mut sub_sink,
            Some(&mut no_obs),
            None,
        )
        .unwrap();

    let mut c_read2 = ConnectionState::new();
    let mut s_read2 = BufferSink::new();
    facade
        .handle_connection_data(
            &mut c_read2,
            &mut s_read2,
            b"{\"id\":\"r3\",\"method\":\"pane.read\",\"params\":{\"pane_id\":\"t2\",\"source\":\"detection\",\"format\":\"text\"}}\n",
            &hc,
            &deps,
            None::<&mut fn(&str, u64, &IndexMap<String, String>)>,
            &[],
        )
        .unwrap();
    assert_eq!(hc.state.borrow().terminal_list_calls, 1);

    // Reading t1 now re-reads the core (terminal_list_calls becomes 2).
    let mut c_read3 = ConnectionState::new();
    let mut s_read3 = BufferSink::new();
    facade
        .handle_connection_data(
            &mut c_read3,
            &mut s_read3,
            b"{\"id\":\"r4\",\"method\":\"pane.read\",\"params\":{\"pane_id\":\"t1\",\"source\":\"detection\",\"format\":\"text\"}}\n",
            &hc,
            &deps,
            None::<&mut fn(&str, u64, &IndexMap<String, String>)>,
            &[],
        )
        .unwrap();
    assert_eq!(hc.state.borrow().terminal_list_calls, 2);
}

#[test]
fn start_adapter_refuses_live_socket_and_replaces_stale_socket_and_acp_and_opencode() {
    // 1. Live socket refusal.
    let live_probe = StubSocketProbe::new(true, true);
    let err = start_herdr_core_adapter("/tmp/live.sock", AdapterOptions::default(), &live_probe)
        .err()
        .unwrap();
    assert!(matches!(
        err,
        AdapterEventsError::SocketAlreadyListening { .. }
    ));

    // 2. Real UnixSocketProbe with stale file on tempdir.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("herdr.sock");
        std::fs::write(&sock_path, b"stale").unwrap();
        let sock_str = sock_path.to_str().unwrap();
        let unix_probe = ovis_herdr_adapter_events::UnixSocketProbe;
        let mut facade =
            start_herdr_core_adapter(sock_str, AdapterOptions::default(), &unix_probe).unwrap();
        assert!(!sock_path.exists());
        assert_eq!(facade.socket_path(), sock_str);
        facade.stop(StopOptions { drain: false });
        assert!(facade.is_stopped());
    }

    // 3. OpenCode session remembered from status event + ACP suppression & forwarding + focus-only noop.
    struct MockAcp;
    impl AcpRegistry for MockAcp {
        fn for_pane(&self, pane_id: &str) -> Option<AcpChildInfo> {
            (pane_id == "t-acp").then(|| AcpChildInfo {
                id: "c1".to_owned(),
                harness: "claude".to_owned(),
                terminal: "t-acp".to_owned(),
                status: "working".to_owned(),
                agent_gone: false,
                terminal_ready: false,
                plan: None,
                hold_generation: None,
            })
        }
    }

    let hc = MockHc::new(
        "0.1.23",
        vec![],
        vec![json!({"address": "t1", "turn": 0, "status": {"app": "opencode", "state": "idle"}})],
    );
    let probe = StubSocketProbe::new(false, false);
    let mut facade =
        start_herdr_core_adapter("/tmp/op.sock", AdapterOptions::default(), &probe).unwrap();

    let clock = VirtualClock::default();
    let fs = StubFsProbe::default();
    let procs = NoopProcessProbe;
    let git = NoopCommandRunner;
    let id_gen = DefaultIdGenerator;
    let opencode = NoopOpenCodeHooks;
    let acp = MockAcp;
    let deps = default_deps(
        &clock,
        &fs,
        &procs,
        &git,
        &id_gen,
        Some(&acp),
        Some(&opencode),
    );
    let mut no_obs = |_: &str, _: u64, _: &IndexMap<String, String>| {};

    // Focus-only subscription acks immediately without opening hc stream.
    let mut focus_conn = ConnectionState::new();
    let mut focus_sink = BufferSink::new();
    let focus_res = facade
        .handle_connection_data(
            &mut focus_conn,
            &mut focus_sink,
            b"{\"id\":\"f1\",\"method\":\"events.subscribe\",\"params\":{\"subscriptions\":[{\"type\":\"pane.focused\"}]}}\n",
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap();
    assert!(focus_res.is_none());
    assert_eq!(
        focus_sink.json_frames().unwrap(),
        vec![json!({"id": "f1", "result": {"type": "subscription_started"}})]
    );

    // Subscribe to t1 + t-acp + layout.
    let mut conn = ConnectionState::new();
    let mut sink = BufferSink::new();
    let req = format!(
        "{}\n",
        json!({
            "id": "s-acp",
            "method": "events.subscribe",
            "params": {"subscriptions": [
                {"type": "pane.created"},
                {"type": "pane.agent_status_changed", "pane_id": "t1"},
                {"type": "pane.agent_status_changed", "pane_id": "t-acp"}
            ]}
        })
    );
    let sub_id = facade
        .handle_connection_data(
            &mut conn,
            &mut sink,
            req.as_bytes(),
            &hc,
            &deps,
            Some(&mut no_obs),
            &[],
        )
        .unwrap()
        .unwrap();

    // OpenCode status event records ses_short into SessionLabeler!
    let oc_ev = notify_line(
        "event",
        json!({
            "seq": 2,
            "type": "status",
            "terminal": "t1",
            "data": {
                "status": {"app": "opencode", "state": "working"},
                "records": {"ses_short": {"app": "opencode", "state": "working"}}
            }
        }),
    );
    // hc status for ACP-owned pane t-acp is suppressed.
    let acp_hc_ev = notify_line(
        "event",
        json!({
            "seq": 3,
            "type": "status",
            "terminal": "t-acp",
            "data": {"status": {"app": "claude-code", "state": "idle"}}
        }),
    );
    facade
        .feed_hc_event_chunk(
            sub_id,
            format!("{oc_ev}{acp_hc_ev}").as_bytes(),
            &hc,
            &mut conn,
            &mut sink,
            Some(&mut no_obs),
            Some(&acp),
        )
        .unwrap();

    assert_eq!(
        facade.core().tracker().labeler().last_written("t1"),
        Some("ses_short")
    );

    // Explicit ACP status notification emits status + layout.updated.
    let child = acp.for_pane("t-acp").unwrap();
    facade
        .notify_acp_status(sub_id, &child, &mut conn, &mut sink)
        .unwrap();

    let frames = sink.json_frames().unwrap();
    assert_eq!(
        frames,
        vec![
            json!({"id": "s-acp", "result": {"type": "subscription_started"}}),
            json!({"event": "pane.agent_status_changed", "data": {"pane_id": "t1", "agent_status": "working", "agent": "opencode"}}),
            json!({"event": "pane.agent_status_changed", "data": {"pane_id": "t-acp", "agent_status": "working", "agent": "claude"}}),
            json!({"event": "layout.updated", "data": {"type": "layout_updated"}}),
        ]
    );

    // stop_with_cleanup closes active subscription cleanly.
    facade
        .stop_with_cleanup(StopOptions { drain: true }, &hc, &probe)
        .unwrap();
    assert_eq!(facade.active_subscription_count(), 0);
    assert_eq!(hc.state.borrow().closed_channels, vec![1]);
}
