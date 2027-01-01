//! 1:1 port of all tests in `work/ovis/server/collector.test.ts` using a deterministic
//! virtual-clock `FakeHerdr` harness (zero sleeps, zero sockets, zero `#[ignore]`).

use std::collections::BTreeMap;

use serde_json::json;

use ovis_pane_io_helpers::collector::{
    CollectorConfig, CollectorEffect, CreatedPane, ParsedStatusFrame, SnapshotData,
    StatusCollector, StructureChange, StructureEvent, SubId, SubscriptionKind, TimerKind,
    parse_focus_frame, parse_status_frame, parse_structure_frame,
};
use ovis_pane_io_helpers::types::{CoreStatusTime, EventFrame, HerdrPane};

fn pane_of(pane_id: &str, agent_status: &str) -> HerdrPane {
    HerdrPane::new(pane_id, agent_status)
}

fn pane_with_display(pane_id: &str, agent_status: &str, display_agent: &str) -> HerdrPane {
    let mut p = HerdrPane::new(pane_id, agent_status);
    p.display_agent = Some(display_agent.to_string());
    p
}

fn status_frame(pane_id: &str, agent_status: &str) -> EventFrame {
    EventFrame {
        event: Some("pane.agent_status_changed".to_string()),
        data: Some(json!({
            "pane_id": pane_id,
            "agent_status": agent_status,
            "agent": "claude",
        })),
    }
}

fn created_frame(pane_id: &str, agent_status: &str) -> EventFrame {
    let ws = pane_id.split(':').next().unwrap_or("w1");
    EventFrame {
        event: Some("pane_created".to_string()),
        data: Some(json!({
            "type": "pane_created",
            "pane": {
                "pane_id": pane_id,
                "workspace_id": ws,
                "tab_id": format!("{ws}:t1"),
                "terminal_id": format!("term_{pane_id}"),
                "agent_status": agent_status,
                "focused": false,
                "revision": 0,
            }
        })),
    }
}

#[derive(Debug, Clone)]
struct SubRecord {
    id: SubId,
    kind: SubscriptionKind,
    types: Vec<String>,
    pane_ids: Vec<String>,
    closed_by_collector: bool,
}

#[derive(Debug, Default)]
struct Log {
    baselines: usize,
    created: Vec<String>,
    resyncs: Vec<(Vec<String>, Vec<String>)>,
    structure: usize,
    statuses: Vec<String>,
    order: Vec<String>,
    ended: Vec<String>,
    closed: Vec<String>,
    moves: Vec<String>,
    holder_lost: usize,
    live_said: Vec<Option<String>>,
    focus_events: Vec<(String, bool)>,
    reconciled_count: usize,
}

struct FakeHerdr {
    collector: StatusCollector,
    now_ms: u64,
    panes: Vec<HerdrPane>,
    subs: Vec<SubRecord>,
    timers: Vec<(TimerKind, u64)>,
    backstop_interval: Option<(u64, u64)>,
    pending_snapshots: Vec<u64>,
    snapshot_calls: usize,
    auto_answer: bool,
    auto_start_status: bool,
    auto_start_all: bool,
    failing_snapshot: bool,
    liveness_identity: Option<String>,
    log: Log,
}

impl FakeHerdr {
    fn new(
        initial_panes: Vec<HerdrPane>,
        mut config: CollectorConfig,
        liveness: Option<&str>,
    ) -> Self {
        config.reconnect_min_ms = config.reconnect_min_ms.clamp(1, 5);
        let liveness_opt = liveness.map(String::from);
        let (collector, init_effects) = StatusCollector::new(config, 1000, liveness_opt.clone());
        let mut h = Self {
            collector,
            now_ms: 1000,
            panes: initial_panes,
            subs: Vec::new(),
            timers: Vec::new(),
            backstop_interval: None,
            pending_snapshots: Vec::new(),
            snapshot_calls: 0,
            auto_answer: true,
            auto_start_status: false,
            auto_start_all: false,
            failing_snapshot: false,
            liveness_identity: liveness_opt,
            log: Log::default(),
        };
        h.process_effects(init_effects);
        h
    }

    fn default_config() -> CollectorConfig {
        CollectorConfig {
            reconnect_min_ms: 5,
            reconnect_max_ms: 40,
            backstop_ms: 60_000,
            debounce_ms: 5,
            snapshot_retry_ms: 5,
            replay_settle_ms: 5,
            watch_focus: true,
            watch_liveness: false,
        }
    }

