use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use ovis_herdr_client::{
    AgentStartOptions, BrowserDoor, ConnectError, DEFAULT_TIMEOUT_MS, EnvMap, EventFrame,
    FailureViewOutput, HC_MACHINE_DEFAULT_TIMEOUT_MS, HerdrClient, HerdrError, HerdrSubscription,
    LARGE_REPLY_BYTES, LINE_BYTES, MockConnectionScript, MockHerdrTransport, PASSING_FOCUS_MS,
    PaneFindMatch, PaneFindRequest, PaneReadOptions, PaneScrollInfo, PaneTextPoint, Platform,
    PluginInvocationContext, ReadOutcome, Reply, SubscribeHandlers, TabCreateOptions, ToolDoor,
    WorkspaceCreateOptions, WorktreeCreateOptions, WorktreeExpectation, WorktreeOpenOptions,
    WorktreeRemoveExpected, WriteOutcome, default_timeout_ms, fault_of, herdr_fault,
    herdr_rpc_count_requested, herdr_socket_path, is_older_herdr_error_id, live_sessions_refused,
    read_reply, refuse_live_herdr, reply_line_limit, runtime_identity, same_socket,
    same_socket_with_cwd, socket_address_with, strip_vt_control_characters,
    terminal_attach_supported, transport_failure_code, viewport_top,
};
use serde_json::{Value, json};

fn sample_pane(pane_id: &str, tab_id: &str, ws_id: &str, scroll: Option<Value>) -> Value {
    json!({
        "pane_id": pane_id,
        "tab_id": tab_id,
        "workspace_id": ws_id,
        "terminal_id": format!("term-{pane_id}"),
        "agent_status": "idle",
        "focused": true,
        "revision": 1,
        "scroll": scroll
    })
}

fn sample_snapshot(focused_pane: Option<&str>, panes: Vec<Value>, layouts: Vec<Value>) -> Value {
    json!({
        "snapshot": {
            "agents": [],
            "focused_pane_id": focused_pane,
            "focused_tab_id": "t1",
            "focused_workspace_id": "w1",
            "layouts": layouts,
            "panes": panes,
            "protocol": 22,
            "tabs": [{
                "tab_id": "t1",
                "workspace_id": "w1",
                "label": "main",
                "number": 1,
                "pane_count": 1,
                "focused": true,
                "agent_status": "idle"
            }],
            "version": "0.9.5",
            "workspaces": [{
                "workspace_id": "w1",
                "label": "default",
                "active_tab_id": "t1",
                "focused": true,
                "agent_status": "idle"
            }]
        }
    })
}

#[derive(Default)]
struct RecordingHandlers {
    started: usize,
    events: Vec<EventFrame>,
    errors: Vec<HerdrError>,
    closed: usize,
}

impl SubscribeHandlers for RecordingHandlers {
    fn on_event(&mut self, frame: EventFrame) {
        self.events.push(frame);
    }
    fn on_started(&mut self) {
        self.started += 1;
    }
    fn on_error(&mut self, err: HerdrError) {
        self.errors.push(err);
    }
    fn on_close(&mut self) {
        self.closed += 1;
    }
}

// ============================================================================
// 1:1 Ports of work/ovis/server/herdr/client.test.ts (11 original test blocks)
// ============================================================================

/// Original test: ping > "reaches the live herdr server and reports its protocol"
#[test]
fn ping_reaches_the_live_herdr_server_and_reports_its_protocol() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "version": "0.9.5",
        "protocol": 22
    })));
    let mut client = HerdrClient::with_env(transport, EnvMap::new(), Platform::Linux);
    let result = client.ping(Some("/tmp/herdr.sock"), None).unwrap();
    assert!(!result.version.is_empty());
    assert_eq!(result.version, "0.9.5");
    assert!(result.protocol > 0);
    assert_eq!(result.protocol, 22);
    assert_eq!(result.terminal_attach, Some(true));
    assert_eq!(result.terminal_mirror, None);
    assert_eq!(result.runtime, None);
}

/// Original test: sessionSnapshot > "returns the live workspace/tab/pane tree"
#[test]
fn session_snapshot_returns_the_live_workspace_tab_pane_tree() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("w1:p1"),
        vec![sample_pane("w1:p1", "t1", "w1", None)],
        vec![],
    )));
    let mut client = HerdrClient::new(transport);
    let snapshot = client
        .session_snapshot(Some("/tmp/herdr.sock"), None)
        .unwrap();
    assert!(!snapshot.workspaces.is_empty());
    assert!(!snapshot.panes.is_empty());
    for ws in &snapshot.workspaces {
        assert!(!ws.workspace_id.is_empty());
        assert_eq!(ws.label, "default");
    }
    for pane in &snapshot.panes {
        assert!(!pane.pane_id.is_empty());
        assert!(!pane.workspace_id.is_empty());
    }
}

/// Original test: sessionSnapshot > "issues a fresh connection per call, so sequential calls both succeed"
#[test]
fn session_snapshot_issues_a_fresh_connection_per_call_so_sequential_calls_both_succeed() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("w1:p1"),
        vec![sample_pane("w1:p1", "t1", "w1", None)],
        vec![],
    )));
    transport.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("w1:p1"),
        vec![sample_pane("w1:p1", "t1", "w1", None)],
        vec![],
    )));
    let mut client = HerdrClient::new(transport.clone());
    let first = client
        .session_snapshot(Some("/tmp/herdr.sock"), None)
        .unwrap();
    let second = client
        .session_snapshot(Some("/tmp/herdr.sock"), None)
        .unwrap();
    assert_eq!(first.workspaces.len(), second.workspaces.len());
    assert_eq!(transport.connected_addresses().len(), 2);
    assert_eq!(transport.closed_connections(), 2);
}

/// Original test: paneRead > "polls recent text without sending scroll events into an idle alternate-screen TUI"
#[test]
fn pane_read_polls_recent_text_without_sending_scroll_events_into_an_idle_alternate_screen_tui() {
    let transport = MockHerdrTransport::new();
    let ansi_payload = "\x1b[31mA saved answer on the desktop.\x1b[0m\r\n\x1b]8;;https://example.invalid\x07A saved link\x1b]8;;\x07\r\n\r\n› ";
    transport.set_default_responder(move |id, req| {
        let params = req.get("params").unwrap();
        let source = params.get("source").and_then(Value::as_str).unwrap();
        let format = params.get("format").and_then(Value::as_str).unwrap();
        let pane_id = params.get("pane_id").and_then(Value::as_str).unwrap();
        let reply = json!({
            "id": id,
            "result": {
                "read": {
                    "pane_id": pane_id,
                    "source": source,
                    "format": format,
                    "text": ansi_payload,
                    "revision": 7,
                    "tab_id": "t1",
                    "workspace_id": "w1",
                    "truncated": false
                }
            }
        });
        vec![ReadOutcome::Data(format!("{reply}\n").into_bytes())]
    });

    let mut client = HerdrClient::new(transport.clone());
    for source in ["recent", "recent_unwrapped"] {
        for _ in 0..2 {
            let read = client
                .pane_read(
                    &PaneReadOptions {
                        pane_id: "w1:p1".to_owned(),
                        source: Some(source.to_owned()),
                        format: None,
                        lines: Some(400),
                        strip_ansi: None,
                        timeout_ms: None,
                    },
                    Some("/tmp/herdr.sock"),
                )
                .unwrap();
            assert!(read.text.contains("A saved answer on the desktop."));
            assert!(read.text.contains("A saved link"));
            assert!(!read.text.contains('\x1b'));
            assert_eq!(read.format, "text");
            assert_eq!(read.source, source);
        }

        let raw = client
            .pane_read(
                &PaneReadOptions {
                    pane_id: "w1:p1".to_owned(),
                    source: Some(source.to_owned()),
                    format: None,
                    lines: Some(400),
                    strip_ansi: Some(false),
                    timeout_ms: None,
                },
                Some("/tmp/herdr.sock"),
            )
            .unwrap();
        assert!(raw.text.contains("A saved answer on the desktop."));
        assert!(raw.text.contains('\x1b'));
        assert_eq!(raw.format, "text");
    }

    // Verify all passive recent text reads sent format="ansi" over the wire.
    for req in transport.recorded_requests() {
        let params = req.json.as_ref().unwrap().get("params").unwrap();
        assert_eq!(params.get("format").and_then(Value::as_str), Some("ansi"));
        assert_eq!(params.get("lines").and_then(Value::as_u64), Some(400));
    }

    let styled = client
        .pane_read(
            &PaneReadOptions {
                pane_id: "w1:p1".to_owned(),
                source: Some("recent".to_owned()),
                format: Some("ansi".to_owned()),
                lines: Some(400),
                strip_ansi: None,
                timeout_ms: None,
            },
            Some("/tmp/herdr.sock"),
        )
        .unwrap();
    assert!(styled.text.contains('\x1b'));
    assert_eq!(styled.format, "ansi");
}

