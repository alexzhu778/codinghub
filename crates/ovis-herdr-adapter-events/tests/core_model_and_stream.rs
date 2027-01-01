//! Self-contained unit & integration tests for `event_stream` and `core_model`.

use indexmap::IndexMap;
use ovis_herdr_adapter_events::{
    open_event_stream, CoreChange, CoreHost, CoreModel, CoreModelCallbacks, EventStream,
    EventStreamOpenResult, EventStreamSignal, HcError, HcEvent, HcEventStreamClient,
    MissedSnapshot, NoopCoreModelCallbacks, EVENT_LINE_BYTES, HOLDER_LOST,
};
use ovis_herdr_layout::types::{CoreStatusTime, HcStatus};
use serde_json::{json, Map, Value};

#[derive(Default)]
struct RecordingCallbacks {
    first_turns: std::collections::HashMap<String, u64>,
    observed: Vec<(String, u64, Option<String>)>,
    noted: Vec<(String, Option<String>, Vec<String>)>,
}

impl CoreModelCallbacks for RecordingCallbacks {
    fn first_turn(&mut self, address: &str, turn: u64) -> u64 {
        *self.first_turns.entry(address.to_owned()).or_insert(turn)
    }

    fn observe_seen(&mut self, address: &str, turn: u64, labels: &IndexMap<String, String>) {
        self.observed
            .push((address.to_owned(), turn, labels.get("herdr.seen").cloned()));
    }

    fn note_session(
        &mut self,
        address: &str,
        status: Option<&HcStatus>,
        records: Option<&Value>,
        _labels: Option<&IndexMap<String, String>>,
    ) {
        let mut keys: Vec<String> = records
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        self.noted
            .push((address.to_owned(), status.and_then(|s| s.app.clone()), keys));
    }
}

fn hc_event(event_type: &str, terminal: Option<&str>, data: Option<Value>) -> HcEvent {
    HcEvent {
        event_type: event_type.to_owned(),
        terminal: terminal.map(ToOwned::to_owned),
        machine: None,
        data: data.and_then(|v| v.as_object().cloned()),
    }
}

#[test]
fn event_stream_decodes_split_utf8_and_multiple_frames() {
    let mut stream = EventStream::new();
    let line1 = "{\"method\":\"event\",\"params\":{\"seq\":1,\"type\":\"status\",\"terminal\":\"t1\",\"data\":{\"status\":{\"app\":\"codex\",\"state\":\"blocked\",\"msg\":\"允许执行✓\"}}}}\n";
    let line2 = "{\"method\":\"heartbeat\"}\n{\"method\":\"missed\",\"params\":{\"seq\":9,\"terminals\":[{\"address\":\"t1\"}]}}\n";
    let combined = format!("{line1}{line2}");
    let bytes = combined.as_bytes();

    // Split right in the middle of the multi-byte UTF-8 sequence for "允许执行✓".
    let split_at = line1.find('允').unwrap() + 1;
    let first = stream.feed(&bytes[..split_at]);
    assert!(first.is_empty());
    assert!(stream.held_bytes() > 0);

    let rest = stream.feed(&bytes[split_at..]);
    assert_eq!(rest.len(), 5);
    assert_eq!(rest[0], EventStreamSignal::Heard);
    match &rest[1] {
        EventStreamSignal::Event { event, seq } => {
            assert_eq!(*seq, Some(1));
            assert_eq!(event.event_type, "status");
            assert_eq!(event.terminal.as_deref(), Some("t1"));
            let msg = event
                .data
                .as_ref()
                .and_then(|d| d.get("status"))
                .and_then(|s| s.get("msg"))
                .and_then(Value::as_str);
            assert_eq!(msg, Some("允许执行✓"));
        }
        other => panic!("expected Event, got {other:?}"),
    }
    assert_eq!(rest[2], EventStreamSignal::Heard);
    assert_eq!(rest[3], EventStreamSignal::Heard);
    assert_eq!(
        rest[4],
        EventStreamSignal::Resync {
            missed: Some(MissedSnapshot {
                seq: 9,
                terminals: vec![json!({"address": "t1"})],
            }),
        }
    );
}