    fn process_effects(&mut self, effects: Vec<CollectorEffect>) {
        let mut queue = std::collections::VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            match effect {
                CollectorEffect::Subscribe {
                    id,
                    kind,
                    subscriptions,
                } => {
                    let types = subscriptions.iter().map(|s| s.sub_type.clone()).collect();
                    let pane_ids = subscriptions
                        .iter()
                        .filter_map(|s| s.pane_id.clone())
                        .collect();
                    self.subs.push(SubRecord {
                        id,
                        kind,
                        types,
                        pane_ids,
                        closed_by_collector: false,
                    });
                    if self.auto_start_all
                        || (self.auto_start_status
                            && matches!(kind, SubscriptionKind::Status { .. }))
                    {
                        let more = self.collector.on_sub_started(
                            id,
                            self.now_ms,
                            self.liveness_identity.clone(),
                        );
                        queue.extend(more);
                    }
                }
                CollectorEffect::CloseSubscription { id } => {
                    if let Some(sub) = self.subs.iter_mut().find(|s| s.id == id) {
                        sub.closed_by_collector = true;
                    }
                }
                CollectorEffect::RequestSnapshot { id } => {
                    self.snapshot_calls += 1;
                    self.pending_snapshots.push(id);
                }
                CollectorEffect::SetTimer { kind, delay_ms } => {
                    self.timers.retain(|(k, _)| *k != kind);
                    self.timers.push((kind, self.now_ms + delay_ms));
                }
                CollectorEffect::ClearTimer { kind } => {
                    self.timers.retain(|(k, _)| *k != kind);
                }
                CollectorEffect::SetInterval {
                    kind: TimerKind::Backstop,
                    interval_ms,
                } => {
                    self.backstop_interval = Some((interval_ms, self.now_ms + interval_ms));
                }
                CollectorEffect::ClearInterval {
                    kind: TimerKind::Backstop,
                } => {
                    self.backstop_interval = None;
                }
                CollectorEffect::SetInterval { .. } | CollectorEffect::ClearInterval { .. } => {}
                CollectorEffect::OnStatus {
                    pane_id,
                    status,
                    replay,
                    ..
                } => {
                    let entry = match replay {
                        Some(r) => format!("{pane_id}:{status} (was {})", r.before),
                        None => format!("{pane_id}:{status}"),
                    };
                    self.log.statuses.push(entry);
                    self.log.order.push(format!("{pane_id}:{status}"));
                }
                CollectorEffect::OnBaseline { created, .. } => {
                    self.log.baselines += 1;
                    for (pane_id, status) in created {
                        self.log.created.push(format!("{pane_id}:{status}"));
                    }
                }
                CollectorEffect::OnResync { panes, newer, .. } => {
                    let pane_ids = panes.into_iter().map(|p| p.pane_id).collect();
                    let newer_vec = newer.into_iter().collect();
                    self.log.resyncs.push((pane_ids, newer_vec));
                }
                CollectorEffect::OnReconciled { panes } => {
                    self.log.reconciled_count += 1;
                    let summary = panes
                        .iter()
                        .map(|p| format!("{}:{}", p.pane_id, p.agent_status))
                        .collect::<Vec<_>>()
                        .join(" ");
                    self.log.order.push(format!("reconciled {summary}"));
                }
                CollectorEffect::OnPaneEnded { pane_id } => {
                    self.log.ended.push(pane_id);
                }
                CollectorEffect::OnPaneClosed { pane_id } => {
                    self.log.closed.push(pane_id);
                }
                CollectorEffect::OnPaneMoved {
                    previous_pane_id,
                    pane_id,
                    status,
                } => {
                    self.log.moves.push(format!(
                        "{previous_pane_id}->{pane_id} {status} after {} structure changes",
                        self.log.structure
                    ));
                }
                CollectorEffect::OnHolderLost => {
                    self.log.holder_lost += 1;
                }
                CollectorEffect::OnStructureChange => {
                    self.log.structure += 1;
                }
                CollectorEffect::OnHerdrLiveChange { identity } => {
                    self.log.live_said.push(identity);
                }
                CollectorEffect::OnFocus { pane_id, passing } => {
                    self.log.focus_events.push((pane_id, passing));
                }
            }
        }
    }

    fn drain_snapshots(&mut self) {
        if !self.auto_answer {
            return;
        }
        while !self.pending_snapshots.is_empty() {
            let ids = std::mem::take(&mut self.pending_snapshots);
            for id in ids {
                let effects = if self.failing_snapshot {
                    self.collector.on_snapshot_err(id, self.now_ms)
                } else {
                    self.collector.on_snapshot_ok(
                        id,
                        SnapshotData {
                            panes: self.panes.clone(),
                            tabs: vec![],
                        },
                        self.now_ms,
                    )
                };
                self.process_effects(effects);
            }
        }
    }

    fn answer_all(&mut self) {
        let ids = std::mem::take(&mut self.pending_snapshots);
        for id in ids {
            let effects = if self.failing_snapshot {
                self.collector.on_snapshot_err(id, self.now_ms)
            } else {
                self.collector.on_snapshot_ok(
                    id,
                    SnapshotData {
                        panes: self.panes.clone(),
                        tabs: vec![],
                    },
                    self.now_ms,
                )
            };
            self.process_effects(effects);
        }
    }

    fn elapse(&mut self, ms: u64) {
        self.drain_snapshots();
        for _ in 0..ms {
            self.now_ms += 1;
            loop {
                let mut due: Vec<TimerKind> = Vec::new();
                let mut remaining = Vec::new();
                for (k, at) in std::mem::take(&mut self.timers) {
                    if at <= self.now_ms {
                        due.push(k);
                    } else {
                        remaining.push((k, at));
                    }
                }
                self.timers = remaining;
                if let Some((interval, next_at)) = self.backstop_interval
                    && next_at <= self.now_ms
                {
                    self.backstop_interval = Some((interval, next_at + interval));
                    due.push(TimerKind::Backstop);
                }
                if due.is_empty() {
                    break;
                }
                for kind in due {
                    let effects =
                        self.collector
                            .on_timer(kind, self.now_ms, self.liveness_identity.clone());
                    self.process_effects(effects);
                }
                self.drain_snapshots();
            }
            self.drain_snapshots();
        }
    }

    fn status(&self) -> Option<&SubRecord> {
        self.subs
            .iter()
            .rev()
            .find(|s| matches!(s.kind, SubscriptionKind::Status { .. }) && !s.closed_by_collector)
    }

    fn lifecycle(&self) -> &SubRecord {
        self.subs
            .iter()
            .rev()
            .find(|s| matches!(s.kind, SubscriptionKind::Lifecycle))
            .expect("lifecycle sub")
    }

    fn lifecycles(&self) -> Vec<&SubRecord> {
        self.subs
            .iter()
            .filter(|s| matches!(s.kind, SubscriptionKind::Lifecycle))
            .collect()
    }

    fn focus(&self) -> &SubRecord {
        self.subs
            .iter()
            .rev()
            .find(|s| matches!(s.kind, SubscriptionKind::Focus))
            .expect("focus sub")
    }

    fn start_sub(&mut self, id: SubId) {
        let effects =
            self.collector
                .on_sub_started(id, self.now_ms, self.liveness_identity.clone());
        self.process_effects(effects);
    }

    fn emit_sub(&mut self, id: SubId, frame: &EventFrame) {
        let effects = self.collector.on_sub_event(id, frame, false);
        self.process_effects(effects);
    }

    fn drop_sub(&mut self, id: SubId, code: &str) {
        self.collector.on_sub_error(id, code);
        let effects = self.collector.on_sub_close(id, self.now_ms);
        self.process_effects(effects);
    }

    fn stop(&mut self) {
        let effects = self.collector.stop();
        self.process_effects(effects);
    }
}

// ===========================================================================
// 1. parseStatusFrame (4 original tests + core_status_time boundary test)
// ===========================================================================

// Original: "parses a real agent_status_changed frame"
#[test]
fn parse_status_frame_parses_real_frame() {
    let frame = EventFrame {
        event: Some("pane.agent_status_changed".to_string()),
        data: Some(json!({
            "agent": "claude",
            "agent_status": "blocked",
            "pane_id": "w3J:p1",
            "workspace_id": "w3J",
        })),
    };
    assert_eq!(
        parse_status_frame(&frame),
        Some(ParsedStatusFrame {
            pane_id: "w3J:p1".to_string(),
            status: "blocked".to_string(),
            agent: Some("claude".to_string()),
            display_agent: None,
            time: None,
        })
    );
}

// Original: "reads the line a plugin reports for the agent"
#[test]
fn parse_status_frame_reads_display_agent_and_core_status_time() {
    let frame = EventFrame {
        event: Some("pane.agent_status_changed".to_string()),
        data: Some(json!({
            "agent": "claude",
            "agent_status": "idle",
            "display_agent": "needs a login",
            "pane_id": "w2X:p1",
            "workspace_id": "w2X",
            "core_status_time": { "state": "idle", "status_ms": 1700000000000u64 },
        })),
    };
    assert_eq!(
        parse_status_frame(&frame),
        Some(ParsedStatusFrame {
            pane_id: "w2X:p1".to_string(),
            status: "idle".to_string(),
            agent: Some("claude".to_string()),
            display_agent: Some("needs a login".to_string()),
            time: Some(CoreStatusTime {
                state: "idle".to_string(),
                status_ms: 1700000000000,
            }),
        })
    );
    // Invalid core_status_time state ("unknown") or negative status_ms is ignored
    let bad_time = EventFrame {
        event: Some("pane.agent_status_changed".to_string()),
        data: Some(json!({
            "pane_id": "w1:p1",
            "agent_status": "idle",
            "core_status_time": { "state": "unknown", "status_ms": 10 },
        })),
    };
    assert_eq!(parse_status_frame(&bad_time).unwrap().time, None);
}

// Original: "rejects frames that are not status events"
#[test]
fn parse_status_frame_rejects_non_status_events() {
    let frame = EventFrame {
        event: Some("pane_exited".to_string()),
        data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p1" })),
    };
    assert_eq!(parse_status_frame(&frame), None);
}

// Original: "rejects malformed payloads instead of throwing"
#[test]
fn parse_status_frame_rejects_malformed_payloads() {
    assert_eq!(
        parse_status_frame(&EventFrame {
            event: Some("pane.agent_status_changed".to_string()),
            data: Some(json!({ "pane_id": 7 })),
        }),
        None
    );
    assert_eq!(
        parse_status_frame(&EventFrame {
            event: Some("pane.agent_status_changed".to_string()),
            data: None,
        }),
        None
    );
    assert_eq!(parse_status_frame(&EventFrame::default()), None);
}