/// Original test: paneRead > "returns terminal text for a live pane and echoes its id"
#[test]
fn pane_read_returns_terminal_text_for_a_live_pane_and_echoes_its_id() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "read": {
            "pane_id": "w1:p1",
            "source": "visible",
            "format": "text",
            "text": "hello world",
            "revision": 1,
            "tab_id": "t1",
            "workspace_id": "w1",
            "truncated": false
        }
    })));
    let mut client = HerdrClient::new(transport);
    let read = client
        .pane_read(&PaneReadOptions::new("w1:p1"), Some("/tmp/herdr.sock"))
        .unwrap();
    assert_eq!(read.pane_id, "w1:p1");
    assert_eq!(read.text, "hello world");
}

/// Original test: paneRead > "keeps escape sequences when reading ansi"
#[test]
fn pane_read_keeps_escape_sequences_when_reading_ansi() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "read": {
            "pane_id": "w1:p1",
            "source": "visible",
            "format": "ansi",
            "text": "\x1b[32mok\x1b[0m",
            "revision": 2,
            "tab_id": "t1",
            "workspace_id": "w1",
            "truncated": false
        }
    })));
    let mut client = HerdrClient::new(transport.clone());
    let read = client
        .pane_read(
            &PaneReadOptions {
                pane_id: "w1:p1".to_owned(),
                source: Some("visible".to_owned()),
                format: Some("ansi".to_owned()),
                lines: None,
                strip_ansi: None,
                timeout_ms: None,
            },
            Some("/tmp/herdr.sock"),
        )
        .unwrap();
    assert_eq!(read.format, "ansi");
    assert!(read.text.contains('\x1b'));
    let params = transport.recorded_requests()[0]
        .json
        .as_ref()
        .unwrap()
        .get("params")
        .unwrap()
        .clone();
    assert_eq!(params.get("strip_ansi"), Some(&json!(false)));
}

/// Original test: paneRead > "rejects an unknown pane with a coded HerdrError"
#[test]
fn pane_read_rejects_an_unknown_pane_with_a_coded_herdr_error() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_error(
        "pane_not_found",
        "pane w9999:p9999 not found",
    ));
    let mut client = HerdrClient::new(transport);
    let err = client
        .pane_read(
            &PaneReadOptions::new("w9999:p9999"),
            Some("/tmp/herdr.sock"),
        )
        .unwrap_err();
    assert!(!err.code.is_empty());
    assert_ne!(err.code, "timeout");
    assert_eq!(err.code, "pane_not_found");
    assert!(err.from_reply);
    assert!(err.failed_call);
}

/// Original test: subscribeEvents > "opens a streaming connection and closes cleanly"
#[test]
fn subscribe_events_opens_a_streaming_connection_and_closes_cleanly() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::responder(|id, _req| {
        let ack = json!({ "id": id, "result": { "type": "subscription_started" } });
        let evt = json!({ "event": "pane.updated", "data": { "pane_id": "w1:p1" } });
        vec![
            ReadOutcome::Data(format!("{ack}\n").into_bytes()),
            ReadOutcome::Data(format!("{evt}\n").into_bytes()),
        ]
    }));
    let mut client = HerdrClient::new(transport);
    let mut handlers = RecordingHandlers::default();
    let mut sub = client.subscribe_events(
        &[
            HerdrSubscription::for_pane("pane.updated", "w1:p1"),
            HerdrSubscription::new("workspace.focused"),
        ],
        &mut handlers,
        Some("/tmp/herdr.sock"),
    );
    assert!(sub.pump_once(100, &mut handlers));
    assert_eq!(handlers.started, 1);
    assert!(sub.is_started());
    assert!(sub.pump_once(100, &mut handlers));
    assert_eq!(handlers.events.len(), 1);
    assert_eq!(handlers.events[0].event.as_deref(), Some("pane.updated"));
    sub.close();
    assert!(sub.is_closed());
    sub.close(); // idempotent
    assert!(handlers.errors.is_empty());
}

/// Original test: subscribeEvents > "reports a connect that fails as closed, so a subscriber retrying on close retries"
#[test]
fn subscribe_events_reports_a_connect_that_fails_as_closed_so_a_subscriber_retrying_on_close_retries()
 {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::ConnectError(
        ConnectError::with_errno("ENOENT: no such file", "ENOENT"),
    ));
    let mut client = HerdrClient::new(transport);
    let mut handlers = RecordingHandlers::default();
    let sub = client.subscribe_events(
        &[HerdrSubscription::new("workspace.focused")],
        &mut handlers,
        Some("/nonexistent/ovis-test.sock"),
    );
    assert!(sub.is_closed());
    assert_eq!(handlers.errors.len(), 1);
    assert_eq!(handlers.errors[0].code, "connect_failed");
    assert_eq!(handlers.closed, 1);
}

/// Original test: a failed herdr call > "is marked as a failed call when herdr gives <case>, and as a reply's only for herdr's own error"
#[test]
fn failed_herdr_call_marks_failed_call_and_from_reply_across_all_five_cases() {
    let cases: Vec<(&str, MockConnectionScript, &str, bool)> = vec![
        (
            "no herdr listening",
            MockConnectionScript::ConnectError(ConnectError::with_errno(
                "ECONNREFUSED",
                "ECONNREFUSED",
            )),
            "connect_failed",
            false,
        ),
        (
            "garbage",
            MockConnectionScript::raw_reads(vec![ReadOutcome::Data(b"not json\n".to_vec())]),
            "bad_frame",
            false,
        ),
        (
            "an error of herdr's own",
            MockConnectionScript::json_error("boom", "herdr's own words"),
            "boom",
            true,
        ),
        (
            "the connection closed before an answer",
            MockConnectionScript::raw_reads(vec![ReadOutcome::Closed]),
            "closed",
            false,
        ),
        (
            "no answer within the timeout",
            MockConnectionScript::raw_reads(vec![ReadOutcome::Timeout]),
            "timeout",
            false,
        ),
    ];

    for (label, script, expected_code, expected_from_reply) in cases {
        let transport = MockHerdrTransport::new();
        transport.push_script(script);
        let mut client = HerdrClient::new(transport);
        let err = client
            .herdr_rpc("ping", json!({}), Some("/tmp/herdr.sock"), Some(50))
            .unwrap_err();
        assert_eq!(err.code, expected_code, "case: {label}");
        assert!(err.failed_call, "case: {label}");
        assert_eq!(err.from_reply, expected_from_reply, "case: {label}");
    }
}

/// Original test: a failed herdr call > "is not a refusal the bridge words itself"
#[test]
fn failed_herdr_call_is_not_a_refusal_the_bridge_words_itself() {
    let refusal = HerdrError::new("read_only", "this device can only watch");
    assert!(!refusal.failed_call);
    assert!(!refusal.from_reply);
    assert_eq!(refusal.outcome, None);
    assert_eq!(
        refusal.to_enumerable_json(),
        json!({ "code": "read_only", "name": "HerdrError" })
    );
}

/// Original test: a failed herdr call > "carries the outcome the bridge knows as no field of its own"
#[test]
fn failed_herdr_call_carries_the_outcome_the_bridge_knows_as_no_field_of_its_own() {
    let told = HerdrError::with_flags(
        "pane_not_moved",
        "the client's words",
        false,
        true,
        Some("the bridge's outcome".to_owned()),
    );
    let plain = HerdrError::new("pane_not_moved", "the client's words");
    assert_eq!(told.outcome.as_deref(), Some("the bridge's outcome"));
    assert_eq!(told.to_enumerable_json(), plain.to_enumerable_json());
}

// ============================================================================
// Additional thorough offline unit tests (test_session + client.rs)
// ============================================================================

#[test]
fn test_session_live_sessions_refused_matrix() {
    let mut env = EnvMap::new();
    assert!(!live_sessions_refused(&env));

    env.insert("HERDR_TEST_SESSION".to_owned(), "".to_owned());
    assert!(!live_sessions_refused(&env));

    env.insert("HERDR_TEST_SESSION".to_owned(), "qa".to_owned());
    assert!(live_sessions_refused(&env));

    env.insert("OVIS_ALLOW_LIVE_HERDR".to_owned(), "0".to_owned());
    assert!(live_sessions_refused(&env));

    env.insert("OVIS_ALLOW_LIVE_HERDR".to_owned(), "1".to_owned());
    assert!(!live_sessions_refused(&env));

    env.remove("OVIS_ALLOW_LIVE_HERDR");
    env.insert("HERDR_TEST_LIVE".to_owned(), "1".to_owned());
    assert!(!live_sessions_refused(&env));

    env.insert("HERDR_TEST_LIVE".to_owned(), "true".to_owned());
    assert!(live_sessions_refused(&env));
}

#[test]
fn test_session_same_socket_unix_and_windows() {
    assert_eq!(
        same_socket_with_cwd("herdr.sock", Platform::Linux, "/tmp/work"),
        "/tmp/work/herdr.sock"
    );
    assert_eq!(
        same_socket_with_cwd("/a/b/../c/herdr.sock", Platform::Linux, "/"),
        "/a/c/herdr.sock"
    );
    // Windows strips \\.\pipe\ case-insensitively, normalizes .., lowercases
    assert_eq!(
        same_socket_with_cwd(
            r"\\.\PIPE\C:\Users\Alice\..\Bob\Herdr.Sock",
            Platform::Win32,
            "/"
        ),
        r"c:\users\bob\herdr.sock"
    );
    assert_eq!(same_socket(r"\\.\pipe\MyPipe", Platform::Win32), "mypipe");
}

