//! 1:1 port of Ovis `server/core/connections.test.ts` (34 original tests) + extra coverage.

use std::collections::HashMap;

use ovis_core_connections::clock::ManualClock;
use ovis_core_connections::compact_agents::expand_machine_event;
use ovis_core_connections::connections::{
    AdmissionCheck, AttachedPane, ClientId, ClientRole, ConnectionHooks, ConnectionInit,
    ConnectionManager, EndReason, Geometry, LARGE_REPLY_BYTES, OUTPUT_HARD_BYTES,
    OUTPUT_HIGH_BYTES, OUTPUT_JOIN_BYTES_PER_SECOND, OUTPUT_LOW_BYTES, OUTPUT_STALL_MS,
    OUTPUT_STALLED_CLOSE_CODE, SocketTransport, WS_READY_STATE_OPEN, crossing_ms, presence_of,
};
use ovis_core_connections::error::ConnectionError;
use serde_json::{Value, json};

const GRID: Geometry = Geometry { cols: 80, rows: 24 };

struct FakeSocket {
    ready_state: u16,
    buffered: usize,
    sent: Vec<String>,
    closed: Vec<String>,
    queue_on_send: bool,
    refuse_all: bool,
    refuse_machine_event: bool,
}

impl FakeSocket {
    fn new() -> Self {
        Self {
            ready_state: WS_READY_STATE_OPEN,
            buffered: 0,
            sent: Vec::new(),
            closed: Vec::new(),
            queue_on_send: false,
            refuse_all: false,
            refuse_machine_event: false,
        }
    }
}

impl SocketTransport for FakeSocket {
    fn ready_state(&self) -> u16 {
        self.ready_state
    }

    fn send(&mut self, data: &str) -> Result<i64, ConnectionError> {
        if self.refuse_all {
            return Ok(0);
        }
        if self.refuse_machine_event {
            let parsed: Value = serde_json::from_str(data).unwrap_or(Value::Null);
            self.sent.push(data.to_owned());
            if parsed.get("type").and_then(Value::as_str) == Some("machine-event") {
                return Ok(0);
            }
            return Ok(1);
        }
        self.sent.push(data.to_owned());
        if self.queue_on_send {
            self.buffered += data.len();
            Ok(-1)
        } else {
            Ok(data.len() as i64)
        }
    }

    fn buffered_amount(&self) -> usize {
        self.buffered
    }

    fn close(&mut self, code: Option<u16>, reason: Option<&str>) {
        self.closed.push(format!(
            "closed {} {}",
            code.map_or_else(|| "undefined".to_owned(), |c| c.to_string()),
            reason.unwrap_or("undefined")
        ));
    }
}

#[derive(Debug, Clone)]
struct StartedWatch {
    watch_id: u64,
    pane_id: String,
    cols: u32,
    killed: u32,
}

#[derive(Default)]
struct FakeHooks {
    log: Vec<String>,
    relayed: Vec<String>,
    started: Vec<StartedWatch>,
    next_watch_id: u64,
    next_watch_fails: bool,
    stopped_machine_events: usize,
}

impl ConnectionHooks for FakeHooks {
    fn start_watch(
        &mut self,
        _client_id: ClientId,
        pane_id: &str,
        geometry: Geometry,
    ) -> Result<u64, ConnectionError> {
        if self.next_watch_fails {
            self.next_watch_fails = false;
            return Err(ConnectionError::WatchSpawnFailed {
                pane_id: pane_id.to_owned(),
                reason: "no process could be started".to_owned(),
            });
        }
        self.next_watch_id += 1;
        let id = self.next_watch_id;
        self.started.push(StartedWatch {
            watch_id: id,
            pane_id: pane_id.to_owned(),
            cols: geometry.cols,
            killed: 0,
        });
        Ok(id)
    }

    fn kill_watch(&mut self, watch_id: u64) {
        if let Some(w) = self.started.iter_mut().find(|w| w.watch_id == watch_id) {
            w.killed += 1;
        }
    }

    fn on_pending_close(&mut self, _client_id: ClientId) {
        self.log.push("pending closed".to_owned());
    }

    fn on_detach_claimed(&mut self, _client_id: ClientId) {
        self.log.push("detach claimed".to_owned());
    }

    fn on_drop_claims(&mut self, _client_id: ClientId) {
        self.log.push("drop claims".to_owned());
    }

    fn on_relay_close(&mut self, _client_id: ClientId, _code: Option<u16>, _reason: Option<&str>) {
        self.relayed.push("relay closed".to_owned());
    }

    fn on_unwatch_device(&mut self, _client_id: ClientId) {
        self.log.push("unwatch device".to_owned());
    }

    fn on_unwatch_gate(&mut self, _client_id: ClientId) {
        self.log.push("unwatch gate".to_owned());
    }

    fn on_unwatch_lock(&mut self, _client_id: ClientId) {
        self.log.push("unwatch lock".to_owned());
    }

    fn on_stop_machine_events(&mut self, _client_id: ClientId) {
        self.stopped_machine_events += 1;
    }
}

fn harness(
    init: ConnectionInit,
) -> (
    ConnectionManager<FakeSocket, FakeHooks>,
    ClientId,
    ManualClock,
) {
    let mut mgr = ConnectionManager::new(FakeHooks::default());
    let id = mgr.register(init, FakeSocket::new());
    (mgr, id, ManualClock::new(1_000))
}