#[test]
fn event_stream_resyncs_on_invalid_json_missed_without_snapshot_and_close() {
    let mut stream = EventStream::new();
    let signals =
        stream.feed(b"not-json\n{\"method\":\"missed\",\"params\":{\"seq\":\"bad\"}}\n42\n");
    assert_eq!(
        signals,
        vec![
            EventStreamSignal::Heard,
            EventStreamSignal::Resync { missed: None },
            EventStreamSignal::Heard,
            EventStreamSignal::Resync { missed: None },
            EventStreamSignal::Heard,
        ]
    );
    assert_eq!(
        stream.on_close(),
        EventStreamSignal::Resync { missed: None }
    );
}

#[test]
fn event_stream_enforces_line_limit_and_latches_failed() {
    let mut stream = EventStream::with_limit(16);
    assert_eq!(stream.limit(), 16);
    let s1 = stream.feed(b"1234567890");
    assert!(s1.is_empty());
    let s2 = stream.feed(b"1234567\n{\"method\":\"event\",\"params\":{\"type\":\"created\"}}\n");
    assert_eq!(s2, vec![EventStreamSignal::TooLong { bytes: 17 }]);
    assert!(stream.is_failed());
    // Subsequent valid lines are ignored after oversize latch.
    let s3 = stream.feed(b"{\"method\":\"event\",\"params\":{\"type\":\"created\"}}\n");
    assert!(s3.is_empty());
}

#[test]
fn open_event_stream_pairs_stream_with_open_result() {
    struct MockOpen;
    impl HcEventStreamClient for MockOpen {
        fn open_event_stream(&self) -> Result<EventStreamOpenResult, HcError> {
            Ok(EventStreamOpenResult {
                channel_id: 7,
                seq: Some(1),
                terminals: vec![json!({"address": "t1"})],
            })
        }
        fn close_event_stream(&self, _channel_id: u64) -> Result<(), HcError> {
            Ok(())
        }
    }

    let (stream, opened) = open_event_stream(&MockOpen).unwrap();
    assert_eq!(stream.limit(), EVENT_LINE_BYTES);
    assert_eq!(opened.channel_id, 7);
    assert_eq!(opened.terminals.len(), 1);
}

#[test]
fn core_model_buffers_early_events_and_filters_other_machine() {
    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = NoopCoreModelCallbacks::new();

    assert!(!model.is_seeded());
    // Other machine event before seed is dropped immediately, not buffered.
    let other_ev = HcEvent {
        event_type: "created".to_owned(),
        terminal: Some("remote/t9".to_owned()),
        machine: None,
        data: None,
    };
    assert!(model.event(other_ev, &mut cb).is_empty());
    assert_eq!(model.early_len(), 0);

    // Local event before seed is buffered.
    assert!(model
        .event(
            hc_event(
                "status",
                Some("t1"),
                Some(json!({"status": {"app": "claude-code", "state": "working"}})),
            ),
            &mut cb,
        )
        .is_empty());
    assert_eq!(model.early_len(), 1);

    // Seed ignores remote/t9, remembers t1, and replays early status event.
    let changes = model.seed(
        &[
            json!({"address": "remote/t9", "turn": 0}),
            json!({"address": "t1", "turn": 1}),
        ],
        &mut cb,
    );
    assert!(model.is_seeded());
    assert_eq!(model.known_len(), 1);
    assert_eq!(changes.len(), 1);
    assert!(matches!(
        &changes[0],
        CoreChange::Status { terminal, shown, agent, .. }
            if terminal == "t1" && shown == "working" && agent.as_deref() == Some("claude")
    ));
}