#[test]
fn test_session_same_socket_resolves_symlink_parent_on_unix() {
    let base = std::env::temp_dir().join(format!("ovis-client-same-sock-{}", std::process::id()));
    let real_dir = base.join("real");
    let link_dir = base.join("link");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&real_dir).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    #[cfg(unix)]
    {
        let a = same_socket_with_cwd(
            &real_dir.join("herdr.sock").to_string_lossy(),
            Platform::Linux,
            "/",
        );
        let b = same_socket_with_cwd(
            &link_dir.join("herdr.sock").to_string_lossy(),
            Platform::Linux,
            "/",
        );
        assert_eq!(a, b);
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn socket_path_and_timeout_and_limits() {
    let mut env = EnvMap::new();
    assert_eq!(default_timeout_ms(&env), DEFAULT_TIMEOUT_MS);
    env.insert("OVIS_HC_MACHINE".to_owned(), "1".to_owned());
    assert_eq!(default_timeout_ms(&env), HC_MACHINE_DEFAULT_TIMEOUT_MS);

    assert_eq!(reply_line_limit("pane.read"), LARGE_REPLY_BYTES);
    assert_eq!(reply_line_limit("pane.selection.read"), LARGE_REPLY_BYTES);
    assert_eq!(reply_line_limit("session.snapshot"), LARGE_REPLY_BYTES);
    assert_eq!(reply_line_limit("ping"), LINE_BYTES);
    assert_eq!(reply_line_limit("pane.get"), LINE_BYTES);

    let mut env2 = EnvMap::new();
    env2.insert("HOME".to_owned(), "/home/alice".to_owned());
    assert_eq!(
        herdr_socket_path(&env2, Platform::Linux),
        "/home/alice/.config/herdr/herdr.sock"
    );
    env2.insert(
        "APPDATA".to_owned(),
        r"C:\Users\Alice\AppData\Roaming".to_owned(),
    );
    assert_eq!(
        herdr_socket_path(&env2, Platform::Win32),
        r"C:\Users\Alice\AppData\Roaming\herdr\herdr.sock"
    );
    env2.insert("HERDR_SOCKET".to_owned(), "/custom/herdr.sock".to_owned());
    assert_eq!(
        herdr_socket_path(&env2, Platform::Linux),
        "/custom/herdr.sock"
    );
    assert_eq!(
        herdr_socket_path(&env2, Platform::Win32),
        "/custom/herdr.sock"
    );
}

#[test]
fn refuse_live_herdr_blocks_default_and_xdg_sockets() {
    let mut env = EnvMap::new();
    env.insert("HERDR_TEST_SESSION".to_owned(), "isolated".to_owned());
    env.insert("HOME".to_owned(), "/home/alice".to_owned());
    env.insert("XDG_CONFIG_HOME".to_owned(), "/xdg/alice".to_owned());

    let err = refuse_live_herdr(
        "/home/alice/.config/herdr/herdr.sock",
        &env,
        Some("/home/real"),
        Platform::Linux,
        "/",
    )
    .unwrap_err();
    assert_eq!(err.code, "live_herdr_refused");
    assert!(err.message.contains("HERDR_TEST_SESSION=isolated"));

    // os_homedir also refused
    assert!(
        refuse_live_herdr(
            "/home/real/.config/herdr/herdr.sock",
            &env,
            Some("/home/real"),
            Platform::Linux,
            "/"
        )
        .is_err()
    );

    // XDG_CONFIG_HOME refused
    assert!(
        refuse_live_herdr(
            "/xdg/alice/herdr/herdr.sock",
            &env,
            None,
            Platform::Linux,
            "/"
        )
        .is_err()
    );

    // OVIS_TEST_USER_XDG_CONFIG_HOME overrides XDG_CONFIG_HOME
    env.insert(
        "OVIS_TEST_USER_XDG_CONFIG_HOME".to_owned(),
        "/orig-xdg".to_owned(),
    );
    assert!(
        refuse_live_herdr(
            "/xdg/alice/herdr/herdr.sock",
            &env,
            None,
            Platform::Linux,
            "/"
        )
        .is_ok()
    );
    assert!(
        refuse_live_herdr(
            "/orig-xdg/herdr/herdr.sock",
            &env,
            None,
            Platform::Linux,
            "/"
        )
        .is_err()
    );

    // Non-default socket is allowed
    assert!(
        refuse_live_herdr(
            "/tmp/test-herdr/herdr.sock",
            &env,
            None,
            Platform::Linux,
            "/"
        )
        .is_ok()
    );
}

#[test]
fn socket_address_windows_pipe_and_socket_check() {
    let env = EnvMap::new();
    let addr = socket_address_with(
        r"C:\herdr\herdr.sock",
        &env,
        None,
        Platform::Win32,
        "/",
        None,
    )
    .unwrap();
    assert_eq!(addr, r"\\.\pipe\C:\herdr\herdr.sock");

    let already = socket_address_with(
        r"\\.\pipe\C:\herdr\herdr.sock",
        &env,
        None,
        Platform::Win32,
        "/",
        None,
    )
    .unwrap();
    assert_eq!(already, r"\\.\pipe\C:\herdr\herdr.sock");

    let redirected = socket_address_with(
        "/tmp/orig.sock",
        &env,
        None,
        Platform::Linux,
        "/",
        Some(&|_| "/tmp/dead.sock".to_owned()),
    )
    .unwrap();
    assert_eq!(redirected, "/tmp/dead.sock");
}

#[test]
fn terminal_attach_and_runtime_identity_cases() {
    assert!(terminal_attach_supported(None, Platform::Linux));
    assert!(!terminal_attach_supported(None, Platform::Win32));

    let caps_true = json!({ "direct_terminal_attach": true })
        .as_object()
        .cloned()
        .unwrap();
    let caps_false = json!({ "direct_terminal_attach": false })
        .as_object()
        .cloned()
        .unwrap();
    assert!(terminal_attach_supported(Some(&caps_true), Platform::Win32));
    assert!(!terminal_attach_supported(
        Some(&caps_false),
        Platform::Linux
    ));

    assert_eq!(runtime_identity(None), (None, None, None));
    let hc_caps = json!({
        "runtime": "herdr-core",
        "layout": { "rename": true, "split": false, "move": true, "arrange": "yes" },
        "restore_screen": true
    })
    .as_object()
    .cloned()
    .unwrap();
    let (rt, layout, restore) = runtime_identity(Some(&hc_caps));
    assert_eq!(rt.as_deref(), Some("herdr-core"));
    let layout = layout.unwrap();
    assert!(layout.rename);
    assert!(!layout.split);
    assert!(layout.move_);
    assert!(!layout.arrange);
    assert!(!layout.worktrees);
    assert_eq!(restore, Some(true));
}

#[test]
fn herdr_fault_and_fault_of_and_transport_codes() {
    for code in [
        "timeout",
        "connect_failed",
        "socket_error",
        "closed",
        "bad_frame",
        "server_unavailable",
    ] {
        assert_eq!(transport_failure_code(code), Some(code));
    }
    assert_eq!(transport_failure_code("pane_not_found"), None);
    assert_eq!(transport_failure_code("cancelled"), None);

    let view = |err: &HerdrError| FailureViewOutput {
        code: format!("mapped_{}", err.code),
        message: "friendly".to_owned(),
    };

    let refusal = HerdrError::new("read_only", "watch only");
    assert_eq!(
        herdr_fault(&refusal, Some(&view)),
        FailureViewOutput {
            code: "read_only".to_owned(),
            message: "watch only".to_owned()
        }
    );

    let failed = HerdrError::with_flags("timeout", "raw timeout", false, true, None);
    assert_eq!(
        herdr_fault(&failed, Some(&view)),
        FailureViewOutput {
            code: "mapped_timeout".to_owned(),
            message: "friendly".to_owned()
        }
    );
    assert_eq!(
        herdr_fault(&failed, None),
        FailureViewOutput {
            code: "timeout".to_owned(),
            message: "raw timeout".to_owned()
        }
    );

    assert_eq!(
        fault_of(Err("raw boom"), "internal", Some(&view)),
        FailureViewOutput {
            code: "internal".to_owned(),
            message: "friendly".to_owned()
        }
    );
    assert_eq!(
        fault_of(Err("raw boom"), "internal", None),
        FailureViewOutput {
            code: "internal".to_owned(),
            message: "raw boom".to_owned()
        }
    );
}

#[test]
fn read_reply_validates_all_envelope_cases() {
    assert_eq!(read_reply(&json!(42), "id1"), Err("not an object"));
    assert_eq!(read_reply(&json!([]), "id1"), Err("not an object"));
    assert_eq!(
        read_reply(&json!({ "id": "other", "result": 1 }), "id1"),
        Err("reply to another request")
    );
    assert_eq!(
        read_reply(
            &json!({ "id": "id1", "result": 1, "error": { "code": "x", "message": "y" } }),
            "id1"
        ),
        Err("both result and error")
    );
    assert_eq!(
        read_reply(&json!({ "id": "id1" }), "id1"),
        Err("neither result nor error")
    );
    assert_eq!(
        read_reply(&json!({ "id": "id1", "error": "nope" }), "id1"),
        Err("malformed error")
    );
    assert_eq!(
        read_reply(
            &json!({ "id": "id1", "error": { "code": 1, "message": "x" } }),
            "id1"
        ),
        Err("malformed error")
    );
    assert_eq!(
        read_reply(&json!({ "id": "id1", "result": null }), "id1"),
        Ok(Reply::Result {
            result: Value::Null
        })
    );

    // Older herdr error IDs (0.9.0 / 0.9.1)
    assert!(is_older_herdr_error_id(Some(&json!("")), "req-1"));
    assert!(is_older_herdr_error_id(
        Some(&json!("req-1:sub:0:probe")),
        "req-1"
    ));
    assert!(!is_older_herdr_error_id(
        Some(&json!("req-2:sub:0:probe")),
        "req-1"
    ));
    assert!(!is_older_herdr_error_id(None, "req-1"));

    assert!(
        read_reply(
            &json!({ "id": "", "error": { "code": "bad", "message": "old" } }),
            "req-1"
        )
        .is_ok()
    );
    assert!(
        read_reply(
            &json!({ "id": "req-1:sub:1:probe", "error": { "code": "bad", "message": "old" } }),
            "req-1"
        )
        .is_ok()
    );
    // Older ID is NOT accepted for a result frame
    assert_eq!(
        read_reply(&json!({ "id": "", "result": {} }), "req-1"),
        Err("reply to another request")
    );
}

#[test]
fn herdr_rpc_partial_writes_guards_and_confirm() {
    // 1. Guard false before first byte -> cancelled, nothing written
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({ "ok": true })));
    let mut client = HerdrClient::new(transport.clone());
    let mut deny = || false;
    let err = client
        .herdr_rpc_guarded(
            "ping",
            json!({}),
            Some("/tmp/herdr.sock"),
            None,
            Some(&mut deny),
            None,
        )
        .unwrap_err();
    assert_eq!(err.code, "cancelled");
    assert!(err.failed_call);
    assert!(transport.recorded_requests().is_empty());

    // 2. Confirm false before first byte -> cancelled
    let transport2 = MockHerdrTransport::new();
    transport2.push_script(MockConnectionScript::json_result(json!({ "ok": true })));
    let mut client2 = HerdrClient::new(transport2);
    let mut confirm_no = || false;
    let err2 = client2
        .herdr_rpc_guarded(
            "ping",
            json!({}),
            Some("/tmp/herdr.sock"),
            None,
            None,
            Some(&mut confirm_no),
        )
        .unwrap_err();
    assert_eq!(err2.code, "cancelled");

    // 3. Guard turns false mid-request on partial write -> socket_error ("cut short")
    let transport3 = MockHerdrTransport::new();
    transport3.push_script(MockConnectionScript::Socket {
        max_write_chunk: Some(5),
        write_overrides: VecDeque::new(),
        reads: VecDeque::new(),
        responder: None,
    });
    let mut client3 = HerdrClient::new(transport3);
    let mut calls = 0usize;
    let mut guard_mid = || {
        calls += 1;
        calls == 1
    };
    let err3 = client3
        .herdr_rpc_guarded(
            "ping",
            json!({}),
            Some("/tmp/herdr.sock"),
            None,
            Some(&mut guard_mid),
            None,
        )
        .unwrap_err();
    assert_eq!(err3.code, "socket_error");
    assert!(err3.message.contains("cut short"));

    // 4. WriteOutcome::Closed and WriteOutcome::Error
    let transport4 = MockHerdrTransport::new();
    transport4.push_script(MockConnectionScript::Socket {
        max_write_chunk: None,
        write_overrides: VecDeque::from([WriteOutcome::Closed]),
        reads: VecDeque::new(),
        responder: None,
    });
    transport4.push_script(MockConnectionScript::Socket {
        max_write_chunk: None,
        write_overrides: VecDeque::from([WriteOutcome::Error("broken".to_owned())]),
        reads: VecDeque::new(),
        responder: None,
    });
    let mut client4 = HerdrClient::new(transport4);
    assert_eq!(
        client4
            .herdr_rpc("ping", json!({}), Some("/tmp/herdr.sock"), None)
            .unwrap_err()
            .code,
        "closed"
    );
    assert_eq!(
        client4
            .herdr_rpc("ping", json!({}), Some("/tmp/herdr.sock"), None)
            .unwrap_err()
            .code,
        "socket_error"
    );
}