// ===========================================================================
// 2. parseStructureFrame (4 original tests)
// ===========================================================================

// Original: "parses a pane_exited frame into a pane-ended event"
#[test]
fn parse_structure_frame_parses_pane_exited() {
    let frame = EventFrame {
        event: Some("pane_exited".to_string()),
        data: Some(json!({ "type": "pane_exited", "pane_id": "w3M:p1", "workspace_id": "w3M" })),
    };
    assert_eq!(
        parse_structure_frame(&frame),
        Some(StructureEvent::PaneEnded {
            pane_id: "w3M:p1".to_string(),
        })
    );
}

// Original: "parses herdr-core's holder_lost frame into one event for the PC"
#[test]
fn parse_structure_frame_parses_holder_lost() {
    let frame = EventFrame {
        event: Some("server.holder_lost".to_string()),
        data: Some(json!({ "type": "holder_lost" })),
    };
    assert_eq!(
        parse_structure_frame(&frame),
        Some(StructureEvent::HolderLost)
    );
}

// Original: "parses pane_created and pane_closed into a structure-changed event"
#[test]
fn parse_structure_frame_parses_pane_created_and_pane_closed_and_scoped_close() {
    assert_eq!(
        parse_structure_frame(&created_frame("w2:p1", "unknown")),
        Some(StructureEvent::StructureChanged(StructureChange {
            created: Some(CreatedPane {
                pane_id: "w2:p1".to_string(),
                status: "unknown".to_string(),
            }),
            ..Default::default()
        }))
    );
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: Some("pane.created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "t4" })),
        }),
        Some(StructureEvent::StructureChanged(StructureChange::default()))
    );
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_created" })),
        }),
        Some(StructureEvent::StructureChanged(StructureChange::default()))
    );
    for t in ["tab_closed", "workspace_closed", "worktree_removed"] {
        assert_eq!(
            parse_structure_frame(&EventFrame {
                event: None,
                data: Some(json!({ "type": t, "workspace_id": "w2" })),
            }),
            Some(StructureEvent::StructureChanged(StructureChange {
                scoped_close: true,
                ..Default::default()
            }))
        );
    }
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p1" })),
        }),
        Some(StructureEvent::StructureChanged(StructureChange {
            closed: Some("w1:p1".to_string()),
            ..Default::default()
        }))
    );
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed" })),
        }),
        Some(StructureEvent::StructureChanged(StructureChange::default()))
    );
}

// Original: "rejects unknown or malformed frames"
#[test]
fn parse_structure_frame_rejects_unknown_or_malformed() {
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "unrecognized_event" })),
        }),
        None
    );
    assert_eq!(
        parse_structure_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": 42 })),
        }),
        None
    );
    assert_eq!(parse_structure_frame(&EventFrame::default()), None);
}

// ===========================================================================
// 3. parseFocusFrame (1 original test)
// ===========================================================================

// Original: "names the pane a focus lands on, from the live frame"
#[test]
fn parse_focus_frame_names_pane() {
    assert_eq!(
        parse_focus_frame(&EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(
                json!({ "pane_id": "w1A4:p1", "type": "pane_focused", "workspace_id": "w1A4" })
            ),
        }),
        Some("w1A4:p1".to_string())
    );
    assert_eq!(
        parse_focus_frame(&EventFrame {
            event: Some("tab_focused".to_string()),
            data: Some(
                json!({ "tab_id": "w1A4:t1", "type": "tab_focused", "workspace_id": "w1A4" })
            ),
        }),
        None
    );
    assert_eq!(
        parse_focus_frame(&EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_focused", "pane_id": 3 })),
        }),
        None
    );
    assert_eq!(parse_focus_frame(&EventFrame::default()), None);
}

// ===========================================================================
// 4. herdr liveness (3 original tests)
// ===========================================================================

fn watched() -> FakeHerdr {
    let mut cfg = FakeHerdr::default_config();
    cfg.watch_liveness = true;
    FakeHerdr::new(vec![], cfg, Some("herdr-a"))
}

// Original: "names the herdr that answers the lifecycle subscription, until it closes (#2257)"
#[test]
fn herdr_liveness_names_herdr_until_close() {
    let mut h = watched();
    assert!(h.log.live_said.is_empty());
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    assert_eq!(h.log.live_said, vec![Some("herdr-a".to_string())]);
    h.drop_sub(lc, "socket_error");
    assert_eq!(h.log.live_said, vec![Some("herdr-a".to_string()), None]);
    h.stop();
}

// Original: "names no herdr when its socket was replaced between the attempt and the answer (#2257)"
#[test]
fn herdr_liveness_names_no_herdr_when_socket_replaced() {
    let mut h = watched();
    h.liveness_identity = Some("herdr-b".to_string());
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    assert_eq!(h.log.live_said, vec![None]);
    h.stop();
}

// Original: "names none once the collector stops, whose own close reports none (#2257)"
#[test]
fn herdr_liveness_names_none_once_stopped() {
    let mut h = watched();
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    h.stop();
    assert_eq!(h.log.live_said, vec![Some("herdr-a".to_string()), None]);
}

// ===========================================================================
// 5. lifecycle invalidations (15 + 18 = 33 original tests)
// ===========================================================================

// Original: "tells when the lifecycle subscription is live, also when only a reopened one starts"
#[test]
fn lifecycle_tells_when_live_including_reopened() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    assert!(h.collector.is_ready());
    assert!(!h.collector.is_structure_ready());
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    assert!(h.collector.is_structure_ready());
    h.stop();

    let mut reopened = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    let lc1 = reopened.lifecycle().id;
    reopened.drop_sub(lc1, "events_lost");
    reopened.elapse(10);
    assert_eq!(reopened.lifecycles().len(), 2);
    assert!(!reopened.collector.is_structure_ready());
    let lc2 = reopened.lifecycle().id;
    reopened.start_sub(lc2);
    assert!(reopened.collector.is_structure_ready());
    reopened.stop();
}

// Original: "reports a tracked pane missing when the first lifecycle subscription starts"
#[test]
fn lifecycle_reports_tracked_pane_missing_when_first_lifecycle_starts() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    assert!(h.collector.is_ready());
    h.panes = vec![pane_of("w1:p2", "idle")];
    let eff = h.collector.track_pane("w1:p2", h.now_ms);
    h.process_effects(eff);
    h.elapse(0);
    h.panes = vec![];
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    h.elapse(0);
    assert_eq!(h.log.ended, vec!["w1:p2".to_string()]);
    h.stop();
}

// Original: "does not end a pane registered after a missing snapshot was requested"
#[test]
fn lifecycle_does_not_end_pane_registered_after_missing_snapshot_requested() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.auto_answer = false;
    // First snapshot is already in flight
    let eff = h.collector.track_pane("w1:p2", h.now_ms);
    h.process_effects(eff);
    // Answer first snapshot with empty panes
    h.panes = vec![];
    h.answer_all();
    // Second snapshot (pending from track_pane) returns w1:p2
    h.panes = vec![pane_of("w1:p2", "idle")];
    h.answer_all();
    assert!(h.log.ended.is_empty());
    h.stop();
}

// Original: "does not replay a tracked exit already delivered by the lifecycle stream"
#[test]
fn lifecycle_does_not_replay_tracked_exit_already_delivered() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    let eff = h.collector.track_pane("w1:p2", h.now_ms);
    h.process_effects(eff);
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p2" })),
        },
    );
    h.elapse(10);
    assert_eq!(h.log.ended, vec!["w1:p2".to_string()]);
    h.stop();
}