fn sent_json(mgr: &ConnectionManager<FakeSocket, FakeHooks>, id: ClientId) -> Vec<Value> {
    mgr.transport(id)
        .unwrap()
        .sent
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

fn all_log(mgr: &ConnectionManager<FakeSocket, FakeHooks>, id: ClientId) -> Vec<String> {
    let mut out = mgr.hooks().log.clone();
    out.extend(mgr.transport(id).unwrap().closed.clone());
    out
}

// Original test 1: "offers blocking hook cards only to a connected driver watching that pane's Chat"
#[test]
fn test_01_offers_blocking_hook_cards_only_to_connected_driver_watching_chat() {
    let (mut mgr, id, _) = harness(ConnectionInit::default());
    mgr.data_mut(id)
        .unwrap()
        .attached
        .insert("p".to_owned(), AttachedPane::default());
    mgr.data_mut(id)
        .unwrap()
        .conversation_watches
        .insert("p".to_owned());
    mgr.data_mut(id)
        .unwrap()
        .prompt_watches
        .insert("p".to_owned());
    assert!(!mgr.chat_connected("p"));
    mgr.data_mut(id)
        .unwrap()
        .conversation_interests
        .insert("p".to_owned());
    assert!(!mgr.chat_connected("p"));
    mgr.data_mut(id).unwrap().attached.insert(
        "p".to_owned(),
        AttachedPane {
            keep_size: false,
            visible_cards: true,
            receipt_resume_id: None,
        },
    );
    assert!(mgr.chat_connected("p"));
    assert!(!mgr.chat_connected("other"));
    mgr.data_mut(id)
        .unwrap()
        .conversation_interests
        .shift_remove("p");
    assert!(!mgr.chat_connected("p"));
    mgr.data_mut(id)
        .unwrap()
        .conversation_interests
        .insert("p".to_owned());
    mgr.set_role(id, ClientRole::Observe).unwrap();
    assert!(!mgr.chat_connected("p"));
    mgr.set_role(id, ClientRole::Interact).unwrap();
    mgr.end(id, EndReason::Closed).unwrap();
    assert!(!mgr.chat_connected("p"));
}

// Original test 2: "a refusal fired between the upgrade and opening prevents admission"
#[test]
fn test_02_refusal_between_upgrade_and_opening_prevents_admission() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_until_lock: true,
        ..Default::default()
    });
    let admitted = mgr
        .admit(
            id,
            AdmissionCheck {
                lock_refused: true,
                ..Default::default()
            },
            &clock,
        )
        .unwrap();
    assert!(!admitted);
}

// Original test 3: "holds no more than 64 observe processes for one connection, and ends the view of a pane past them at once"
#[test]
fn test_03_holds_no_more_than_64_observe_processes() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..64 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    assert_eq!(mgr.hooks().started.len(), 64);
    assert!(sent_json(&mgr, id).is_empty());
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 64);
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "watch-end", "pane_id": "w1:p64" })]
    );
    mgr.end(id, EndReason::Closed).unwrap();
    assert_eq!(
        mgr.hooks().started.iter().filter(|w| w.killed > 0).count(),
        64
    );
}

// Original test 4: "starts a view asked for at the limit once a pane given up before it has ended its process, and tells it no end meanwhile"
#[test]
fn test_04_starts_waiting_view_once_unwatched_process_exits() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..64 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    mgr.unwatch_pane(id, "w1:p0").unwrap();
    mgr.unwatch_pane(id, "w1:p1").unwrap();
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    mgr.watch_pane(id, "w1:p65", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 64);
    assert!(sent_json(&mgr, id).is_empty());
    mgr.watch_pane(id, "w1:p66", GRID, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "watch-end", "pane_id": "w1:p66" })]
    );
    mgr.watch_pane(
        id,
        "w1:p65",
        Geometry {
            cols: 100,
            rows: 30,
        },
        &clock,
    )
    .unwrap();
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p0", w0, &clock).unwrap();
    let tail: Vec<_> = mgr.hooks().started[64..]
        .iter()
        .map(|w| (w.pane_id.as_str(), w.cols))
        .collect();
    assert_eq!(tail, vec![("w1:p64", 80)]);
    let w1 = mgr.hooks().started[1].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w1, &clock).unwrap();
    let tail2: Vec<_> = mgr.hooks().started[64..]
        .iter()
        .map(|w| (w.pane_id.as_str(), w.cols))
        .collect();
    assert_eq!(tail2, vec![("w1:p64", 80), ("w1:p65", 100)]);
    assert_eq!(sent_json(&mgr, id).len(), 1);
}

// Original test 5: "counts a view that ended by itself no more: the next view asked for takes its place once its process has exited"
#[test]
fn test_05_counts_self_ended_view_no_more() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..64 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_end(id, "w1:p0", w0, &clock).unwrap();
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 64);
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "watch-end", "pane_id": "w1:p0" })]
    );
    mgr.on_watch_exited(id, "w1:p0", w0, &clock).unwrap();
    let tail: Vec<_> = mgr.hooks().started[64..]
        .iter()
        .map(|w| w.pane_id.as_str())
        .collect();
    assert_eq!(tail, vec!["w1:p64"]);
}

// Original test 6: "keeps the place a waiting view was given: the pane given up for it is not watched again in its stead"
#[test]
fn test_06_keeps_place_a_waiting_view_was_given() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..64 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    mgr.unwatch_pane(id, "w1:p0").unwrap();
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    mgr.watch_pane(id, "w1:p0", GRID, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "watch-end", "pane_id": "w1:p0" })]
    );
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p0", w0, &clock).unwrap();
    let tail: Vec<_> = mgr.hooks().started[64..]
        .iter()
        .map(|w| w.pane_id.as_str())
        .collect();
    assert_eq!(tail, vec!["w1:p64"]);
}

// Original test 7: "forgets a view that waits for a place when it is given up, and when its connection ends"
#[test]
fn test_07_forgets_waiting_view_when_unwatched_or_connection_ends() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..64 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    mgr.unwatch_pane(id, "w1:p0").unwrap();
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    mgr.unwatch_pane(id, "w1:p64").unwrap();
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p0", w0, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 64);
    mgr.watch_pane(id, "w1:p64", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 65);
    mgr.unwatch_pane(id, "w1:p1").unwrap();
    mgr.watch_pane(id, "w1:p65", GRID, &clock).unwrap();
    mgr.end(id, EndReason::Closed).unwrap();
    let w1 = mgr.hooks().started[1].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w1, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 65);
    assert!(sent_json(&mgr, id).is_empty());
}