#[test]
fn core_model_defers_working_to_resting_until_turn_and_tracks_seen() {
    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = RecordingCallbacks::default();
    let _ = model.seed(
        &[json!({
            "address": "t1",
            "turn": 1,
            "status": {"app": "claude-code", "state": "working"},
            "labels": {"herdr.seen": "1"}
        })],
        &mut cb,
    );

    // working -> idle does not emit status yet; waits for `turn`.
    let c1 = model.event(
        hc_event(
            "status",
            Some("t1"),
            Some(json!({"status": {"app": "claude-code", "state": "idle"}})),
        ),
        &mut cb,
    );
    assert!(c1.is_empty());

    // `turn` advances to 2 (> seen 1) -> emits `done`.
    let c2 = model.event(
        hc_event("turn", Some("t1"), Some(json!({"turn": 2}))),
        &mut cb,
    );
    assert!(matches!(
        c2.as_slice(),
        [CoreChange::Status { terminal, shown, agent, .. }]
            if terminal == "t1" && shown == "done" && agent.as_deref() == Some("claude")
    ));

    // `labels` raises herdr.seen to 2 -> emits `idle` + `Layout`.
    let c3 = model.event(
        hc_event(
            "labels",
            Some("t1"),
            Some(json!({"labels": {"herdr.seen": "2"}})),
        ),
        &mut cb,
    );
    assert_eq!(c3.len(), 2);
    assert!(matches!(
        &c3[0],
        CoreChange::Status { terminal, shown, .. } if terminal == "t1" && shown == "idle"
    ));
    assert_eq!(c3[1], CoreChange::Layout);
    assert_eq!(
        cb.observed,
        vec![
            ("t1".to_owned(), 1, Some("1".to_owned())),
            ("t1".to_owned(), 2, Some("1".to_owned())),
            ("t1".to_owned(), 2, Some("2".to_owned())),
        ]
    );
}

#[test]
fn core_model_shown_facts_and_agy_plan_review() {
    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = NoopCoreModelCallbacks::new();
    let _ = model.seed(
        &[
            json!({
                "address": "t1",
                "turn": 1,
                "status": {"app": "codex", "state": "blocked", "kind": "permission", "msg": "Allow bash?"}
            }),
            json!({
                "address": "t2",
                "turn": 1,
                "status": {"app": "antigravity", "state": "working"},
                "labels": {"herdr.seen": "1"}
            }),
        ],
        &mut cb,
    );

    // Clearing seeded kind/msg emits Updated + Status.
    let c1 = model.event(
        hc_event(
            "status",
            Some("t1"),
            Some(json!({"status": {"app": "codex", "state": "working"}})),
        ),
        &mut cb,
    );
    assert_eq!(c1.len(), 2);
    assert_eq!(
        c1[0],
        CoreChange::Updated {
            terminal: Some("t1".to_owned())
        }
    );

    // agy plan review draws no facts and counts as resting ("done") -> deferred until turn.
    let c2 = model.event(
        hc_event(
            "status",
            Some("t2"),
            Some(json!({
                "status": {"app": "antigravity", "state": "blocked", "kind": "permission", "msg": "Approve plan"},
                "status_ms": 1000
            })),
        ),
        &mut cb,
    );
    assert!(c2.is_empty());

    let c3 = model.event(
        hc_event("turn", Some("t2"), Some(json!({"turn": 2}))),
        &mut cb,
    );
    assert!(matches!(
        c3.as_slice(),
        [CoreChange::Status { terminal, shown, agent, core_status_time: None, .. }]
            if terminal == "t2" && shown == "done" && agent.as_deref() == Some("agy")
    ));
}