// Original: "cleans up a closed pane without ending it, and a closed tracked pane is not reported ended by a later snapshot"
#[test]
fn lifecycle_cleans_up_closed_pane_without_ending_it() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    let eff = h.collector.track_pane("w1:p2", h.now_ms);
    h.process_effects(eff);
    h.elapse(0);
    h.panes = vec![];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p2" })),
        },
    );
    h.elapse(10);
    assert_eq!(h.log.closed, vec!["w1:p1".to_string(), "w1:p2".to_string()]);
    assert!(h.log.ended.is_empty());
    h.stop();
}

// Original: "does not clean up again a pane whose close follows its exit, but does once its ID is registered anew"
#[test]
fn lifecycle_does_not_clean_up_close_after_exit_until_reregistered() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p1" })),
        },
    );
    assert_eq!(h.log.ended, vec!["w1:p1".to_string()]);
    assert!(h.log.closed.is_empty());

    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p2" })),
        },
    );
    let eff = h.collector.track_pane("w1:p2", h.now_ms);
    h.process_effects(eff);
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p2" })),
        },
    );
    assert_eq!(h.log.closed, vec!["w1:p2".to_string()]);
    h.stop();
}

// Original: "cleans up on close a pane a snapshot showed again after its exit, and once only one it no longer showed"
#[test]
fn lifecycle_cleans_up_on_close_pane_shown_again_after_exit() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p2" })),
        },
    );
    h.panes = vec![pane_of("w1:p1", "idle")];
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_created", "pane_id": "w1:p1" })),
        },
    );
    h.elapse(10);
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p2" })),
        },
    );
    assert_eq!(h.log.closed, vec!["w1:p1".to_string()]);
    h.stop();
}

// Original: it.each(types)("refreshes for %s") — 18 types
macro_rules! structure_refresh_test {
    ($fn_name:ident, $event_type:expr) => {
        #[test]
        fn $fn_name() {
            let res = parse_structure_frame(&EventFrame {
                event: Some($event_type.to_string()),
                data: Some(json!({ "type": $event_type })),
            });
            assert!(matches!(res, Some(StructureEvent::StructureChanged(_))));
        }
    };
}

structure_refresh_test!(refreshes_for_workspace_created, "workspace_created");
structure_refresh_test!(refreshes_for_workspace_updated, "workspace_updated");
structure_refresh_test!(
    refreshes_for_workspace_metadata_updated,
    "workspace_metadata_updated"
);
structure_refresh_test!(refreshes_for_workspace_renamed, "workspace_renamed");
structure_refresh_test!(refreshes_for_workspace_moved, "workspace_moved");
structure_refresh_test!(refreshes_for_workspace_reordered, "workspace_reordered");
structure_refresh_test!(refreshes_for_workspace_closed, "workspace_closed");
structure_refresh_test!(refreshes_for_worktree_created, "worktree_created");
structure_refresh_test!(refreshes_for_worktree_opened, "worktree_opened");
structure_refresh_test!(refreshes_for_worktree_removed, "worktree_removed");
structure_refresh_test!(refreshes_for_tab_created, "tab_created");
structure_refresh_test!(refreshes_for_tab_closed, "tab_closed");
structure_refresh_test!(refreshes_for_tab_renamed, "tab_renamed");
structure_refresh_test!(refreshes_for_tab_moved, "tab_moved");
structure_refresh_test!(refreshes_for_pane_created, "pane_created");
structure_refresh_test!(refreshes_for_pane_updated, "pane_updated");
structure_refresh_test!(refreshes_for_pane_moved, "pane_moved");
structure_refresh_test!(refreshes_for_layout_updated, "layout_updated");

// Original: "coalesces a lifecycle burst into one push and authoritative reconciliation"
#[test]
fn lifecycle_coalesces_burst_into_one_push_and_reconciliation() {
    let types = [
        "workspace_created",
        "workspace_updated",
        "workspace_metadata_updated",
        "workspace_renamed",
        "workspace_moved",
        "workspace_reordered",
        "workspace_closed",
        "worktree_created",
        "worktree_opened",
        "worktree_removed",
        "tab_created",
        "tab_closed",
        "tab_renamed",
        "tab_moved",
        "pane_created",
        "pane_updated",
        "pane_moved",
        "layout_updated",
    ];
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.elapse(0);
    let calls = h.snapshot_calls;
    let lc = h.lifecycle().id;
    let lc_types = h.lifecycle().types.clone();
    for t in types {
        let dotted = t.replacen('_', ".", 1);
        assert!(lc_types.contains(&dotted), "missing {dotted}");
        h.emit_sub(
            lc,
            &EventFrame {
                event: Some(t.to_string()),
                data: Some(json!({ "type": t })),
            },
        );
    }
    assert_eq!(h.log.structure, 0);
    h.elapse(10);
    assert_eq!(h.log.structure, 1);
    assert_eq!(h.snapshot_calls, calls + 1);
    h.stop();
}

// Original: "reads the panes again when a status event brings a new display_agent, and only then"
#[test]
fn lifecycle_reads_panes_again_when_display_agent_changes() {
    let mut h = FakeHerdr::new(
        vec![pane_with_display("w1:p1", "idle", "agent · working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(10);

    let line = |da: Option<&str>| -> EventFrame {
        let mut map = serde_json::Map::new();
        map.insert("pane_id".to_string(), json!("w1:p1"));
        map.insert("agent_status".to_string(), json!("idle"));
        map.insert("agent".to_string(), json!("claude"));
        if let Some(d) = da {
            map.insert("display_agent".to_string(), json!(d));
        }
        EventFrame {
            event: Some("pane.agent_status_changed".to_string()),
            data: Some(serde_json::Value::Object(map)),
        }
    };

    h.emit_sub(st, &line(Some("agent · working")));
    h.elapse(30);
    assert_eq!(h.log.structure, 0);

    h.emit_sub(st, &line(Some("needs a login · 8m ago")));
    h.elapse(10);
    assert_eq!(h.log.structure, 1);

    h.emit_sub(st, &line(None));
    h.elapse(10);
    assert_eq!(h.log.structure, 2);
    assert_eq!(
        h.log.statuses,
        vec!["w1:p1:idle", "w1:p1:idle", "w1:p1:idle"]
    );
    h.stop();
}

// Original: "reopens the full status set when pane.moved changes IDs without close/create"
#[test]
fn lifecycle_reopens_full_status_set_when_pane_moved_changes_ids() {
    let mut h = FakeHerdr::new(vec![], FakeHerdr::default_config(), None);
    h.auto_start_status = true;
    h.elapse(0);
    assert!(h.collector.is_ready());
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({ "type": "pane_created" })),
        },
    );
    h.elapse(20);
    let old_id = h.status().unwrap().id;
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1", "w1:p2"]);

    h.panes = vec![pane_of("w1:p2", "idle"), pane_of("w2:p1", "idle")];
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w1:p1",
                "pane": { "pane_id": "w2:p1", "agent_status": "idle" }
            })),
        },
    );
    h.elapse(20);
    assert!(
        h.subs
            .iter()
            .find(|s| s.id == old_id)
            .unwrap()
            .closed_by_collector
    );
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p2", "w2:p1"]);
    h.stop();
}