// Original test 8: "holds no more than 64 processes for frames that ask for panes and give them up over and over"
#[test]
fn test_08_holds_no_more_than_64_processes_under_churn() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    for i in 0..10 {
        mgr.watch_pane(id, &format!("w1:p{i}"), GRID, &clock)
            .unwrap();
    }
    for i in 0..3000 {
        let pane = format!("x{i}");
        mgr.watch_pane(id, &pane, GRID, &clock).unwrap();
        mgr.unwatch_pane(id, &pane).unwrap();
    }
    assert_eq!(mgr.hooks().started.len(), 64);
    assert!(sent_json(&mgr, id).is_empty());
    let to_exit: Vec<_> = mgr.hooks().started[10..]
        .iter()
        .map(|w| (w.pane_id.clone(), w.watch_id))
        .collect();
    for (pane_id, watch_id) in to_exit {
        mgr.on_watch_exited(id, &pane_id, watch_id, &clock).unwrap();
    }
    assert_eq!(mgr.hooks().started.len(), 64);
}

// Original test 9: "runs one observe process for a pane at a time: watched again, it starts once the last has exited, at the grid asked for last"
#[test]
fn test_09_runs_one_observe_process_per_pane_at_a_time() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    for cols in 81..=400 {
        mgr.watch_pane(id, "w1:p1", Geometry { cols, rows: 24 }, &clock)
            .unwrap();
    }
    assert_eq!(
        mgr.hooks()
            .started
            .iter()
            .map(|w| (w.cols, w.killed))
            .collect::<Vec<_>>(),
        vec![(80, 1)]
    );
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w0, &clock).unwrap();
    assert_eq!(
        mgr.hooks()
            .started
            .iter()
            .map(|w| w.cols)
            .collect::<Vec<_>>(),
        vec![80, 400]
    );
    assert!(sent_json(&mgr, id).is_empty());

    mgr.watch_pane(id, "w1:p1", Geometry { cols: 90, rows: 24 }, &clock)
        .unwrap();
    mgr.unwatch_pane(id, "w1:p1").unwrap();
    let w1 = mgr.hooks().started[1].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w1, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 2);

    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 3);
    for cols in 81..=400 {
        mgr.unwatch_pane(id, "w1:p1").unwrap();
        mgr.watch_pane(id, "w1:p1", Geometry { cols, rows: 24 }, &clock)
            .unwrap();
    }
    assert_eq!(mgr.hooks().started.len(), 3);
    assert_eq!(mgr.hooks().started[2].killed, 1);
    let w2 = mgr.hooks().started[2].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w2, &clock).unwrap();
    assert_eq!(
        mgr.hooks()
            .started
            .iter()
            .map(|w| w.cols)
            .collect::<Vec<_>>(),
        vec![80, 400, 80, 400]
    );
    assert!(sent_json(&mgr, id).is_empty());
}

// Original test 10: "tells the page once of a view that ended by itself, and starts one asked for meanwhile once its process has exited"
#[test]
fn test_10_tells_page_once_of_self_ended_view() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    let end_msg = json!({ "type": "watch-end", "pane_id": "w1:p1" });
    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_end(id, "w1:p1", w0, &clock).unwrap();
    assert_eq!(sent_json(&mgr, id), vec![end_msg.clone()]);
    mgr.on_watch_exited(id, "w1:p1", w0, &clock).unwrap();
    assert_eq!(sent_json(&mgr, id), vec![end_msg.clone()]);

    mgr.watch_pane(
        id,
        "w1:p1",
        Geometry {
            cols: 100,
            rows: 30,
        },
        &clock,
    )
    .unwrap();
    assert_eq!(
        mgr.hooks()
            .started
            .iter()
            .map(|w| w.cols)
            .collect::<Vec<_>>(),
        vec![80, 100]
    );
    let w1 = mgr.hooks().started[1].watch_id;
    mgr.on_watch_end(id, "w1:p1", w1, &clock).unwrap();
    mgr.watch_pane(id, "w1:p1", Geometry { cols: 90, rows: 28 }, &clock)
        .unwrap();
    assert_eq!(mgr.hooks().started.len(), 2);
    assert_eq!(mgr.hooks().started[1].killed, 1);
    assert_eq!(sent_json(&mgr, id), vec![end_msg.clone(), end_msg.clone()]);
    mgr.on_watch_exited(id, "w1:p1", w1, &clock).unwrap();
    assert_eq!(
        mgr.hooks()
            .started
            .iter()
            .map(|w| w.cols)
            .collect::<Vec<_>>(),
        vec![80, 100, 90]
    );
    let w2 = mgr.hooks().started[2].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w2, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 3);
    assert_eq!(
        sent_json(&mgr, id),
        vec![end_msg.clone(), end_msg.clone(), end_msg]
    );
}

// Original test 11: "ends the view of a pane whose next process cannot be started, and leaves the pane free to be watched"
#[test]
fn test_11_ends_view_when_replacement_cannot_start() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    mgr.watch_pane(
        id,
        "w1:p1",
        Geometry {
            cols: 100,
            rows: 30,
        },
        &clock,
    )
    .unwrap();
    mgr.hooks_mut().next_watch_fails = true;
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w0, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 1);
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "watch-end", "pane_id": "w1:p1" })]
    );
    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 2);
}

// Original test 12: "starts nothing for a connection that ended while a view's replacement waited"
#[test]
fn test_12_starts_nothing_when_connection_ended_while_replacement_waited() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    mgr.watch_pane(id, "w1:p1", GRID, &clock).unwrap();
    mgr.watch_pane(
        id,
        "w1:p1",
        Geometry {
            cols: 100,
            rows: 30,
        },
        &clock,
    )
    .unwrap();
    mgr.end(id, EndReason::Closed).unwrap();
    let w0 = mgr.hooks().started[0].watch_id;
    mgr.on_watch_exited(id, "w1:p1", w0, &clock).unwrap();
    assert_eq!(mgr.hooks().started.len(), 1);
}