#[test]
fn herdr_rpc_counting_and_diagnostics() {
    let mut env = EnvMap::new();
    assert!(!herdr_rpc_count_requested(&env));
    env.insert("HERDR_RPC_COUNT".to_owned(), "1".to_owned());
    assert!(herdr_rpc_count_requested(&env));

    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({ "ok": true })));
    transport.push_script(MockConnectionScript::raw_reads(vec![ReadOutcome::Timeout]));
    let mut client = HerdrClient::with_env(transport, env, Platform::Linux);
    let _ = client
        .herdr_rpc("ping", json!({}), Some("/tmp/h.sock"), None)
        .unwrap();
    let _ = client.herdr_rpc("ping", json!({}), Some("/tmp/h.sock"), Some(10));
    assert_eq!(client.herdr_rpc_counts().get("ping"), Some(&2));
    assert_eq!(
        client.diagnostic_events(),
        &[
            ("recovered".to_owned(), "ping".to_owned()),
            ("failed:timeout".to_owned(), "ping".to_owned()),
        ]
    );

    client.herdr_rpc_counting_for_tests(false);
    assert!(client.herdr_rpc_counts().is_empty());
    client.herdr_rpc_counting_for_tests(true);
    assert!(client.herdr_rpc_counts().is_empty());
}

#[test]
fn herdr_may_listen_and_accepts_connection() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::ConnectError(
        ConnectError::with_errno("refused", "ECONNREFUSED"),
    ));
    transport.push_script(MockConnectionScript::ConnectError(
        ConnectError::with_errno("missing", "ENOENT"),
    ));
    transport.push_script(MockConnectionScript::ConnectError(
        ConnectError::with_errno("denied", "EACCES"),
    ));
    transport.push_script(MockConnectionScript::raw_reads(vec![]));
    // For accepts_connection:
    transport.push_script(MockConnectionScript::raw_reads(vec![]));
    transport.push_script(MockConnectionScript::ConnectError(
        ConnectError::with_errno("denied", "EACCES"),
    ));

    let client = HerdrClient::new(transport);
    assert!(!client.herdr_may_listen(Some("/tmp/h.sock")).unwrap());
    assert!(!client.herdr_may_listen(Some("/tmp/h.sock")).unwrap());
    assert!(client.herdr_may_listen(Some("/tmp/h.sock")).unwrap());
    assert!(client.herdr_may_listen(Some("/tmp/h.sock")).unwrap());

    assert!(client.herdr_accepts_connection("/tmp/h.sock"));
    assert!(!client.herdr_accepts_connection("/tmp/h.sock"));
}

#[test]
fn strip_vt_control_characters_matches_node_util() {
    assert_eq!(
        strip_vt_control_characters("plain\ttext\r\n"),
        "plain\ttext\r\n"
    );
    assert_eq!(strip_vt_control_characters("\x1b[31mRed\x1b[0m"), "Red");
    assert_eq!(
        strip_vt_control_characters("\x1b]8;;https://example.invalid\x07A saved link\x1b]8;;\x07"),
        "A saved link"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b[?1049h\x1b[?1000h\x1b[2J\x1b[HPrompt"),
        "Prompt"
    );
    assert_eq!(
        strip_vt_control_characters("\u{009b}32mC1CSI\u{009b}0m"),
        "C1CSI"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b[38;2;255;0;128mtruecolor\x1b[m"),
        "truecolor"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b7save\x1b8restore"),
        "aveestore"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b]0;Window Title\x1b\\Hello"),
        ";Window Title\x1b\\Hello"
    );
}

#[test]
fn pane_find_forward_jump_and_scroll_and_backward_and_stale() {
    let scroll = PaneScrollInfo {
        max_offset_from_bottom: 100,
        offset_from_bottom: 20,
        viewport_rows: 24,
    };
    assert_eq!(viewport_top(Some(&scroll)), Some(80));
    assert_eq!(viewport_top(None), None);

    // 1. Forward find with jump=true (default)
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", Some(json!({
            "max_offset_from_bottom": 100, "offset_from_bottom": 20, "viewport_rows": 24
        })))
    })));
    transport.push_script(MockConnectionScript::json_result(json!({
        "cursor": { "row": 80, "col": 79 }, "content_revision": 5
    })));
    transport.push_script(MockConnectionScript::json_result(json!({
        "matches": [{ "start": { "row": 90, "col": 4 }, "end": { "row": 90, "col": 9 } }],
        "total": 3,
        "current": 0,
        "current_global": 1,
        "content_revision": 5
    })));
    // post-search pane_scroll_info
    transport.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", Some(json!({
            "max_offset_from_bottom": 100, "offset_from_bottom": 20, "viewport_rows": 24
        })))
    })));
    // pre-scroll copy_motion
    transport.push_script(MockConnectionScript::json_result(json!({
        "cursor": { "row": 90, "col": 79 }, "content_revision": 5
    })));
    // pane_scroll
    transport.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", Some(json!({
            "max_offset_from_bottom": 100, "offset_from_bottom": 10, "viewport_rows": 24
        })))
    })));
    // post-scroll copy_motion
    transport.push_script(MockConnectionScript::json_result(json!({
        "cursor": { "row": 90, "col": 79 }, "content_revision": 5
    })));

    let mut client = HerdrClient::new(transport.clone());
    let resp = client
        .pane_find(
            &PaneFindRequest {
                pane_id: "p1".to_owned(),
                query: "hello".to_owned(),
                direction: "forward".to_owned(),
                jump: None,
                previous: None,
                content_revision: None,
            },
            Some("/tmp/h.sock"),
        )
        .unwrap();
    assert_eq!(resp.total, 3);
    assert_eq!(resp.current, Some(2)); // 0-based 1 -> 1-based 2
    assert_eq!(resp.match_.as_ref().unwrap().start.row, 90);
    assert_eq!(resp.scroll.as_ref().unwrap().offset_from_bottom, 10);

    // Verify pane.scroll requested offset_from_bottom = max(0, 100 - 90) = 10
    let scroll_req = transport
        .recorded_requests()
        .into_iter()
        .find(|r| {
            r.json
                .as_ref()
                .and_then(|v| v.get("method"))
                .and_then(Value::as_str)
                == Some("pane.scroll")
        })
        .unwrap();
    assert_eq!(
        scroll_req.json.unwrap()["params"]["offset_from_bottom"],
        json!(10)
    );
}