// Original: "tells a move to a new pane ID before the structure change, and no move that keeps the ID (#1503)"
#[test]
fn lifecycle_tells_move_to_new_id_before_structure_change() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.auto_start_all = true;
    h.elapse(10);
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w1:p1",
                "pane": { "pane_id": "w1:p1", "agent_status": "idle" }
            })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w1:p1",
                "pane": { "pane_id": "w2:p1", "agent_status": "idle" }
            })),
        },
    );
    assert_eq!(
        h.log.moves,
        vec!["w1:p1->w2:p1 idle after 0 structure changes".to_string()]
    );
    h.elapse(10);
    assert_eq!(h.log.structure, 1);
    h.stop();
}

// Original: "replays a completion when a working/blocked move overtakes the old-ID status event" (2 tests)
fn test_move_overtakes_old_id_status(status: &str) {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.auto_start_all = true;
    h.elapse(10);
    let old_id = h.status().unwrap().id;
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w1:p1",
                "pane": { "pane_id": "w2:p1", "agent_status": status, "agent": "claude" }
            })),
        },
    );
    h.emit_sub(old_id, &status_frame("w1:p1", status));
    h.panes = vec![pane_of("w2:p1", "idle")];
    h.elapse(30);
    assert_eq!(
        h.log.statuses,
        vec![
            format!("w1:p1:{status}"),
            format!("w2:p1:idle (was {status})"),
        ]
    );
    assert!(
        h.subs
            .iter()
            .find(|s| s.id == old_id)
            .unwrap()
            .closed_by_collector
    );
    assert_eq!(h.status().unwrap().pane_ids, vec!["w2:p1"]);
    h.stop();
}

#[test]
fn lifecycle_replays_completion_when_working_move_overtakes_old_id_status() {
    test_move_overtakes_old_id_status("working");
}

#[test]
fn lifecycle_replays_completion_when_blocked_move_overtakes_old_id_status() {
    test_move_overtakes_old_id_status("blocked");
}

// Original: "keeps a finished pane finished when a delayed same-ID move still says working"
#[test]
fn lifecycle_keeps_finished_pane_finished_on_delayed_same_id_move() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.auto_start_all = true;
    h.elapse(10);
    let st = h.status().unwrap().id;
    h.emit_sub(st, &status_frame("w1:p1", "working"));
    h.emit_sub(st, &status_frame("w1:p1", "idle"));
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: None,
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w1:p1",
                "pane": { "pane_id": "w1:p1", "agent_status": "working", "agent": "claude" }
            })),
        },
    );
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    h.elapse(30);
    let idle_count = h
        .log
        .statuses
        .iter()
        .filter(|e| e.starts_with("w1:p1:idle"))
        .count();
    assert_eq!(idle_count, 1);
    h.stop();
}

// Original: "replays a completion after a working pane moves and finishes before reconciliation"
#[test]
fn lifecycle_replays_completion_after_working_pane_moves_and_finishes() {
    let moved = EventFrame {
        event: Some("pane_moved".to_string()),
        data: Some(json!({
            "pane": {
                "agent": "codex",
                "agent_status": "working",
                "pane_id": "w6:p1",
            },
            "previous_pane_id": "w5:p1",
            "type": "pane_moved",
        })),
    };
    let mut h = FakeHerdr::new(
        vec![pane_of("w5:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.auto_start_all = true;
    h.elapse(10);
    let old_id = h.status().unwrap().id;
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &moved);
    h.panes = vec![pane_of("w6:p1", "idle")];
    h.elapse(30);
    assert_eq!(h.log.statuses, vec!["w6:p1:idle (was working)"]);
    assert!(
        h.subs
            .iter()
            .find(|s| s.id == old_id)
            .unwrap()
            .closed_by_collector
    );
    assert_eq!(h.status().unwrap().pane_ids, vec!["w6:p1"]);
    h.stop();
}

// ===========================================================================
// 6. a pane created while the collector listens (7 original tests)
// ===========================================================================

fn listening(panes: Vec<HerdrPane>) -> FakeHerdr {
    let mut h = FakeHerdr::new(panes, FakeHerdr::default_config(), None);
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h
}

// Original: "hands the status it began with to the first snapshot that reads it, once, and replays from that snapshot as for any pane"
#[test]
fn created_pane_hands_initial_status_once_and_replays_from_snapshot() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "working")];
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &created_frame("w2:p1", "unknown"));
    h.elapse(20);
    assert_eq!(h.log.created, vec!["w2:p1:unknown"]);

    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "unknown")];
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w2:p1:unknown (was working)"]);

    let eff = h.collector.refresh(h.now_ms);
    h.process_effects(eff);
    h.elapse(20);
    assert_eq!(h.log.created, vec!["w2:p1:unknown"]);
    h.stop();
}

// Original: "tells none from a snapshot asked for before a workspace or tab closed, nor from a later one"
#[test]
fn created_pane_tells_none_after_scoped_close() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &created_frame("w2:p1", "unknown"));
    h.auto_answer = false;
    h.elapse(20);
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("tab_closed".to_string()),
            data: Some(json!({ "type": "tab_closed", "tab_id": "w3:t1", "workspace_id": "w3" })),
        },
    );
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "blocked")];
    h.answer_all();
    h.elapse(20);
    h.answer_all();
    h.elapse(20);
    assert!(h.log.baselines > 2);
    assert!(h.log.created.is_empty());
    h.stop();
}

// Original: "keeps it past a snapshot asked for before its creation was read"
#[test]
fn created_pane_keeps_past_snapshot_asked_before_creation() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    h.auto_answer = false;
    let eff = h.collector.refresh(h.now_ms);
    h.process_effects(eff);
    h.elapse(0);
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &created_frame("w2:p1", "unknown"));
    h.answer_all();
    h.elapse(20);
    assert!(h.log.created.is_empty());
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "blocked")];
    h.answer_all();
    h.elapse(20);
    assert_eq!(h.log.created, vec!["w2:p1:unknown"]);
    h.stop();
}

// Original: "hands nothing for one that closed, exited or moved away first, even listed by a snapshot asked for before, nor for a pane a snapshot already read"
#[test]
fn created_pane_hands_nothing_for_closed_exited_moved_or_existing() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    h.auto_answer = false;
    let lc = h.lifecycle().id;
    for id in ["w2:p1", "w3:p1", "w4:p1", "w1:p1"] {
        h.emit_sub(lc, &created_frame(id, "unknown"));
    }
    h.elapse(20);
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_closed".to_string()),
            data: Some(json!({ "type": "pane_closed", "pane_id": "w2:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_exited".to_string()),
            data: Some(json!({ "type": "pane_exited", "pane_id": "w3:p1" })),
        },
    );
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_moved".to_string()),
            data: Some(json!({
                "type": "pane_moved",
                "previous_pane_id": "w4:p1",
                "pane": { "pane_id": "w5:p1", "agent_status": "blocked" }
            })),
        },
    );
    h.panes = ["w1:p1", "w2:p1", "w3:p1", "w4:p1"]
        .iter()
        .map(|id| pane_of(id, "blocked"))
        .collect();
    h.answer_all();
    h.elapse(20);
    assert!(h.log.created.is_empty());

    h.panes = ["w1:p1", "w2:p1", "w3:p1", "w5:p1"]
        .iter()
        .map(|id| pane_of(id, "blocked"))
        .collect();
    h.answer_all();
    h.elapse(20);
    assert!(h.log.baselines > 2);
    assert!(h.log.created.is_empty());
    h.stop();
}