// Original test 13: "a stall ends the connection once and leaves its presence to the socket's close"
#[test]
fn test_13_stall_ends_connection_once_and_leaves_presence_to_close() {
    let (mut mgr, id, clock) = harness(ConnectionInit::default());
    mgr.end(id, EndReason::Stalled).unwrap();
    mgr.end(id, EndReason::Stalled).unwrap();
    assert_eq!(
        all_log(&mgr, id),
        vec![
            "pending closed",
            "detach claimed",
            "drop claims",
            &format!("closed {OUTPUT_STALLED_CLOSE_CODE} terminal output consumer stalled"),
        ]
    );
    assert!(!mgr.has_client(id));
    assert!(mgr.is_present(id));
    assert_eq!(
        mgr.send(id, &json!({ "type": "session-changed" }), &clock)
            .unwrap(),
        0
    );
    mgr.end(id, EndReason::Closed).unwrap();
    assert!(!mgr.is_present(id));
}

// Original test 14: "sends one frame larger than the transport budget and keeps the client while it drains, but not a backlog past the budget (#2566)"
#[test]
fn test_14_sends_one_oversized_frame_and_tracks_backlog() {
    let (mut mgr, id, clock) = harness(ConnectionInit::default());
    mgr.transport_mut(id).unwrap().queue_on_send = true;
    let big = json!({ "type": "error", "code": "x", "message": "x".repeat(OUTPUT_HARD_BYTES) });
    let big_bytes = serde_json::to_string(&big).unwrap().len();
    let half = json!({ "type": "error", "code": "x", "message": "x".repeat(600 * 1024) });
    let half_bytes = serde_json::to_string(&half).unwrap().len();

    assert_eq!(mgr.send(id, &big, &clock).unwrap(), -1);
    assert_eq!(mgr.backlog(id).unwrap(), 0);
    assert_eq!(mgr.send(id, &half, &clock).unwrap(), -1);
    assert_eq!(mgr.backlog(id).unwrap(), half_bytes as i64);

    mgr.transport_mut(id).unwrap().buffered -= big_bytes - 10;
    assert_eq!(mgr.backlog(id).unwrap(), half_bytes as i64);
    assert_eq!(mgr.send(id, &half, &clock).unwrap(), 0);
    assert_eq!(
        all_log(&mgr, id),
        vec![format!(
            "closed {OUTPUT_STALLED_CLOSE_CODE} terminal output transport stalled"
        )]
    );
    assert_eq!(mgr.transport(id).unwrap().sent.len(), 2);
}

// Original test 15: "excuses a second large frame sent while the first still drains, and counts what follows both (#2573)"
#[test]
fn test_15_excuses_second_large_frame_while_first_drains() {
    let (mut mgr, id, clock) = harness(ConnectionInit::default());
    mgr.transport_mut(id).unwrap().queue_on_send = true;
    let big = json!({ "type": "error", "code": "x", "message": "x".repeat(OUTPUT_HARD_BYTES) });
    let big_bytes = serde_json::to_string(&big).unwrap().len();
    let small = json!({ "type": "error", "code": "x", "message": "x".repeat(1000) });
    let small_bytes = serde_json::to_string(&small).unwrap().len();

    assert_eq!(mgr.send(id, &big, &clock).unwrap(), -1);
    assert_eq!(mgr.send(id, &small, &clock).unwrap(), -1);
    assert_eq!(mgr.send(id, &big, &clock).unwrap(), -1);
    assert_eq!(mgr.backlog(id).unwrap(), small_bytes as i64);
    assert_eq!(mgr.send(id, &small, &clock).unwrap(), -1);
    assert_eq!(mgr.backlog(id).unwrap(), (2 * small_bytes) as i64);

    mgr.transport_mut(id).unwrap().buffered -= big_bytes + small_bytes + 100;
    assert_eq!(mgr.backlog(id).unwrap(), small_bytes as i64);
    assert!(all_log(&mgr, id).is_empty());
}

// Original test 16: "holds the large frames queued at once to herdr's largest reply"
#[test]
fn test_16_caps_aggregate_large_frames_to_large_reply_bytes() {
    let (mut mgr, id, clock) = harness(ConnectionInit::default());
    mgr.transport_mut(id).unwrap().queue_on_send = true;
    let big = json!({ "type": "error", "code": "x", "message": "x".repeat(LARGE_REPLY_BYTES / 2) });
    assert_eq!(mgr.send(id, &big, &clock).unwrap(), -1);
    assert_eq!(mgr.send(id, &big, &clock).unwrap(), 0);
    assert_eq!(
        all_log(&mgr, id),
        vec![format!(
            "closed {OUTPUT_STALLED_CLOSE_CODE} terminal output transport stalled"
        )]
    );
}

// Original test 17: "closes a client whose large frame stops draining, once the slowest link would have taken it, and keeps one that drained (#2573)"
#[test]
fn test_17_closes_stalled_large_frame_after_crossing_deadline() {
    for drains in [false, true] {
        let (mut mgr, id, clock) = harness(ConnectionInit::default());
        mgr.transport_mut(id).unwrap().queue_on_send = true;
        let big = json!({ "type": "error", "code": "x", "message": "x".repeat(OUTPUT_HARD_BYTES) });
        assert_eq!(mgr.send(id, &big, &clock).unwrap(), -1);
        let buffered = mgr.transport(id).unwrap().buffered;
        let allowed = OUTPUT_STALL_MS
            + ((buffered as u128 * 1000).div_ceil(OUTPUT_JOIN_BYTES_PER_SECOND as u128) as i64);
        assert_eq!(allowed, OUTPUT_STALL_MS + crossing_ms(buffered));
        clock.advance(allowed - 1);
        mgr.tick(&clock);
        assert!(all_log(&mgr, id).is_empty());
        if drains {
            mgr.transport_mut(id).unwrap().buffered = 0;
        }
        clock.advance(1);
        mgr.tick(&clock);
        if drains {
            assert!(all_log(&mgr, id).is_empty());
        } else {
            assert_eq!(
                all_log(&mgr, id),
                vec![format!(
                    "closed {OUTPUT_STALLED_CLOSE_CODE} terminal output transport stalled"
                )]
            );
        }
    }
}