#[test]
fn pane_find_stale_content_on_previous_and_no_jump_viewport_drift() {
    // 1. Stale content when previous is supplied and content_revision mismatches
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", None)
    })));
    transport.push_script(MockConnectionScript::json_result(json!({
        "cursor": { "row": 0, "col": 10 }, "content_revision": 9
    })));
    let mut client = HerdrClient::new(transport);
    let err = client
        .pane_find(
            &PaneFindRequest {
                pane_id: "p1".to_owned(),
                query: "x".to_owned(),
                direction: "forward".to_owned(),
                jump: Some(true),
                previous: Some(PaneFindMatch {
                    start: PaneTextPoint { row: 0, col: 1 },
                    end: PaneTextPoint { row: 0, col: 2 },
                }),
                content_revision: Some(8),
            },
            Some("/tmp/h.sock"),
        )
        .unwrap_err();
    assert_eq!(err.code, "stale_content");

    // 2. No-jump viewport drift triggers stale_content
    let transport2 = MockHerdrTransport::new();
    transport2.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", Some(json!({
            "max_offset_from_bottom": 50, "offset_from_bottom": 10, "viewport_rows": 24
        })))
    })));
    transport2.push_script(MockConnectionScript::json_result(json!({
        "cursor": { "row": 40, "col": 80 }, "content_revision": 3
    })));
    transport2.push_script(MockConnectionScript::json_result(json!({
        "matches": [], "total": 0, "current": null, "current_global": null, "content_revision": 3
    })));
    // Viewport moved while searching!
    transport2.push_script(MockConnectionScript::json_result(json!({
        "pane": sample_pane("p1", "t1", "w1", Some(json!({
            "max_offset_from_bottom": 50, "offset_from_bottom": 12, "viewport_rows": 24
        })))
    })));
    let mut client2 = HerdrClient::new(transport2);
    let err2 = client2
        .pane_find(
            &PaneFindRequest {
                pane_id: "p1".to_owned(),
                query: "x".to_owned(),
                direction: "backward".to_owned(),
                jump: Some(false),
                previous: None,
                content_revision: None,
            },
            Some("/tmp/h.sock"),
        )
        .unwrap_err();
    assert_eq!(err2.code, "stale_content");
}

#[test]
fn pane_swap_with_restores_focus_and_ignores_restore_failure() {
    let transport = MockHerdrTransport::new();
    // Initial snapshot: p2 is focused
    transport.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    // Swap succeeds
    transport.push_script(MockConnectionScript::json_result(json!({
        "swap": {
            "changed": true,
            "reason": null,
            "focused_pane_id": "p1",
            "target_pane_id": "p2",
            "layout": {
                "area": { "x": 0, "y": 0, "width": 80, "height": 24 },
                "focused_pane_id": "p1",
                "panes": [],
                "splits": [],
                "tab_id": "t1",
                "workspace_id": "w1",
                "zoomed": false
            }
        }
    })));
    // Post-swap snapshot: focus moved to p1
    transport.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p1"),
        vec![],
        vec![],
    )));
    // pane.focus fails, but pane_swap_with swallows the restore error!
    transport.push_script(MockConnectionScript::json_error("boom", "focus failed"));

    let mut client = HerdrClient::new(transport.clone());
    let res = client
        .pane_swap_with("p1", "p2", Some("/tmp/h.sock"))
        .unwrap();
    assert!(res.changed);
    assert_eq!(res.target_pane_id.as_deref(), Some("p2"));
    assert_eq!(transport.recorded_requests().len(), 4);
    assert_eq!(
        transport.recorded_requests()[3].json.as_ref().unwrap()["method"],
        json!("pane.focus")
    );
    assert_eq!(
        transport.recorded_requests()[3].json.as_ref().unwrap()["params"]["pane_id"],
        json!("p2")
    );
}

#[test]
fn pane_move_beside_validation_and_same_tab_passing_focus_lifecycle() {
    let layout = json!({
        "area": { "x": 0, "y": 0, "width": 100, "height": 40 },
        "focused_pane_id": "p1",
        "panes": [
            { "pane_id": "p1", "focused": true, "rect": { "x": 0, "y": 0, "width": 50, "height": 40 } },
            { "pane_id": "p2", "focused": false, "rect": { "x": 50, "y": 0, "width": 50, "height": 40 } }
        ],
        "splits": [],
        "tab_id": "t1",
        "workspace_id": "w1",
        "zoomed": false
    });
    let snap = sample_snapshot(
        Some("p1"),
        vec![
            sample_pane("p1", "t1", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![layout],
    );

    // 1. Missing pane -> pane_not_found
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(snap.clone()));
    let mut client = HerdrClient::new(transport);
    let err = client
        .pane_move_beside("p99", "p2", "right", Some("/tmp/h.sock"))
        .unwrap_err();
    assert_eq!(err.code, "pane_not_found");
    assert!(err.message.contains("p99"));

    // 2. Same pane -> changed: false, reason: same_pane
    let transport2 = MockHerdrTransport::new();
    transport2.push_script(MockConnectionScript::json_result(snap.clone()));
    let mut client2 = HerdrClient::new(transport2);
    let res = client2
        .pane_move_beside("p1", "p1", "right", Some("/tmp/h.sock"))
        .unwrap();
    assert!(!res.changed);
    assert_eq!(res.reason.as_deref(), Some("same_pane"));

    // 3. Same-tab fallback with focused pane p1 moving right of p2:
    //    sets passing focus hold -> restores focus to p1 -> hold stays for PASSING_FOCUS_MS
    let transport3 = MockHerdrTransport::new();
    transport3.push_script(MockConnectionScript::json_result(snap));
    // Direct move returns same_tab
    transport3.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "same_tab", "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    // Move to new_tab succeeds, source_layout focused p2
    transport3.push_script(MockConnectionScript::json_result(json!({
        "move_result": {
            "changed": true,
            "pane": sample_pane("p1", "t_tmp", "w1", None),
            "source_layout": { "focused_pane_id": "p2" }
        }
    })));
    // Move back into t1 succeeds
    transport3.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    // restore_focus_if checks snapshot (currently focused on p2 == left) -> calls pane.focus(p1)
    transport3.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    transport3.push_script(MockConnectionScript::json_result(json!({})));

    let mut client3 = HerdrClient::new(transport3);
    client3.set_now_ms(1_000);
    let res3 = client3
        .pane_move_beside("p1", "p2", "right", Some("/tmp/h.sock"))
        .unwrap();
    assert!(res3.changed);
    assert_eq!(res3.reason, None);
    // Sibling p2 is held as passing focus
    assert!(client3.focus_from_move("p2"));
    // Advance past PASSING_FOCUS_MS -> expired!
    client3.advance_time_ms(PASSING_FOCUS_MS);
    assert!(!client3.focus_from_move("p2"));
}

#[test]
fn pane_move_beside_strayed_recovery_and_zoomed_tab_and_left_swap_fallback() {
    // 1. Zoomed tab returns zoomed_tab without moving to new_tab
    let zoomed_layout = json!({
        "area": { "x": 0, "y": 0, "width": 100, "height": 40 },
        "focused_pane_id": "p1",
        "panes": [],
        "splits": [],
        "tab_id": "t1",
        "workspace_id": "w1",
        "zoomed": true
    });
    let t_zoom = MockHerdrTransport::new();
    t_zoom.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p1"),
        vec![
            sample_pane("p1", "t1", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![zoomed_layout],
    )));
    t_zoom.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "same_tab", "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    let mut c_zoom = HerdrClient::new(t_zoom);
    let r_zoom = c_zoom
        .pane_move_beside("p1", "p2", "right", Some("/tmp/h.sock"))
        .unwrap();
    assert!(!r_zoom.changed);
    assert_eq!(r_zoom.reason.as_deref(), Some("zoomed_tab"));

    // 2. Strayed pane returns back into its tab -> outcome says "back in its tab"
    let t_stray = MockHerdrTransport::new();
    t_stray.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t1", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    t_stray.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "same_tab", "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    t_stray.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t_tmp", "w1", None) }
    })));
    // Second move fails
    t_stray.push_script(MockConnectionScript::json_error(
        "move_denied",
        "cannot place here",
    ));
    // strayed snapshots: p1 is still in t_tmp, p2 is in t1
    t_stray.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t_tmp", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    // strayed moves p1 back beside p2 -> succeeds!
    t_stray.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    let mut c_stray = HerdrClient::new(t_stray);
    let err = c_stray
        .pane_move_beside("p1", "p2", "right", Some("/tmp/h.sock"))
        .unwrap_err();
    assert_eq!(err.code, "move_denied");
    assert!(err.message.contains("went back into its tab"));
    assert_eq!(
        err.outcome.as_deref(),
        Some("The pane was not moved and is back in its tab")
    );

    // 3. Left move where pane.swap RPC errors, but layout rect confirms mine.x < theirs.x -> changed: true, reason: None!
    let t_left = MockHerdrTransport::new();
    t_left.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t0", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    t_left.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    // pre-swap snapshot
    t_left.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    // swap RPC errors
    t_left.push_script(MockConnectionScript::raw_reads(vec![ReadOutcome::Closed]));
    // post-swap fallback snapshot shows p1 at x=0 < p2 at x=50
    t_left.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![json!({
            "area": { "x": 0, "y": 0, "width": 100, "height": 40 },
            "focused_pane_id": "p2",
            "panes": [
                { "pane_id": "p1", "focused": false, "rect": { "x": 0, "y": 0, "width": 50, "height": 40 } },
                { "pane_id": "p2", "focused": true, "rect": { "x": 50, "y": 0, "width": 50, "height": 40 } }
            ],
            "splits": [],
            "tab_id": "t1",
            "workspace_id": "w1",
            "zoomed": false
        })],
    )));
    // restore_focus_if snapshot
    t_left.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    let mut c_left = HerdrClient::new(t_left);
    let r_left = c_left
        .pane_move_beside("p1", "p2", "left", Some("/tmp/h.sock"))
        .unwrap();
    assert!(r_left.changed);
    assert_eq!(r_left.reason, None);
}