// Original: "forgets it when the lifecycle subscription closes: a herdr started again lists another pane under the same ID"
#[test]
fn created_pane_forgets_when_lifecycle_closes() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    h.auto_answer = false;
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &created_frame("w2:p1", "unknown"));
    h.elapse(20);
    h.drop_sub(lc, "socket_error");
    h.elapse(20);
    let lc2 = h.lifecycle().id;
    h.start_sub(lc2);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "blocked")];
    h.answer_all();
    h.elapse(20);
    h.answer_all();
    h.elapse(20);
    assert!(h.log.baselines > 2);
    assert!(h.log.created.is_empty());
    h.stop();
}

// Original: "pairs no creation frame read after the lifecycle connection came back with a snapshot asked for before it was lost"
#[test]
fn created_pane_pairs_no_creation_after_reconnect_with_earlier_snapshot() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    h.auto_answer = false;
    let eff = h.collector.refresh(h.now_ms);
    h.process_effects(eff);
    h.elapse(0);
    let lc = h.lifecycle().id;
    h.drop_sub(lc, "socket_error");
    h.elapse(20);
    let lc2 = h.lifecycle().id;
    h.start_sub(lc2);
    h.emit_sub(lc2, &created_frame("w2:p1", "unknown"));
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "blocked")];
    h.answer_all();
    h.elapse(20);
    assert!(h.log.created.is_empty());
    h.stop();
}

// Original: "forgets it once a snapshot asked for after its creation was read does not list it"
#[test]
fn created_pane_forgets_once_subsequent_snapshot_omits_it() {
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    let lc = h.lifecycle().id;
    h.emit_sub(lc, &created_frame("w2:p1", "unknown"));
    h.elapse(20);
    assert!(h.log.created.is_empty());
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "blocked")];
    let eff = h.collector.refresh(h.now_ms);
    h.process_effects(eff);
    h.elapse(20);
    assert!(h.log.created.is_empty());
    h.stop();
}

// ===========================================================================
// 7. startStatusCollector recovery (22 original tests)
// ===========================================================================

// Original: "snapshots again once the status subscription has started, without resyncing"
#[test]
fn recovery_snapshots_again_on_status_start_without_resyncing() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1"]);
    assert_eq!(h.snapshot_calls, 1);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    assert_eq!(h.snapshot_calls, 2);
    assert!(h.log.resyncs.is_empty());
    h.stop();
}

// Original: "tells a status that changed while the subscription was reopened for another pane set"
#[test]
fn recovery_tells_status_changed_while_reopening_for_another_pane_set() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let first = h.status().unwrap().id;
    h.start_sub(first);
    h.elapse(20);

    h.panes = vec![pane_of("w1:p1", "working"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    let second = h.status().unwrap().id;
    assert_ne!(second, first);
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1", "w2:p1"]);

    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    assert!(h.log.statuses.is_empty());
    h.log.order.clear();
    h.start_sub(second);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p1:idle (was working)"]);
    assert!(h.log.resyncs.is_empty());
    assert_eq!(
        h.log.order,
        vec!["w1:p1:idle", "reconciled w1:p1:idle w2:p1:idle"]
    );

    h.auto_answer = false;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_closed".to_string()),
            data: Some(json!({ "type": "pane_closed" })),
        },
    );
    h.elapse(20);
    h.log.order.clear();
    h.emit_sub(second, &status_frame("w1:p1", "working"));
    h.answer_all();
    h.elapse(0);
    assert_eq!(
        h.log.statuses,
        vec!["w1:p1:idle (was working)", "w1:p1:working"]
    );
    assert_eq!(h.log.order, vec!["w1:p1:working", "reconciled w2:p1:idle"]);
    h.stop();
}

// Original: "tells a change that fell into a subscription herdr refused for a pane that had gone"
#[test]
fn recovery_tells_change_after_refused_subscription() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w9:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    h.panes = vec![pane_of("w1:p1", "idle")];
    let st1 = h.status().unwrap().id;
    h.drop_sub(st1, "pane_not_found");
    h.elapse(0);
    let reopened = h.status().unwrap().id;
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1"]);
    h.start_sub(reopened);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p1:idle (was working)"]);
    assert!(h.log.resyncs.is_empty());
    h.stop();
}

// Original: "tells nothing from a snapshot that follows no gap, nor a finish herdr reads two ways"
#[test]
fn recovery_tells_nothing_from_snapshot_following_no_gap() {
    let mut cfg = FakeHerdr::default_config();
    cfg.backstop_ms = 15;
    let mut h = FakeHerdr::new(vec![pane_of("w1:p1", "working")], cfg, None);
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.emit_sub(st, &status_frame("w1:p1", "done"));
    h.panes = vec![pane_of("w1:p1", "idle")];
    h.elapse(40);
    assert!(h.snapshot_calls > 2);
    assert_eq!(h.log.statuses, vec!["w1:p1:done"]);

    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(30);
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p1:done", "w1:p1:idle (was done)"]);
    h.stop();
}

// Original: "tells what the snapshot that closes the subscription already shows: the event for it is lost with the connection"
#[test]
fn recovery_tells_what_closing_snapshot_already_shows() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![pane_of("w1:p1", "unknown"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p1:unknown (was working)"]);
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p1:unknown (was working)"]);
    h.stop();
}

// Original: "lets an event that was on its way outrank the snapshot that overtook it"
#[test]
fn recovery_lets_in_flight_event_outrank_overtaking_snapshot() {
    let mut cfg = FakeHerdr::default_config();
    cfg.replay_settle_ms = 40;
    let mut h = FakeHerdr::new(vec![pane_of("w1:p1", "blocked")], cfg, None);
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![pane_of("w1:p1", "blocked"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(70);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    let live = h.status().unwrap().id;
    h.start_sub(live);
    h.elapse(10);
    h.emit_sub(live, &status_frame("w1:p1", "working"));
    h.emit_sub(live, &status_frame("w1:p1", "idle"));
    h.elapse(60);
    assert_eq!(h.log.statuses, vec!["w1:p1:working", "w1:p1:idle"]);
    h.stop();
}

// Original: "tells nothing of a pane closed, or once the subscription is lost, while a replay waits"
#[test]
fn recovery_tells_nothing_when_pane_closed_or_sub_lost_during_replay_wait() {
    let mut cfg = FakeHerdr::default_config();
    cfg.replay_settle_ms = 40;
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        cfg.clone(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![
        pane_of("w1:p1", "working"),
        pane_of("w1:p2", "working"),
        pane_of("w2:p1", "idle"),
    ];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(70);
    h.panes = vec![
        pane_of("w1:p1", "idle"),
        pane_of("w1:p2", "idle"),
        pane_of("w2:p1", "idle"),
    ];
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(10);
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_closed".to_string()),
            data: Some(json!({ "type": "pane_closed", "pane_id": "w1:p1" })),
        },
    );
    h.elapse(60);
    assert_eq!(h.log.statuses, vec!["w1:p2:idle (was working)"]);
    h.stop();

    // Part 2: subscription lost while replay waits
    let mut lost = FakeHerdr::new(vec![pane_of("w1:p1", "working")], cfg, None);
    lost.elapse(0);
    let s1 = lost.status().unwrap().id;
    lost.start_sub(s1);
    lost.elapse(20);
    lost.panes = vec![pane_of("w1:p1", "working"), pane_of("w2:p1", "idle")];
    let lc2 = lost.lifecycle().id;
    lost.emit_sub(
        lc2,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    lost.elapse(70);
    lost.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    let s2 = lost.status().unwrap().id;
    lost.start_sub(s2);
    lost.elapse(10);
    lost.drop_sub(s2, "events_lost");
    lost.elapse(60);
    assert!(lost.log.statuses.is_empty());
    lost.stop();
}

// Original: "leaves out of the replay a pane that ended or came to the front while the snapshot was on its way"
#[test]
fn recovery_leaves_out_pane_ended_or_focused_during_snapshot() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![
        pane_of("w1:p1", "working"),
        pane_of("w1:p2", "working"),
        pane_of("w2:p1", "idle"),
    ];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    h.panes = vec![
        pane_of("w1:p1", "idle"),
        pane_of("w1:p2", "idle"),
        pane_of("w2:p1", "idle"),
    ];
    h.auto_answer = false;
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(20);
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_exited".to_string()),
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p1" })),
        },
    );
    let focus_id = h.focus().id;
    h.emit_sub(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p2" })),
        },
    );
    h.answer_all();
    h.elapse(0);
    assert!(h.log.statuses.is_empty());
    h.stop();
}