// Original test 18: "closes a client whose backlog of ordinary frames would pass the transport budget"
#[test]
fn test_18_closes_client_whose_ordinary_backlog_exceeds_hard_budget() {
    let (mut mgr, id, clock) = harness(ConnectionInit::default());
    mgr.transport_mut(id).unwrap().buffered = OUTPUT_HARD_BYTES - 10;
    assert_eq!(
        mgr.send(
            id,
            &json!({ "type": "error", "code": "x", "message": "x".repeat(20) }),
            &clock
        )
        .unwrap(),
        0
    );
    assert_eq!(
        all_log(&mgr, id),
        vec![format!(
            "closed {OUTPUT_STALLED_CLOSE_CODE} terminal output transport stalled"
        )]
    );
}

// Original test 19: "ends the machine-event subscription, never the terminal connection, rather than put more than OUTPUT_LOW_BYTES of machine events on the socket"
#[test]
fn test_19_ends_machine_event_subscription_not_terminal_on_low_watermark() {
    let prefs_event = |bytes: usize| {
        json!({
            "type": "preferences",
            "preferences": { "revision": 1, "settings": { "note": "x".repeat(bytes) } }
        })
    };

    for queued in [OUTPUT_HARD_BYTES - 10, OUTPUT_LOW_BYTES - 100] {
        let (mut mgr, id, clock) = harness(ConnectionInit {
            has_machine_events: true,
            ..Default::default()
        });
        mgr.transport_mut(id).unwrap().queue_on_send = true;
        mgr.transport_mut(id).unwrap().buffered = queued;
        mgr.set_machine_events(id, true, false, false).unwrap();
        mgr.push_machine_event(id, &prefs_event(200), &clock)
            .unwrap();
        assert!(all_log(&mgr, id).is_empty());
        assert_eq!(
            sent_json(&mgr, id)
                .iter()
                .map(|v| v["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["machine-events-ended"]
        );
        assert!(!mgr.machine_events_active(id).unwrap());
    }

    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.transport_mut(id).unwrap().queue_on_send = true;
    mgr.set_machine_events(id, true, false, false).unwrap();
    mgr.push_machine_event(id, &prefs_event(200), &clock)
        .unwrap();
    assert_eq!(
        sent_json(&mgr, id)
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["machine-event"]
    );
    assert!(mgr.machine_events_active(id).unwrap());
    mgr.transport_mut(id).unwrap().buffered = OUTPUT_LOW_BYTES - 100;
    mgr.push_machine_event(id, &prefs_event(200), &clock)
        .unwrap();
    assert!(all_log(&mgr, id).is_empty());
    assert_eq!(
        sent_json(&mgr, id)
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["machine-event", "machine-events-ended"]
    );
    assert!(!mgr.machine_events_active(id).unwrap());

    let (mut large_mgr, lid, lclock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    large_mgr.transport_mut(lid).unwrap().queue_on_send = true;
    large_mgr
        .set_machine_events(lid, true, false, false)
        .unwrap();
    large_mgr
        .push_machine_event(lid, &prefs_event(900 * 1024), &lclock)
        .unwrap();
    assert!(!large_mgr.machine_events_active(lid).unwrap());
    let output = "x".repeat(256 * 1024);
    assert_eq!(
        large_mgr
            .send(
                lid,
                &json!({ "type": "pty-data", "pane_id": "w1:p1", "data": output }),
                &lclock
            )
            .unwrap(),
        -1
    );
    assert!(large_mgr.backlog(lid).unwrap() < (OUTPUT_HIGH_BYTES + 1024) as i64);
    assert!(all_log(&large_mgr, lid).is_empty());
    assert_eq!(
        sent_json(&large_mgr, lid)
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["machine-events-ended", "pty-data"]
    );
}

// Original test 20: "sends a roster that crosses 64 KiB over seven compact subscriptions while legacy clients keep their fallback"
#[test]
fn test_20_sends_roster_over_64kib_via_compact_subscriptions_while_legacy_falls_back() {
    let panes: Vec<Value> = (0..52)
        .map(|i| {
            json!({
                "pane_id": format!("w1:p{i}"),
                "terminal_id": format!("terminal-{i}"),
                "workspace_id": "w1",
                "tab_id": format!("w1:t{i}"),
                "focused": false,
                "agent": "codex",
                "agent_status": "working",
                "revision": 1,
                "cwd": format!("/work/{}", "project/".repeat(15)),
                "foreground_cwd": format!("/work/{}", "project/".repeat(15)),
                "terminal_title": "Working on a detailed task ".repeat(3),
                "terminal_title_stripped": "Working on a detailed task ".repeat(3),
            })
        })
        .collect();
    let agents: Vec<Value> = panes
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut m = p.as_object().unwrap().clone();
            m.insert("state_change_seq".to_owned(), json!(i + 1));
            Value::Object(m)
        })
        .collect();
    let snapshot = json!({
        "version": "test",
        "protocol": 22,
        "workspaces": [],
        "tabs": [],
        "panes": panes,
        "agents": agents,
        "layouts": []
    });
    let event = json!({
        "type": "machines",
        "machines": [{
            "id": "local",
            "name": "PC",
            "kind": "local",
            "enabled": true,
            "state": "connected",
            "error": null,
            "snapshot": snapshot
        }]
    });
    assert!(
        serde_json::to_string(&json!({ "type": "machine-event", "event": event }))
            .unwrap()
            .len()
            > OUTPUT_LOW_BYTES
    );

    for _ in 0..7 {
        let (mut mgr, id, clock) = harness(ConnectionInit {
            has_machine_events: true,
            ..Default::default()
        });
        mgr.set_machine_events(id, true, true, false).unwrap();
        mgr.push_machine_event(id, &event, &clock).unwrap();
        let sent = &mgr.transport(id).unwrap().sent;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].len() < OUTPUT_LOW_BYTES);
        let frame: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(frame["type"], "machine-event");
        assert_eq!(expand_machine_event(&frame["event"]).unwrap(), event);
        mgr.push_machine_event(id, &event, &clock).unwrap();
        assert!(
            !mgr.transport(id)
                .unwrap()
                .sent
                .iter()
                .any(|raw| raw.contains("\"type\":\"machine-events-ended\""))
        );
        mgr.set_machine_events(id, false, false, false).unwrap();
    }

    let (mut legacy_mgr, lid, lclock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    legacy_mgr
        .set_machine_events(lid, true, false, false)
        .unwrap();
    legacy_mgr.push_machine_event(lid, &event, &lclock).unwrap();
    assert_eq!(
        sent_json(&legacy_mgr, lid)
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["machine-events-ended"]
    );
    assert!(!legacy_mgr.machine_events_active(lid).unwrap());
}