#[test]
fn subscribe_events_protocol_error_branches() {
    // 1. Unexpected acknowledgement before started -> bad_frame + on_close
    let t1 = MockHerdrTransport::new();
    t1.push_script(MockConnectionScript::responder(|id, _| {
        vec![ReadOutcome::Data(
            format!("{}\n", json!({ "id": id, "result": { "type": "wrong" } })).into_bytes(),
        )]
    }));
    let mut c1 = HerdrClient::new(t1);
    let mut h1 = RecordingHandlers::default();
    let mut s1 = c1.subscribe_events(&[], &mut h1, Some("/tmp/h.sock"));
    s1.run_to_end(100, &mut h1);
    assert_eq!(h1.errors.len(), 1);
    assert_eq!(h1.errors[0].code, "bad_frame");
    assert!(h1.errors[0].message.contains("unexpected acknowledgement"));
    assert_eq!(h1.closed, 1);

    // 2. Malformed event after started (non-object data) -> bad_frame + on_close
    let t2 = MockHerdrTransport::new();
    t2.push_script(MockConnectionScript::responder(|id, _| {
        vec![
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "id": id, "result": { "type": "subscription_started" } })
                )
                .into_bytes(),
            ),
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "event": "pane.updated", "data": "not-obj" })
                )
                .into_bytes(),
            ),
        ]
    }));
    let mut c2 = HerdrClient::new(t2);
    let mut h2 = RecordingHandlers::default();
    let mut s2 = c2.subscribe_events(&[], &mut h2, Some("/tmp/h.sock"));
    s2.run_to_end(100, &mut h2);
    assert_eq!(h2.started, 1);
    assert_eq!(h2.errors[0].code, "bad_frame");
    assert!(h2.errors[0].message.contains("malformed event"));
    assert_eq!(h2.closed, 1);

    // 3. Error reply from herdr before started -> from_reply = true, remains open until close
    let t3 = MockHerdrTransport::new();
    t3.push_script(MockConnectionScript::responder(|id, _| {
        vec![
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "id": id, "error": { "code": "denied", "message": "nope" } })
                )
                .into_bytes(),
            ),
            ReadOutcome::Closed,
        ]
    }));
    let mut c3 = HerdrClient::new(t3);
    let mut h3 = RecordingHandlers::default();
    let mut s3 = c3.subscribe_events(&[], &mut h3, Some("/tmp/h.sock"));
    s3.run_to_end(100, &mut h3);
    assert_eq!(h3.errors.len(), 1);
    assert_eq!(h3.errors[0].code, "denied");
    assert!(h3.errors[0].from_reply);
    assert_eq!(h3.closed, 1);

    // 4a. Socket error closes subscription immediately (Carbon 004 #3)
    let t4 = MockHerdrTransport::new();
    t4.push_script(MockConnectionScript::raw_reads(vec![
        ReadOutcome::Error("transient".to_owned()),
        ReadOutcome::Data(b"{bad json\n".to_vec()),
    ]));
    let mut c4 = HerdrClient::new(t4);
    let mut h4 = RecordingHandlers::default();
    let mut s4 = c4.subscribe_events(&[], &mut h4, Some("/tmp/h.sock"));
    s4.run_to_end(100, &mut h4);
    assert_eq!(h4.errors.len(), 1);
    assert_eq!(h4.errors[0].code, "socket_error");
    assert_eq!(h4.closed, 1);

    // 4b. Unparseable JSON closes subscription with bad_frame
    let t5 = MockHerdrTransport::new();
    t5.push_script(MockConnectionScript::raw_reads(vec![
        ReadOutcome::Data(b"{bad json\n".to_vec()),
    ]));
    let mut c5 = HerdrClient::new(t5);
    let mut h5 = RecordingHandlers::default();
    let mut s5 = c5.subscribe_events(&[], &mut h5, Some("/tmp/h.sock"));
    s5.run_to_end(100, &mut h5);
    assert_eq!(h5.errors.len(), 1);
    assert_eq!(h5.errors[0].code, "bad_frame");
    assert_eq!(h5.closed, 1);
}