// Original: "forgets what a pane was heard as once it came to the front, and recovers silently when a snapshot fails in a gap"
#[test]
fn recovery_forgets_focused_pane_and_recovers_silently_on_snapshot_failure() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    let focus_id = h.focus().id;
    h.emit_sub(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p1" })),
        },
    );
    h.panes = vec![
        pane_of("w1:p1", "working"),
        pane_of("w1:p2", "working"),
        pane_of("w2:p1", "idle"),
    ];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    h.panes = vec![
        pane_of("w1:p1", "working"),
        pane_of("w1:p2", "idle"),
        pane_of("w2:p1", "idle"),
    ];
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(20);
    assert_eq!(h.log.statuses, vec!["w1:p2:idle (was working)"]);
    h.stop();

    // Part 2: snapshot fails in a gap -> recovers silently via resync
    let mut broken = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    broken.elapse(0);
    let b1 = broken.status().unwrap().id;
    broken.start_sub(b1);
    broken.elapse(20);
    broken.panes = vec![pane_of("w1:p1", "working"), pane_of("w2:p1", "idle")];
    let blc = broken.lifecycle().id;
    broken.emit_sub(
        blc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    broken.elapse(20);
    broken.failing_snapshot = true;
    let b2 = broken.status().unwrap().id;
    broken.start_sub(b2);
    broken.elapse(20);
    broken.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    broken.failing_snapshot = false;
    broken.elapse(30);
    assert!(broken.log.statuses.is_empty());
    assert_eq!(broken.log.resyncs.len(), 1);
    broken.stop();
}

// Original: "still tells the finish of work that was brought to the front while it went on"
#[test]
fn recovery_still_tells_finish_of_working_pane_brought_to_front() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    let focus_id = h.focus().id;
    h.emit_sub(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p1" })),
        },
    );
    h.panes = vec![pane_of("w1:p1", "working"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(30);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(30);
    assert_eq!(h.log.statuses, vec!["w1:p1:idle (was working)"]);
    h.stop();
}

// Original: "reads an event still on its way before it closes the connection, also when the snapshot shows nothing to replay"
#[test]
fn recovery_reads_in_flight_event_before_closing_connection() {
    let mut cfg = FakeHerdr::default_config();
    cfg.replay_settle_ms = 40;
    let mut h = FakeHerdr::new(vec![pane_of("w1:p1", "working")], cfg, None);
    h.elapse(0);
    let live = h.status().unwrap().id;
    h.start_sub(live);
    h.elapse(20);
    let focus_id = h.focus().id;
    h.emit_sub(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p1" })),
        },
    );
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    assert!(
        !h.subs
            .iter()
            .find(|s| s.id == live)
            .unwrap()
            .closed_by_collector
    );
    h.emit_sub(live, &status_frame("w1:p1", "idle"));
    h.elapse(60);
    assert!(
        h.subs
            .iter()
            .find(|s| s.id == live)
            .unwrap()
            .closed_by_collector
    );
    assert_eq!(h.log.statuses, vec!["w1:p1:idle"]);
    h.stop();
}

// Original: "recovers without telling when the reopened subscription could not connect"
#[test]
fn recovery_recovers_without_telling_when_reopened_could_not_connect() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![pane_of("w1:p1", "working"), pane_of("w2:p1", "idle")];
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_created".to_string()),
            data: Some(json!({ "type": "pane_created", "pane_id": "w2:p1" })),
        },
    );
    h.elapse(20);
    let st2 = h.status().unwrap().id;
    h.drop_sub(st2, "connect_failed");
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w2:p1", "idle")];
    h.elapse(0);
    let st3 = h.status().unwrap().id;
    h.start_sub(st3);
    h.elapse(20);
    assert!(h.log.statuses.is_empty());
    assert_eq!(h.log.resyncs.len(), 1);
    h.stop();
}

// Original: "resubscribes after events_lost and resyncs from a snapshot taken after the start"
#[test]
fn recovery_resubscribes_after_events_lost_and_resyncs() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let lost = h.status().unwrap().id;
    h.start_sub(lost);
    h.elapse(20);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "blocked")];
    h.drop_sub(lost, "events_lost");
    h.elapse(0);
    let reopened = h.status().unwrap().id;
    assert_ne!(reopened, lost);
    assert!(h.log.resyncs.is_empty());
    let before = h.snapshot_calls;
    h.start_sub(reopened);
    h.elapse(20);
    assert_eq!(h.snapshot_calls, before + 1);
    assert_eq!(
        h.log.resyncs,
        vec![(vec!["w1:p1".to_string(), "w1:p2".to_string()], vec![])]
    );
    assert_eq!(h.log.structure, 1);
    h.stop();
}

// Original: "measures a display_agent event after a recovery against the line the resync showed"
#[test]
fn recovery_measures_display_agent_after_recovery_against_resync() {
    let mut h = FakeHerdr::new(
        vec![pane_with_display("w1:p1", "idle", "A")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let lost = h.status().unwrap().id;
    h.start_sub(lost);
    h.elapse(20);
    assert!(h.log.baselines >= 2);
    h.panes = vec![pane_with_display("w1:p1", "idle", "B")];
    h.drop_sub(lost, "events_lost");
    h.elapse(0);
    let st2 = h.status().unwrap().id;
    assert_ne!(st2, lost);
    h.start_sub(st2);
    h.elapse(20);
    assert_eq!(h.log.structure, 1);
    h.panes = vec![pane_with_display("w1:p1", "idle", "A")];
    h.emit_sub(
        st2,
        &EventFrame {
            event: Some("pane.agent_status_changed".to_string()),
            data: Some(json!({
                "pane_id": "w1:p1",
                "agent_status": "idle",
                "agent": "claude",
                "display_agent": "A",
            })),
        },
    );
    h.elapse(20);
    assert_eq!(h.log.structure, 2);
    h.stop();
}

// Original: "still resyncs a pane that only came to the front while the recovery snapshot was on its way"
#[test]
fn recovery_still_resyncs_pane_focused_during_recovery_snapshot() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    h.drop_sub(st, "events_lost");
    h.elapse(0);
    h.auto_answer = false;
    let st2 = h.status().unwrap().id;
    h.start_sub(st2);
    h.elapse(0);
    let focus_id = h.focus().id;
    h.emit_sub(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p1" })),
        },
    );
    let lc = h.lifecycle().id;
    h.emit_sub(
        lc,
        &EventFrame {
            event: Some("pane_exited".to_string()),
            data: Some(json!({ "type": "pane_exited", "pane_id": "w1:p2" })),
        },
    );
    h.answer_all();
    h.elapse(20);
    assert_eq!(
        h.log.resyncs,
        vec![(
            vec!["w1:p1".to_string(), "w1:p2".to_string()],
            vec!["w1:p2".to_string()],
        )]
    );
    h.stop();
}