// Original test 21: "sends no client a PC's own agent_refs, so none restores a row or a value this PC's redaction hid"
#[test]
fn test_21_strips_foreign_agent_refs_for_both_compact_and_legacy() {
    let event = json!({
        "type": "machines",
        "machines": [{
            "id": "remote",
            "name": "Away",
            "kind": "ssh",
            "enabled": true,
            "state": "connected",
            "error": null,
            "snapshot": {
                "version": "test",
                "protocol": 22,
                "workspaces": [],
                "tabs": [],
                "layouts": [],
                "panes": [{
                    "pane_id": "pA",
                    "terminal_id": "tA",
                    "workspace_id": "w1",
                    "tab_id": "w1:t1",
                    "focused": false,
                    "revision": 1,
                    "agent_status": "idle"
                }],
                "agents": [{
                    "pane_id": "pA",
                    "agent": "codex",
                    "agent_status": "working"
                }],
                "agent_refs": [{
                    "pane_id": "pA",
                    "agent": "codex",
                    "agent_status": "done",
                    "tokens": { "quota": "SECRET" }
                }]
            }
        }]
    });

    for compact in [true, false] {
        let (mut mgr, id, clock) = harness(ConnectionInit {
            has_machine_events: true,
            ..Default::default()
        });
        mgr.set_machine_events(id, true, compact, false).unwrap();
        mgr.push_machine_event(id, &event, &clock).unwrap();
        let roster = mgr.transport(id).unwrap().sent[0].clone();
        assert!(!roster.contains("agent_refs"));
        assert!(!roster.contains("SECRET"));
        let parsed: Value = serde_json::from_str(&roster).unwrap();
        let restored = expand_machine_event(&parsed["event"]).unwrap();
        assert_eq!(
            restored["machines"][0]["snapshot"]["agents"][0]["agent_status"],
            "working"
        );
    }
}

// Original test 22: "sends a PC's snapshot without agents to a compact client as it came, rather than nothing"
#[test]
fn test_22_sends_snapshot_without_agents_as_it_came() {
    let event = json!({
        "type": "machines",
        "machines": [{
            "id": "remote",
            "name": "Away",
            "kind": "ssh",
            "enabled": true,
            "state": "connected",
            "error": null,
            "snapshot": {
                "version": "test",
                "protocol": 22,
                "workspaces": [],
                "tabs": [],
                "layouts": [],
                "panes": []
            }
        }]
    });
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.set_machine_events(id, true, true, false).unwrap();
    mgr.push_machine_event(id, &event, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "machine-event", "event": event })]
    );
}

// Original test 23: "ends the machine-event subscription, never the terminal connection, when the socket refuses a machine event"
#[test]
fn test_23_ends_machine_event_subscription_when_socket_refuses_frame() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.transport_mut(id).unwrap().refuse_machine_event = true;
    mgr.set_machine_events(id, true, false, false).unwrap();
    mgr.push_machine_event(
        id,
        &json!({ "type": "preferences", "preferences": { "revision": 1, "settings": {} } }),
        &clock,
    )
    .unwrap();
    assert!(all_log(&mgr, id).is_empty());
    assert_eq!(
        sent_json(&mgr, id)
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["machine-event", "machine-events-ended"]
    );
}

// Original test 24: "tells a connection that asked for notice each roster's revision, never the roster, and still passes its pairings"
#[test]
fn test_24_notify_sends_revision_notices_and_passes_pairings() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.set_machine_events(id, true, true, true).unwrap();
    let roster = json!({ "type": "machines", "machines": [{ "id": "local", "name": "PC 1" }] });
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    let paired = json!({ "type": "device-paired", "device": { "device_id": "d1" } });
    mgr.push_machine_event(id, &paired, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![
            json!({ "type": "machines-changed", "revision": 1 }),
            json!({ "type": "machines-changed", "revision": 2 }),
            json!({ "type": "machine-event", "event": paired }),
        ]
    );
}

// Original test 25: "keeps a notice a full socket refused and sends the newest revision once the socket drains, never ending the subscription"
#[test]
fn test_25_keeps_refused_notice_and_sends_newest_revision_on_drain() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.transport_mut(id).unwrap().refuse_all = true;
    mgr.set_machine_events(id, true, true, true).unwrap();
    let roster = json!({ "type": "machines", "machines": [{ "id": "local" }] });
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    assert!(sent_json(&mgr, id).is_empty());

    mgr.transport_mut(id).unwrap().refuse_all = false;
    mgr.drain_machine_events(id, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![json!({ "type": "machines-changed", "revision": 3 })]
    );
    mgr.drain_machine_events(id, &clock).unwrap();
    mgr.push_machine_event(id, &roster, &clock).unwrap();
    assert_eq!(
        sent_json(&mgr, id),
        vec![
            json!({ "type": "machines-changed", "revision": 3 }),
            json!({ "type": "machines-changed", "revision": 4 }),
        ]
    );
}