#[test]
fn all_workspace_tab_pane_plugin_worktree_and_agent_wrappers_encode_expected_rpc() {
    let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let seen_clone = Arc::clone(&seen);
    let transport = MockHerdrTransport::new();
    transport.set_default_responder(move |id, req| {
        let method = req["method"].as_str().unwrap().to_owned();
        let params = req["params"].clone();
        seen_clone.lock().unwrap().push((method.clone(), params));
        let result = match method.as_str() {
            "server.agent_manifests" => json!({ "manifests": [{ "agent": "codex", "source": "builtin", "source_kind": "builtin" }] }),
            "plugin.list" => json!({ "plugins": [{ "plugin_id": "p1", "name": "Plug", "version": "1.0", "enabled": true }] }),
            "plugin.action.list" => json!({ "actions": [{ "plugin_id": "p1", "action_id": "a1", "title": "Run", "command": ["echo"] }] }),
            "plugin.action.invoke" => json!({ "log": { "log_id": "l1", "plugin_id": "p1", "status": "running" } }),
            "plugin.log.list" => json!({ "logs": [{ "log_id": "l1", "plugin_id": "p1", "status": "succeeded" }] }),
            "integration.list" => json!({ "integrations": [{ "agent": "codex", "installed": true }] }),
            "workspace.create" => json!({ "type": "workspace_created", "workspace": { "workspace_id": "w1" }, "tab": { "tab_id": "t1", "workspace_id": "w1" }, "root_pane": sample_pane("p1", "t1", "w1", None) }),
            "tab.create" => json!({ "type": "tab_created", "tab": { "tab_id": "t2", "workspace_id": "w1" }, "root_pane": sample_pane("p2", "t2", "w1", None) }),
            "tab.move" => json!({ "type": "tab_list", "tabs": [] }),
            "pane.move" => json!({ "move_result": { "pane": sample_pane("p2", "t2", "w2", None), "closed_tab_id": "t1" } }),
            "agent.rename" | "agent.get" => json!({ "type": "agent_info", "agent": { "pane_id": "p1", "tab_id": "t1", "workspace_id": "w1", "name": "bot" } }),
            "worktree.remove" | "worktree.remove_checked" => json!({ "type": "worktree_removed", "workspace_id": "w1", "path": "/repo/wt", "forced": true }),
            "worktree.create" | "worktree.create_checked" | "worktree.open" => json!({
                "type": "worktree_created",
                "workspace": { "workspace_id": "w2" },
                "tab": { "tab_id": "t2", "workspace_id": "w2" },
                "root_pane": sample_pane("p2", "t2", "w2", None),
                "worktree": { "path": "/repo/wt", "branch": "feat", "label": "feat", "is_linked_worktree": true, "is_bare": false, "is_detached": false, "is_prunable": false, "open_workspace_id": "w2" }
            }),
            "worktree.list" => json!({
                "source": { "repo_key": "k", "repo_name": "r", "repo_root": "/repo", "source_checkout_path": "/repo", "source_workspace_id": "w1" },
                "worktrees": []
            }),
            "pane.selection.read" => json!({ "text": "selected" }),
            "pane.process_info" => json!({ "process_info": { "pane_id": "p1", "shell_pid": 123, "foreground_processes": [] } }),
            "pane.split" => json!({ "pane": sample_pane("p3", "t1", "w1", None) }),
            "pane.zoom" => json!({ "zoom": { "changed": true, "zoomed": true, "focused_pane_id": "p1", "layout": { "area": { "x": 0, "y": 0, "width": 80, "height": 24 }, "focused_pane_id": "p1", "panes": [], "splits": [], "tab_id": "t1", "workspace_id": "w1", "zoomed": true } } }),
            "pane.swap" => json!({ "swap": { "changed": true, "focused_pane_id": "p1", "target_pane_id": "p2", "layout": { "area": { "x": 0, "y": 0, "width": 80, "height": 24 }, "focused_pane_id": "p1", "panes": [], "splits": [], "tab_id": "t1", "workspace_id": "w1", "zoomed": false } } }),
            "pane.resize" => json!({ "resize": { "changed": true, "focused_pane_id": "p1", "layout": { "area": { "x": 0, "y": 0, "width": 80, "height": 24 }, "focused_pane_id": "p1", "panes": [], "splits": [], "tab_id": "t1", "workspace_id": "w1", "zoomed": false } } }),
            _ => json!({}),
        };
        vec![ReadOutcome::Data(
            format!("{}\n", json!({ "id": id, "result": result })).into_bytes(),
        )]
    });

    let mut c = HerdrClient::new(transport);
    c.set_now_ms(42_000);
    let sock = Some("/tmp/h.sock");

    assert_eq!(c.agent_manifests(sock).unwrap().len(), 1);
    assert_eq!(c.plugin_list(sock).unwrap().len(), 1);
    assert_eq!(c.plugin_action_list(sock).unwrap().len(), 1);
    let ctx = PluginInvocationContext {
        workspace_id: Some("w1".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        c.plugin_action_invoke("p1", "a1", Some(&ctx), sock)
            .unwrap()
            .status,
        "running"
    );
    assert_eq!(c.plugin_log_list("p1", 10, sock, None).unwrap().len(), 1);
    assert_eq!(c.integration_list(sock, None).unwrap().len(), 1);

    let mut env_map = BTreeMap::new();
    env_map.insert("FOO".to_owned(), "bar".to_owned());
    assert_eq!(
        c.workspace_create(
            &WorkspaceCreateOptions {
                cwd: Some("/tmp".to_owned()),
                label: Some("ws".to_owned()),
                env: Some(env_map),
                move_: Some("mv1".to_owned()),
            },
            sock
        )
        .unwrap()
        .workspace
        .workspace_id,
        "w1"
    );
    assert_eq!(
        c.tab_create(
            &TabCreateOptions {
                workspace_id: "w1".to_owned(),
                cwd: None,
                label: Some("tab".to_owned()),
                env: None,
                move_: None,
            },
            sock
        )
        .unwrap()
        .tab
        .tab_id,
        "t2"
    );
    c.tab_rename("t1", "renamed", sock).unwrap();
    assert_eq!(c.tab_move("t1", 1, sock).unwrap().kind, "tab_list");
    assert_eq!(
        c.pane_move_to_new_tab("p1", "w2", Some("new"), sock)
            .unwrap()
            .closed_tab_id
            .as_deref(),
        Some("t1")
    );
    c.tab_close("t1", sock).unwrap();
    c.agent_start(
        &AgentStartOptions {
            name: "a".to_owned(),
            kind: "codex".to_owned(),
            pane_id: "p1".to_owned(),
            args: Some(vec!["--fast".to_owned()]),
            timeout_ms: Some(5000),
            program: Some("/bin/launcher".to_owned()),
            agent_program: Some("/bin/codex".to_owned()),
            tool_door: Some(ToolDoor {
                socket: "/tmp/tool.sock".to_owned(),
                token_file: "/tmp/tool.tok".to_owned(),
            }),
            browser_door: Some(BrowserDoor {
                url: "http://127.0.0.1:9999".to_owned(),
                token_file: "/tmp/browser.tok".to_owned(),
            }),
        },
        sock,
    )
    .unwrap();
    c.pane_rename("p1", Some("pane1"), sock).unwrap();
    assert_eq!(
        c.agent_rename("p1", Some("bot"), sock)
            .unwrap()
            .name
            .as_deref(),
        Some("bot")
    );
    c.workspace_rename("w1", "ws1", sock).unwrap();
    c.workspace_move("w1", 0, sock).unwrap();
    c.workspace_close("w1", sock, true).unwrap();
    c.worktree_remove("w1", true, sock, None).unwrap();
    c.worktree_remove(
        "w1",
        false,
        sock,
        Some(&WorktreeRemoveExpected {
            expected_checkout: Some("/repo/wt".to_owned()),
            expected_git_id: Some("abc".to_owned()),
            expected_core: Some("core1".to_owned()),
            expected_repo: Some("repo1".to_owned()),
        }),
    )
    .unwrap();
    c.worktree_create(
        &WorktreeCreateOptions {
            workspace_id: "w1".to_owned(),
            branch: "feat".to_owned(),
            base: Some("main".to_owned()),
            label: None,
            path: None,
            expected: Some(WorktreeExpectation {
                expected_core: "c1".to_owned(),
                expected_repo: "r1".to_owned(),
            }),
        },
        sock,
    )
    .unwrap();
    assert_eq!(c.worktree_list("w1", sock).unwrap().source.repo_name, "r");
    c.worktree_open(
        &WorktreeOpenOptions {
            workspace_id: "w1".to_owned(),
            path: Some("/repo/wt".to_owned()),
            branch: None,
            label: None,
        },
        sock,
    )
    .unwrap();
    assert_eq!(
        c.pane_selection_read(
            "p1",
            &PaneTextPoint { row: 0, col: 0 },
            &PaneTextPoint { row: 0, col: 5 },
            sock
        )
        .unwrap(),
        "selected"
    );
    let pi = c.pane_process_info("p1", sock).unwrap().unwrap();
    assert_eq!(pi.shell_pid, Some(123));
    assert_eq!(c.process_info_asked_at("p1"), Some(42_000));
    assert_eq!(c.agent_get("p1", sock).unwrap().pane_id, "p1");
    c.pane_send_text("p1", "ls", sock, None, None, true)
        .unwrap();
    c.agent_prompt("p1", "hi", sock, None).unwrap();
    c.pane_send_keys("p1", &["enter".to_owned()], sock, None, None, true)
        .unwrap();
    c.pane_close("p1", sock).unwrap();
    c.pane_focus("p1", sock).unwrap();
    assert_eq!(
        c.pane_split_for_move("p1", "right", Some("/tmp"), "mv", "/tmp/h.sock")
            .unwrap()
            .pane_id,
        "p3"
    );
    assert_eq!(
        c.pane_split("p1", "down", true, sock).unwrap().pane_id,
        "p3"
    );
    assert!(c.pane_zoom("p1", "toggle", sock).unwrap().zoomed);
    assert_eq!(
        c.pane_swap("p1", "right", sock)
            .unwrap()
            .target_pane_id
            .as_deref(),
        Some("p2")
    );
    c.layout_set_split_ratio("t1", &[false, true], 0.5, sock)
        .unwrap();
    assert!(
        c.pane_resize("p1", "left", Some(0.1), sock)
            .unwrap()
            .changed
    );
    c.pane_clear("p1", sock).unwrap();

    // Spot-check key method routing decisions
    let calls = seen.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "worktree.remove" && p["force"] == json!(true))
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "worktree.remove_checked" && p["expected_core"] == json!("core1"))
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "worktree.create_checked" && p["expected_repo"] == json!("r1"))
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "pane.send_text" && p["automatic"] == json!(true))
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "pane.send_keys" && p["automatic"] == json!(true))
    );
    assert!(calls.iter().any(|(m, p)| m == "agent.start"
        && p["ovis_agent_socket"] == json!("/tmp/tool.sock")
        && p["ovis_browser_url"] == json!("http://127.0.0.1:9999")));
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "workspace.close" && p["close_group"] == json!(true))
    );
}