// Original: "leaves out of the resync a pane whose event arrived while the snapshot was on its way"
#[test]
fn recovery_leaves_out_of_resync_pane_with_event_during_snapshot() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working"), pane_of("w1:p2", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.drop_sub(st, "events_lost");
    h.elapse(0);
    h.auto_answer = false;
    let reopened = h.status().unwrap().id;
    h.start_sub(reopened);
    h.elapse(20);
    h.emit_sub(reopened, &status_frame("w1:p2", "idle"));
    h.answer_all();
    h.elapse(0);
    assert_eq!(h.log.statuses, vec!["w1:p2:idle"]);
    assert_eq!(
        h.log.resyncs,
        vec![(
            vec!["w1:p1".to_string(), "w1:p2".to_string()],
            vec!["w1:p2".to_string()],
        )]
    );
    h.stop();
}

// Original: "tells a structure change when the lifecycle subscription comes back, not on its first start"
#[test]
fn recovery_tells_structure_change_on_lifecycle_restart_not_first_start() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let lc1 = h.lifecycle().id;
    h.start_sub(lc1);
    h.elapse(20);
    assert_eq!(h.log.structure, 0);
    let calls = h.snapshot_calls;
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    h.drop_sub(lc1, "events_lost");
    h.elapse(10);
    assert_eq!(h.lifecycles().len(), 2);
    let lc2 = h.lifecycle().id;
    h.start_sub(lc2);
    h.elapse(20);
    assert_eq!(h.log.structure, 1);
    assert!(h.snapshot_calls > calls);
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1", "w1:p2"]);
    h.stop();
}

// Original: "reads the panes again on the lifecycle subscription's first start: a pane made before it started sends no creation frame"
#[test]
fn recovery_reads_panes_again_on_lifecycle_first_start() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1"]);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    h.elapse(20);
    assert_eq!(h.status().unwrap().pane_ids, vec!["w1:p1", "w1:p2"]);
    assert_eq!(h.log.structure, 0);
    h.stop();
}

// Original: "backs off while a subscription keeps closing before it starts, and resets once one starts"
#[test]
fn recovery_backs_off_and_resets_on_start() {
    let mut cfg = FakeHerdr::default_config();
    cfg.reconnect_min_ms = 20;
    cfg.reconnect_max_ms = 160;
    let (collector, init) = StatusCollector::new(cfg, 1000, None);
    let mut h = FakeHerdr {
        collector,
        now_ms: 1000,
        panes: vec![],
        subs: Vec::new(),
        timers: Vec::new(),
        backstop_interval: None,
        pending_snapshots: Vec::new(),
        snapshot_calls: 0,
        auto_answer: true,
        auto_start_status: false,
        auto_start_all: false,
        failing_snapshot: false,
        liveness_identity: None,
        log: Log::default(),
    };
    h.process_effects(init);

    let delays = [20u64, 40, 80, 160, 160];
    for delay in delays {
        let lc = h.lifecycle().id;
        h.drop_sub(lc, "connect_failed");
        let count = h.lifecycles().len();
        h.elapse(delay - 1);
        assert_eq!(h.lifecycles().len(), count);
        h.elapse(1);
        assert_eq!(h.lifecycles().len(), count + 1);
    }
    let lc = h.lifecycle().id;
    h.start_sub(lc);
    h.drop_sub(lc, "events_lost");
    let count = h.lifecycles().len();
    h.elapse(19);
    assert_eq!(h.lifecycles().len(), count);
    h.elapse(1);
    assert_eq!(h.lifecycles().len(), count + 1);
    h.stop();
}

// Original: "does not let a snapshot asked for a subscription that closed meanwhile end the recovery"
#[test]
fn recovery_does_not_let_stale_snapshot_end_recovery() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st1 = h.status().unwrap().id;
    h.start_sub(st1);
    h.elapse(20);
    h.drop_sub(st1, "events_lost");
    h.elapse(0);
    h.auto_answer = false;
    let second = h.status().unwrap().id;
    h.start_sub(second);
    h.elapse(20);
    h.drop_sub(second, "events_lost");
    h.elapse(0);
    h.panes = vec![pane_of("w1:p1", "idle")];
    h.answer_all();
    h.elapse(10);
    assert!(h.log.resyncs.is_empty());
    let third = h.status().unwrap().id;
    assert_ne!(third, second);
    h.start_sub(third);
    for _ in 0..4 {
        h.elapse(5);
        h.answer_all();
    }
    h.elapse(10);
    assert_eq!(h.log.resyncs, vec![(vec!["w1:p1".to_string()], vec![])]);
    h.stop();
}

// Original: "reconciles when a lifecycle retry starts although the first attempt never did"
#[test]
fn recovery_reconciles_when_lifecycle_retry_starts() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "idle")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    h.panes = vec![pane_of("w1:p1", "idle"), pane_of("w1:p2", "idle")];
    let lc1 = h.lifecycle().id;
    h.drop_sub(lc1, "connect_failed");
    h.elapse(10);
    let calls = h.snapshot_calls;
    let lc2 = h.lifecycle().id;
    h.start_sub(lc2);
    h.elapse(20);
    assert_eq!(h.log.structure, 1);
    assert!(h.snapshot_calls > calls);
    h.stop();
}

// Original: "does nothing more once stopped, even mid-recovery"
#[test]
fn recovery_does_nothing_more_once_stopped() {
    let mut h = FakeHerdr::new(
        vec![pane_of("w1:p1", "working")],
        FakeHerdr::default_config(),
        None,
    );
    h.elapse(0);
    let st = h.status().unwrap().id;
    h.start_sub(st);
    h.elapse(20);
    h.drop_sub(st, "events_lost");
    let lc = h.lifecycle().id;
    h.drop_sub(lc, "events_lost");
    h.stop();
    let subs_count = h.subs.len();
    h.elapse(60);
    assert_eq!(h.subs.len(), subs_count);
    assert!(h.log.resyncs.is_empty());
}

// Extra mutation-killing test: holder_lost, passing focus, and watch_focus=false
#[test]
fn holder_lost_passing_focus_and_disabled_focus_channel() {
    let mut cfg = FakeHerdr::default_config();
    cfg.watch_focus = false;
    let mut h_no_focus = FakeHerdr::new(vec![], cfg, None);
    assert!(h_no_focus.collector.is_focus_ready());
    let lc = h_no_focus.lifecycle().id;
    h_no_focus.emit_sub(
        lc,
        &EventFrame {
            event: Some("server.holder_lost".to_string()),
            data: Some(json!({ "type": "holder_lost" })),
        },
    );
    assert_eq!(h_no_focus.log.holder_lost, 1);
    h_no_focus.stop();

    // Passing focus must NOT clear heard status or bump focused_at
    let mut h = listening(vec![pane_of("w1:p1", "idle")]);
    let focus_id = h.focus().id;
    let eff = h.collector.on_sub_event(
        focus_id,
        &EventFrame {
            event: Some("pane_focused".to_string()),
            data: Some(json!({ "type": "pane_focused", "pane_id": "w1:p1" })),
        },
        true,
    );
    h.process_effects(eff);
    assert_eq!(h.log.focus_events, vec![("w1:p1".to_string(), true)]);
    let _unused = BTreeMap::<String, u64>::new();
    h.stop();
}