// Original test 26: "drops a refused roster notice when the subscription ends: a later drain sends nothing"
#[test]
fn test_26_drops_refused_notice_when_subscription_ends() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.transport_mut(id).unwrap().refuse_all = true;
    mgr.set_machine_events(id, true, true, true).unwrap();
    mgr.push_machine_event(id, &json!({ "type": "machines", "machines": [] }), &clock)
        .unwrap();
    mgr.set_machine_events(id, false, false, false).unwrap();
    mgr.transport_mut(id).unwrap().refuse_all = false;
    mgr.drain_machine_events(id, &clock).unwrap();
    assert!(sent_json(&mgr, id).is_empty());
}

// Original test 27: "names the event stream to turn to when it ends machine events"
#[test]
fn test_27_names_sse_when_ending_machine_events() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        has_machine_events: true,
        ..Default::default()
    });
    mgr.transport_mut(id).unwrap().refuse_machine_event = true;
    mgr.set_machine_events(id, true, true, false).unwrap();
    mgr.push_machine_event(
        id,
        &json!({ "type": "machines", "machines": [{ "id": "local", "snapshot": null }] }),
        &clock,
    )
    .unwrap();
    let non_event: Vec<_> = sent_json(&mgr, id)
        .into_iter()
        .filter(|f| f["type"] != "machine-event")
        .collect();
    assert_eq!(
        non_event,
        vec![json!({ "type": "machine-events-ended", "use": "sse" })]
    );
}

// Original test 28: "a revoke ends the connection with 1008 and leaves its pending input to the socket's close"
#[test]
fn test_28_revoke_ends_connection_with_1008_and_leaves_pending_to_close() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        device_id: Some("phone".to_owned()),
        ..Default::default()
    });
    assert!(
        mgr.admit(
            id,
            AdmissionCheck {
                can_drive: true,
                ..Default::default()
            },
            &clock
        )
        .unwrap()
    );
    assert!(mgr.may_type(id).unwrap());
    mgr.end(id, EndReason::Revoked).unwrap();
    assert_eq!(
        all_log(&mgr, id),
        vec![
            "detach claimed",
            "drop claims",
            "closed 1008 Device access revoked",
        ]
    );
    assert!(!mgr.has_client(id));
    assert!(!mgr.is_present(id));
    assert!(!mgr.may_type(id).unwrap());
    assert_eq!(
        mgr.authorize_socket(id),
        Err(ConnectionError::DeviceRevoked)
    );
    mgr.end(id, EndReason::Closed).unwrap();
    assert_eq!(
        &mgr.hooks().log[2..],
        &[
            "unwatch device",
            "pending closed",
            "detach claimed",
            "drop claims"
        ]
    );
}

// Original test 29: "does not admit a device that was revoked before its socket opened"
#[test]
fn test_29_does_not_admit_already_revoked_device() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        device_id: Some("phone".to_owned()),
        ..Default::default()
    });
    assert!(
        !mgr.admit(
            id,
            AdmissionCheck {
                device_revoked: true,
                can_drive: true,
                ..Default::default()
            },
            &clock
        )
        .unwrap()
    );
    assert_eq!(
        all_log(&mgr, id).last().map(String::as_str),
        Some("closed 1008 Device access revoked")
    );
}

// Original test 30: "revoking every device ends local and relayed device connections alike, and admits none after"
#[test]
fn test_30_revoking_every_device_ends_local_and_relayed_connections() {
    let clock = ManualClock::new(0);
    let mut mgr = ConnectionManager::new(FakeHooks::default());
    let local = mgr.register(
        ConnectionInit {
            device_id: Some("phone".to_owned()),
            ..Default::default()
        },
        FakeSocket::new(),
    );
    let remote = mgr.register(
        ConnectionInit {
            device_id: Some("tablet".to_owned()),
            has_relay: true,
            ..Default::default()
        },
        FakeSocket::new(),
    );
    let ok_check = AdmissionCheck {
        can_drive: true,
        ..Default::default()
    };
    assert!(mgr.admit(local, ok_check, &clock).unwrap());
    assert!(mgr.admit(remote, ok_check, &clock).unwrap());

    mgr.end(local, EndReason::Revoked).unwrap();
    mgr.end(remote, EndReason::Revoked).unwrap();
    assert_eq!(
        mgr.transport(local).unwrap().closed,
        vec!["closed 1008 Device access revoked"]
    );
    assert_eq!(
        mgr.transport(remote).unwrap().closed,
        vec!["closed 1008 Device access revoked"]
    );
    assert_eq!(mgr.hooks().relayed, vec!["relay closed"]);
    assert!(!mgr.may_type(local).unwrap());
    assert_eq!(
        mgr.authorize_socket(remote),
        Err(ConnectionError::DeviceRevoked)
    );
    mgr.end(remote, EndReason::Closed).unwrap();
    assert_eq!(mgr.hooks().relayed, vec!["relay closed", "relay closed"]);

    let late = mgr.register(
        ConnectionInit {
            device_id: Some("phone".to_owned()),
            ..Default::default()
        },
        FakeSocket::new(),
    );
    assert!(
        !mgr.admit(
            late,
            AdmissionCheck {
                device_revoked: true,
                can_drive: false,
                ..Default::default()
            },
            &clock
        )
        .unwrap()
    );
    assert_eq!(
        mgr.transport(late)
            .unwrap()
            .closed
            .last()
            .map(String::as_str),
        Some("closed 1008 Device access revoked")
    );
}