#[test]
fn core_model_finished_removed_lost_restarted_and_doc() {
    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = NoopCoreModelCallbacks::new();
    let _ = model.seed(&[json!({"address": "t1", "turn": 0})], &mut cb);

    // exited -> Exited + Closed
    assert_eq!(
        model.event(
            hc_event("finished", Some("t1"), Some(json!({"reason": "exited"}))),
            &mut cb,
        ),
        vec![
            CoreChange::Exited {
                terminal: Some("t1".to_owned())
            },
            CoreChange::Closed {
                terminal: Some("t1".to_owned())
            },
        ]
    );

    // killed -> Closed only
    assert_eq!(
        model.event(
            hc_event("finished", Some("t1"), Some(json!({"reason": "killed"}))),
            &mut cb,
        ),
        vec![CoreChange::Closed {
            terminal: Some("t1".to_owned())
        }]
    );

    // holder_lost on finished -> Closed + HolderLost
    assert_eq!(
        model.event(
            hc_event("finished", Some("t1"), Some(json!({"reason": HOLDER_LOST}))),
            &mut cb,
        ),
        vec![
            CoreChange::Closed {
                terminal: Some("t1".to_owned())
            },
            CoreChange::HolderLost,
        ]
    );

    // lost with holder_lost -> Updated + HolderLost
    assert_eq!(
        model.event(
            hc_event("lost", Some("t1"), Some(json!({"reason": HOLDER_LOST}))),
            &mut cb,
        ),
        vec![
            CoreChange::Updated {
                terminal: Some("t1".to_owned())
            },
            CoreChange::HolderLost,
        ]
    );

    // restarted -> Updated
    assert_eq!(
        model.event(hc_event("restarted", Some("t1"), None), &mut cb),
        vec![CoreChange::Updated {
            terminal: Some("t1".to_owned())
        }]
    );

    // doc: herdr-app & ovis-layout trigger Layout; other docs are ignored.
    assert_eq!(
        model.event(
            hc_event("doc", None, Some(json!({"name": "herdr-app"}))),
            &mut cb,
        ),
        vec![CoreChange::Layout]
    );
    assert_eq!(
        model.event(
            hc_event("doc", None, Some(json!({"name": "ovis-layout"}))),
            &mut cb,
        ),
        vec![CoreChange::Layout]
    );
    assert!(model
        .event(
            hc_event("doc", None, Some(json!({"name": "other-doc"}))),
            &mut cb,
        )
        .is_empty());

    // removed clears known & reported.
    assert_eq!(
        model.event(hc_event("removed", Some("t1"), None), &mut cb),
        vec![CoreChange::Closed {
            terminal: Some("t1".to_owned())
        }]
    );
    assert_eq!(model.known_len(), 0);
}

#[test]
fn core_model_foreground_detects_supported_engine_changes_and_preserves_status_time() {
    let mut model = CoreModel::new(CoreHost::Linux);
    let mut cb = NoopCoreModelCallbacks::new();
    let _ = model.seed(
        &[json!({
            "address": "t1",
            "turn": 0,
            "cwd": "/work/app",
            "argv": ["bash"],
            "status": {"state": "working"},
            "status_ms": 5555,
            "foreground": {"pid": 11, "name": "claude", "argv": ["claude"]}
        })],
        &mut cb,
    );

    // Same agent with different pid -> no change.
    assert!(model
        .event(
            hc_event(
                "foreground",
                Some("t1"),
                Some(json!({"pid": 12, "name": "claude", "argv": ["claude"]})),
            ),
            &mut cb,
        )
        .is_empty());

    // Switch to plain bash -> agent becomes None, emits Updated + Status with preserved status_ms.
    let changes = model.event(
        hc_event(
            "foreground",
            Some("t1"),
            Some(json!({"pid": 13, "name": "bash", "argv": ["bash"]})),
        ),
        &mut cb,
    );
    assert_eq!(changes.len(), 2);
    assert_eq!(
        changes[0],
        CoreChange::Updated {
            terminal: Some("t1".to_owned())
        }
    );
    assert!(matches!(
        &changes[1],
        CoreChange::Status {
            terminal,
            shown,
            agent: None,
            core_status_time: Some(CoreStatusTime { state, status_ms: 5555 }),
            ..
        } if terminal == "t1" && shown == "working" && state == "working"
    ));

    // Switch to codex -> agent becomes Some("codex").
    let mut map = Map::new();
    map.insert("pid".to_owned(), json!(14));
    map.insert("name".to_owned(), json!("codex"));
    map.insert("argv".to_owned(), json!(["codex"]));
    let c2 = model.event(
        HcEvent {
            event_type: "foreground".to_owned(),
            terminal: Some("t1".to_owned()),
            machine: None,
            data: Some(map),
        },
        &mut cb,
    );
    assert_eq!(c2.len(), 2);
    assert!(matches!(
        &c2[1],
        CoreChange::Status { agent, .. } if agent.as_deref() == Some("codex")
    ));
}