#[cfg(unix)]
#[test]
fn unix_transport_local_socket_roundtrip_and_errors() {
    use ovis_herdr_client::UnixHerdrTransport;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let dir = std::env::temp_dir().join(format!("ovis-unix-client-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("herdr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let req: Value = serde_json::from_str(&line).unwrap();
            let id = req["id"].as_str().unwrap();
            let resp = json!({ "id": id, "result": { "version": "0.9.5", "protocol": 22 } });
            let _ = stream.write_all(format!("{resp}\n").as_bytes());
        }
    });

    let mut client = HerdrClient::new(UnixHerdrTransport);
    let sock_str = sock_path.to_string_lossy().into_owned();
    let id = client.ping(Some(&sock_str), Some(2000)).unwrap();
    assert_eq!(id.version, "0.9.5");
    assert_eq!(id.protocol, 22);
    let _ = handle.join();

    // Missing socket -> connect_failed + herdr_may_listen == false
    let missing = dir.join("missing.sock").to_string_lossy().into_owned();
    assert!(!client.herdr_may_listen(Some(&missing)).unwrap());
    let err = client.ping(Some(&missing), Some(200)).unwrap_err();
    assert_eq!(err.code, "connect_failed");
    assert!(err.failed_call);
    assert!(!err.from_reply);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ping_win32_mirror_and_herdr_core_capabilities() {
    let transport = MockHerdrTransport::new();
    transport.push_script(MockConnectionScript::json_result(json!({
        "version": "0.1.24",
        "protocol": 22,
        "capabilities": {
            "runtime": "herdr-core",
            "layout": { "rename": true, "split": true, "move": false, "arrange": true, "worktrees": true },
            "restore_screen": true
        }
    })));
    let mut client = HerdrClient::with_env(transport, EnvMap::new(), Platform::Win32);
    let id = client.ping(Some(r"\\.\pipe\test"), None).unwrap();
    assert_eq!(id.terminal_attach, Some(false));
    assert_eq!(id.terminal_mirror, Some(true));
    assert_eq!(id.runtime.as_deref(), Some("herdr-core"));
    assert_eq!(id.restore_screen, Some(true));
    let layout = id.layout.unwrap();
    assert!(layout.rename && layout.split && !layout.move_ && layout.arrange && layout.worktrees);
}

#[test]
fn herdr_rpc_oversize_and_read_error_and_chunked_utf8() {
    // 1. ReadOutcome::Error -> socket_error
    let t1 = MockHerdrTransport::new();
    t1.push_script(MockConnectionScript::raw_reads(vec![ReadOutcome::Error(
        "ECONNRESET".to_owned(),
    )]));
    let mut c1 = HerdrClient::new(t1);
    let e1 = c1
        .herdr_rpc("ping", json!({}), Some("/tmp/h.sock"), None)
        .unwrap_err();
    assert_eq!(e1.code, "socket_error");
    assert_eq!(e1.message, "ECONNRESET");

    // 2. Chunked UTF-8 reply split across multiple reads
    let t2 = MockHerdrTransport::new();
    t2.push_script(MockConnectionScript::responder(|id, _| {
        let full =
            format!("{}\n", json!({ "id": id, "result": { "msg": "héllo🚀" } })).into_bytes();
        let mid = full.len() / 2;
        vec![
            ReadOutcome::Data(full[..mid].to_vec()),
            ReadOutcome::Data(full[mid..].to_vec()),
        ]
    }));
    let mut c2 = HerdrClient::new(t2);
    let v = c2
        .herdr_rpc("ping", json!({}), Some("/tmp/h.sock"), None)
        .unwrap();
    assert_eq!(v["msg"], json!("héllo🚀"));

    // 3. Oversize reply (> LINE_BYTES) -> bad_frame mentioning limit
    let t3 = MockHerdrTransport::new();
    t3.push_script(MockConnectionScript::raw_reads(vec![ReadOutcome::Data(
        vec![b'a'; LINE_BYTES + 1],
    )]));
    let mut c3 = HerdrClient::new(t3);
    let e3 = c3
        .herdr_rpc("ping", json!({}), Some("/tmp/h.sock"), None)
        .unwrap_err();
    assert_eq!(e3.code, "bad_frame");
    assert!(e3.message.contains("byte line limit"));
}

#[test]
fn pane_move_beside_strayed_waits_and_may_wait_and_up_swap_fallback() {
    // 1. Strayed pane cannot return and final snapshot succeeds -> "waits in a tab of its own"
    let t1 = MockHerdrTransport::new();
    t1.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t1", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    t1.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "same_tab", "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    t1.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t_tmp", "w1", None) }
    })));
    // Move back into target tab returns changed: false
    t1.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "blocked", "pane": sample_pane("p1", "t_tmp", "w1", None) }
    })));
    // strayed: first snapshot shows p1 in t_tmp, p2 in t1
    t1.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t_tmp", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    // strayed retry beside p2 fails
    t1.push_script(MockConnectionScript::json_error("nope", "still blocked"));
    // strayed re-read snapshot succeeds, p1 still in t_tmp
    t1.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t_tmp", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));

    let mut c1 = HerdrClient::new(t1);
    let e1 = c1
        .pane_move_beside("p1", "p2", "right", Some("/tmp/h.sock"))
        .unwrap_err();
    assert_eq!(e1.code, "pane_not_moved");
    assert!(e1.message.contains("waits in a tab of its own"));
    assert_eq!(
        e1.outcome.as_deref(),
        Some("The pane was not moved and is in a tab of its own")
    );

    // 2. Strayed pane where snapshot fails -> "may wait in a tab of its own"
    let t2 = MockHerdrTransport::new();
    t2.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t1", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    t2.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": false, "reason": "same_tab", "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    t2.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t_tmp", "w1", None) }
    })));
    t2.push_script(MockConnectionScript::json_error("lost", "connection lost"));
    t2.push_script(MockConnectionScript::raw_reads(vec![ReadOutcome::Closed]));
    let mut c2 = HerdrClient::new(t2);
    let e2 = c2
        .pane_move_beside("p1", "p2", "right", Some("/tmp/h.sock"))
        .unwrap_err();
    assert!(e2.message.contains("may wait in a tab of its own"));
    assert_eq!(
        e2.outcome.as_deref(),
        Some("The pane was not moved and may be in a tab of its own")
    );

    // 3. Up move where swap returns changed: false with reason: null -> returns { changed: true, reason: "unchanged" }
    let t3 = MockHerdrTransport::new();
    t3.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![
            sample_pane("p1", "t0", "w1", None),
            sample_pane("p2", "t1", "w1", None),
        ],
        vec![],
    )));
    t3.push_script(MockConnectionScript::json_result(json!({
        "move_result": { "changed": true, "pane": sample_pane("p1", "t1", "w1", None) }
    })));
    t3.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    t3.push_script(MockConnectionScript::json_result(json!({
        "swap": { "changed": false, "reason": null }
    })));
    t3.push_script(MockConnectionScript::json_result(sample_snapshot(
        Some("p2"),
        vec![],
        vec![],
    )));
    let mut c3 = HerdrClient::new(t3);
    let r3 = c3
        .pane_move_beside("p1", "p2", "up", Some("/tmp/h.sock"))
        .unwrap();
    assert!(r3.changed);
    assert_eq!(r3.reason.as_deref(), Some("unchanged"));
}

#[test]
fn subscribe_events_event_with_extra_error_null_and_post_start_error_frame() {
    let t = MockHerdrTransport::new();
    t.push_script(MockConnectionScript::responder(|id, _| {
        vec![
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "id": id, "result": { "type": "subscription_started" } })
                )
                .into_bytes(),
            ),
            // Event carrying extra `error: null` MUST still be dispatched as an event!
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "event": "pane.updated", "data": { "x": 1 }, "error": null })
                )
                .into_bytes(),
            ),
            // Post-started error reply without `event` dispatches on_error(from_reply=true)
            ReadOutcome::Data(
                format!(
                    "{}\n",
                    json!({ "id": id, "error": { "code": "lagged", "message": "slow" } })
                )
                .into_bytes(),
            ),
            ReadOutcome::Closed,
        ]
    }));
    let mut c = HerdrClient::new(t);
    let mut h = RecordingHandlers::default();
    let mut sub = c.subscribe_events(&[], &mut h, Some("/tmp/h.sock"));
    sub.run_to_end(100, &mut h);
    assert_eq!(h.started, 1);
    assert_eq!(h.events.len(), 1);
    assert_eq!(h.events[0].event.as_deref(), Some("pane.updated"));
    assert_eq!(h.errors.len(), 1);
    assert_eq!(h.errors[0].code, "lagged");
    assert!(h.errors[0].from_reply);
    assert_eq!(h.closed, 1);
}

#[test]
fn pane_process_info_returns_none_when_null_or_absent() {
    let t = MockHerdrTransport::new();
    t.push_script(MockConnectionScript::json_result(
        json!({ "process_info": null }),
    ));
    t.push_script(MockConnectionScript::json_result(json!({})));
    let mut c = HerdrClient::new(t);
    assert!(
        c.pane_process_info("p1", Some("/tmp/h.sock"))
            .unwrap()
            .is_none()
    );
    assert!(
        c.pane_process_info("p1", Some("/tmp/h.sock"))
            .unwrap()
            .is_none()
    );
    assert_eq!(c.process_info_asked_at("p1"), None);
}