// Original test 31: "ends a connection the open LAN let in once the gate closes, and admits none after"
#[test]
fn test_31_ends_open_lan_connections_when_gate_closes_and_admits_none_after() {
    let clock = ManualClock::new(0);
    let mut mgr = ConnectionManager::new(FakeHooks::default());
    let stranger = mgr.register(
        ConnectionInit {
            open: true,
            ..Default::default()
        },
        FakeSocket::new(),
    );
    let proxied = mgr.register(
        ConnectionInit {
            open: true,
            has_relay: true,
            ..Default::default()
        },
        FakeSocket::new(),
    );
    let local = mgr.register(ConnectionInit::default(), FakeSocket::new());
    let gone = mgr.register(
        ConnectionInit {
            open: true,
            ..Default::default()
        },
        FakeSocket::new(),
    );
    for id in [stranger, proxied, local, gone] {
        assert!(mgr.admit(id, AdmissionCheck::default(), &clock).unwrap());
    }
    mgr.end(gone, EndReason::Closed).unwrap();
    mgr.hooks_mut().log.clear();
    assert!(mgr.may_type(stranger).unwrap());

    // Gate closes: end open connections that haven't already closed
    mgr.end(stranger, EndReason::Gated).unwrap();
    mgr.end(proxied, EndReason::Gated).unwrap();
    assert_eq!(
        mgr.transport(stranger).unwrap().closed,
        vec!["closed 1008 Pairing required"]
    );
    assert_eq!(
        mgr.transport(proxied).unwrap().closed,
        vec!["closed 1008 Pairing required"]
    );
    assert_eq!(mgr.hooks().relayed, vec!["relay closed"]);
    assert!(!mgr.has_client(stranger));
    assert!(!mgr.is_present(stranger));
    assert!(!mgr.may_type(stranger).unwrap());
    assert_eq!(
        mgr.authorize_socket(stranger),
        Err(ConnectionError::PairingRequired)
    );
    assert!(mgr.may_type(local).unwrap());

    let late = mgr.register(
        ConnectionInit {
            open: true,
            ..Default::default()
        },
        FakeSocket::new(),
    );
    assert!(
        !mgr.admit(
            late,
            AdmissionCheck {
                gate_closed: true,
                ..Default::default()
            },
            &clock
        )
        .unwrap()
    );
    assert_eq!(
        mgr.transport(late)
            .unwrap()
            .closed
            .last()
            .map(String::as_str),
        Some("closed 1008 Pairing required")
    );
}

// Original test 32: "ends an open connection when the relay is turned on, which closes the gate with no device paired"
#[test]
fn test_32_ends_open_connection_when_relay_closes_gate() {
    let (mut mgr, id, clock) = harness(ConnectionInit {
        open: true,
        ..Default::default()
    });
    assert!(mgr.admit(id, AdmissionCheck::default(), &clock).unwrap());
    mgr.end(id, EndReason::Gated).unwrap();
    assert_eq!(
        all_log(&mgr, id),
        vec![
            "detach claimed",
            "drop claims",
            "closed 1008 Pairing required"
        ]
    );
}

// Original test 33: "closes only the relay of a relayed connection"
#[test]
fn test_33_closes_only_relay_of_relayed_connection() {
    let (mut mgr, id, _) = harness(ConnectionInit {
        has_relay: true,
        ..Default::default()
    });
    mgr.end(id, EndReason::Closed).unwrap();
    assert_eq!(mgr.hooks().relayed, vec!["relay closed"]);
    assert!(all_log(&mgr, id).is_empty());
    assert!(!mgr.is_present(id));
}

// Original test 34: "counts each change of role, and a read-only connection only watches"
#[test]
fn test_34_counts_role_changes_and_read_only_connection_only_watches() {
    let (mut mgr, id, _) = harness(ConnectionInit::default());
    mgr.set_role(id, ClientRole::Interact).unwrap();
    assert_eq!(mgr.connection_of(id).unwrap().roles, 0);
    mgr.set_role(id, ClientRole::Observe).unwrap();
    mgr.set_role(id, ClientRole::Interact).unwrap();
    let info = mgr.connection_of(id).unwrap();
    assert_eq!(info.mode, ClientRole::Interact);
    assert_eq!(info.roles, 2);
    assert!(mgr.may_type(id).unwrap());

    let (watcher_mgr, wid, _) = harness(ConnectionInit {
        read_only: true,
        ..Default::default()
    });
    assert_eq!(
        watcher_mgr.connection_of(wid).unwrap().mode,
        ClientRole::Observe
    );
    assert_eq!(
        watcher_mgr.authorize_socket(wid),
        Err(ConnectionError::ReadOnly)
    );
}

#[test]
fn test_extra_presence_of_and_broadcast_filtering() {
    assert_eq!(
        presence_of(r#"{"type":"presence","active":true}"#),
        Some(true)
    );
    assert_eq!(
        presence_of(r#"{"type":"presence","active":false}"#),
        Some(false)
    );
    assert_eq!(presence_of(r#"{"type":"other","active":true}"#), None);
    assert_eq!(presence_of("not json \"presence\""), None);

    let clock = ManualClock::new(0);
    let mut mgr = ConnectionManager::new(FakeHooks::default());
    let c1 = mgr.register(ConnectionInit::default(), FakeSocket::new());
    let c2 = mgr.register(ConnectionInit::default(), FakeSocket::new());
    mgr.end(c2, EndReason::Stalled).unwrap();
    mgr.broadcast_message(&[c1, c2], &json!({ "type": "session-changed" }), &clock)
        .unwrap();
    assert_eq!(sent_json(&mgr, c1).len(), 1);
    assert_eq!(sent_json(&mgr, c2).len(), 0);
    // Missing client returns explicit MissingState error
    let _ = HashMap::<u64, u64>::new();
    assert_eq!(
        mgr.connection_of(9999),
        Err(ConnectionError::MissingState { client_id: 9999 })
    );
}
