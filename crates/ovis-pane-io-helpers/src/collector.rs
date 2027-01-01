//! Port of `work/ovis/server/collector.ts` with pure frame parsers and a deterministic
//! event-driven `StatusCollector` state machine.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::http::is_count;
use crate::types::{CoreStatusTime, EventFrame, HerdrPane, TabInfo};

pub const RECONNECT_MIN_MS: u64 = 250;
pub const RECONNECT_MAX_MS: u64 = 5_000;
pub const BACKSTOP_INTERVAL_MS: u64 = 60_000;
pub const RECONCILE_DEBOUNCE_MS: u64 = 500;
pub const SNAPSHOT_RETRY_MS: u64 = 5_000;
pub const REPLAY_SETTLE_MS: u64 = 150;

pub const STRUCTURE_SUBSCRIPTION_TYPES: &[&str] = &[
    "workspace.created",
    "workspace.updated",
    "workspace.metadata_updated",
    "workspace.renamed",
    "workspace.moved",
    "workspace.reordered",
    "workspace.closed",
    "worktree.created",
    "worktree.opened",
    "worktree.removed",
    "tab.created",
    "tab.closed",
    "tab.renamed",
    "tab.moved",
    "pane.created",
    "pane.closed",
    "pane.exited",
    "pane.updated",
    "pane.moved",
    "layout.updated",
];

/// Parsed `pane.agent_status_changed` frame (`parseStatusFrame`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedStatusFrame {
    pub pane_id: String,
    pub status: String,
    pub agent: Option<String>,
    pub display_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<CoreStatusTime>,
}

/// Mirrors `parseStatusFrame(frame)` in `server/collector.ts`.
#[must_use]
pub fn parse_status_frame(frame: &EventFrame) -> Option<ParsedStatusFrame> {
    if frame.event.as_deref() != Some("pane.agent_status_changed") {
        return None;
    }
    let data = frame.data.as_ref()?.as_object()?;
    let pane_id = data.get("pane_id")?.as_str()?.to_string();
    let status = data.get("agent_status")?.as_str()?.to_string();
    let agent = data.get("agent").and_then(|v| v.as_str()).map(String::from);
    let display_agent = data
        .get("display_agent")
        .and_then(|v| v.as_str())
        .map(String::from);
    let time = data
        .get("core_status_time")
        .and_then(|v| v.as_object())
        .and_then(|obj| {
            let state = obj.get("state")?.as_str()?;
            if !matches!(state, "working" | "blocked" | "idle" | "done") {
                return None;
            }
            let status_ms_val = obj.get("status_ms")?;
            if !is_count(status_ms_val) {
                return None;
            }
            let status_ms = status_ms_val
                .as_u64()
                .or_else(|| status_ms_val.as_f64().map(|f| f as u64))?;
            Some(CoreStatusTime {
                state: state.to_string(),
                status_ms,
            })
        });
    Some(ParsedStatusFrame {
        pane_id,
        status,
        agent,
        display_agent,
        time,
    })
}

/// Moved pane payload inside `StructureEvent::StructureChanged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedPane {
    pub previous_pane_id: String,
    pub pane_id: String,
    pub status: String,
    pub agent: Option<String>,
}

/// Created pane payload inside `StructureEvent::StructureChanged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedPane {
    pub pane_id: String,
    pub status: String,
}

/// Details for `StructureEvent::StructureChanged`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructureChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<MovedPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<CreatedPane>,
    #[serde(default)]
    pub scoped_close: bool,
}

/// Mirrors `StructureEvent` in `server/collector.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StructureEvent {
    PaneEnded { pane_id: String },
    HolderLost,
    StructureChanged(StructureChange),
}

/// Mirrors `parseFocusFrame(frame)` in `server/collector.ts`.
#[must_use]
pub fn parse_focus_frame(frame: &EventFrame) -> Option<String> {
    let data = frame.data.as_ref()?.as_object()?;
    if data.get("type").and_then(|v| v.as_str()) != Some("pane_focused") {
        return None;
    }
    data.get("pane_id")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Mirrors `parseStructureFrame(frame)` in `server/collector.ts`.
#[must_use]
pub fn parse_structure_frame(frame: &EventFrame) -> Option<StructureEvent> {
    let data = frame.data.as_ref()?.as_object()?;
    let event_type = data.get("type").and_then(|v| v.as_str())?;
    match event_type {
        "pane_exited" => {
            let pane_id = data.get("pane_id").and_then(|v| v.as_str())?;
            Some(StructureEvent::PaneEnded {
                pane_id: pane_id.to_string(),
            })
        }
        "holder_lost" => Some(StructureEvent::HolderLost),
        "pane_closed" => {
            let closed = data
                .get("pane_id")
                .and_then(|v| v.as_str())
                .map(String::from);
            Some(StructureEvent::StructureChanged(StructureChange {
                closed,
                ..Default::default()
            }))
        }
        "pane_moved" => {
            let previous_pane_id = data.get("previous_pane_id").and_then(|v| v.as_str());
            let pane = data.get("pane").and_then(|v| v.as_object());
            let pane_id = pane.and_then(|p| p.get("pane_id")).and_then(|v| v.as_str());
            let status = pane
                .and_then(|p| p.get("agent_status"))
                .and_then(|v| v.as_str());
            let moved = match (previous_pane_id, pane_id, status) {
                (Some(prev), Some(id), Some(st)) => {
                    let agent = pane
                        .and_then(|p| p.get("agent"))
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    Some(MovedPane {
                        previous_pane_id: prev.to_string(),
                        pane_id: id.to_string(),
                        status: st.to_string(),
                        agent,
                    })
                }
                _ => None,
            };
            Some(StructureEvent::StructureChanged(StructureChange {
                moved,
                ..Default::default()
            }))
        }
        "pane_created" => {
            let pane = data.get("pane").and_then(|v| v.as_object());
            let pane_id = pane.and_then(|p| p.get("pane_id")).and_then(|v| v.as_str());
            let status = pane
                .and_then(|p| p.get("agent_status"))
                .and_then(|v| v.as_str());
            let created = match (pane_id, status) {
                (Some(id), Some(st)) => Some(CreatedPane {
                    pane_id: id.to_string(),
                    status: st.to_string(),
                }),
                _ => None,
            };
            Some(StructureEvent::StructureChanged(StructureChange {
                created,
                ..Default::default()
            }))
        }
        "pane_updated"
        | "workspace_created"
        | "workspace_updated"
        | "workspace_metadata_updated"
        | "workspace_renamed"
        | "workspace_moved"
        | "workspace_reordered"
        | "worktree_created"
        | "worktree_opened"
        | "tab_created"
        | "tab_renamed"
        | "tab_moved"
        | "layout_updated" => Some(StructureEvent::StructureChanged(StructureChange::default())),
        "workspace_closed" | "worktree_removed" | "tab_closed" => {
            Some(StructureEvent::StructureChanged(StructureChange {
                scoped_close: true,
                ..Default::default()
            }))
        }
        _ => None,
    }
}

/// Configuration for `StatusCollector`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectorConfig {
    pub reconnect_min_ms: u64,
    pub reconnect_max_ms: u64,
    pub backstop_ms: u64,
    pub debounce_ms: u64,
    pub snapshot_retry_ms: u64,
    pub replay_settle_ms: u64,
    pub watch_focus: bool,
    pub watch_liveness: bool,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            reconnect_min_ms: RECONNECT_MIN_MS,
            reconnect_max_ms: RECONNECT_MAX_MS,
            backstop_ms: BACKSTOP_INTERVAL_MS,
            debounce_ms: RECONCILE_DEBOUNCE_MS,
            snapshot_retry_ms: SNAPSHOT_RETRY_MS,
            replay_settle_ms: REPLAY_SETTLE_MS,
            watch_focus: true,
            watch_liveness: false,
        }
    }
}

/// Unique identifier for a subscription opened by `StatusCollector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubId(pub u64);

/// Subscription channel kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubscriptionKind {
    Lifecycle,
    Focus,
    Status { generation: u64 },
}

/// Wire subscription entry sent to `events.subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionSpec {
    #[serde(rename = "type")]
    pub sub_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

/// Logical timer kind scheduled by `StatusCollector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimerKind {
    LifecycleRetry,
    FocusRetry,
    ReconcileRetry,
    StructureDebounce,
    Backstop,
    ReplaySettle { reconcile_id: u64 },
}

/// Replay metadata passed to `OnStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayInfo {
    pub before: String,
    pub agent: Option<String>,
    pub asked_at: Option<u64>,
}

/// Snapshot payload returned to `StatusCollector::on_snapshot_ok`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotData {
    pub panes: Vec<HerdrPane>,
    #[serde(default)]
    pub tabs: Vec<TabInfo>,
}

/// Side-effect emitted by `StatusCollector` transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectorEffect {
    Subscribe {
        id: SubId,
        kind: SubscriptionKind,
        subscriptions: Vec<SubscriptionSpec>,
    },
    CloseSubscription {
        id: SubId,
    },
    RequestSnapshot {
        id: u64,
    },
    SetTimer {
        kind: TimerKind,
        delay_ms: u64,
    },
    ClearTimer {
        kind: TimerKind,
    },
    SetInterval {
        kind: TimerKind,
        interval_ms: u64,
    },
    ClearInterval {
        kind: TimerKind,
    },
    OnStatus {
        pane_id: String,
        status: String,
        agent: Option<String>,
        replay: Option<ReplayInfo>,
        time: Option<CoreStatusTime>,
    },
    OnBaseline {
        panes: Vec<HerdrPane>,
        newer: BTreeSet<String>,
        asked_at: u64,
        created: IndexMap<String, String>,
        tabs: Vec<TabInfo>,
    },
    OnResync {
        panes: Vec<HerdrPane>,
        newer: BTreeSet<String>,
        asked_at: u64,
    },
    OnReconciled {
        panes: Vec<HerdrPane>,
    },
    OnPaneEnded {
        pane_id: String,
    },
    OnPaneClosed {
        pane_id: String,
    },
    OnPaneMoved {
        previous_pane_id: String,
        pane_id: String,
        status: String,
    },
    OnHolderLost,
    OnStructureChange,
    OnHerdrLiveChange {
        identity: Option<String>,
    },
    OnFocus {
        pane_id: String,
        passing: bool,
    },
}

#[derive(Debug, Clone)]
struct HeardState {
    status: String,
    agent: Option<String>,
}

#[derive(Debug, Clone)]
struct BornState {
    status: String,
    seq: u64,
}

#[derive(Debug, Clone)]
struct ResilientSubState {
    retry_timer_kind: TimerKind,
    active_id: Option<SubId>,
    retry_timer_active: bool,
    delay_ms: u64,
    attempted: bool,
    current_is_retry: bool,
    attempted_to: Option<String>,
}

#[derive(Debug, Clone)]
struct StatusSubState {
    id: SubId,
    generation: u64,
    started: bool,
    refused: bool,
}

#[derive(Debug, Clone)]
enum PendingReconcile {
    AwaitingSnapshot {
        id: u64,
        resync: Option<u64>,
        replay: Option<u64>,
        asked_at: u64,
        asked_time: u64,
    },
    AwaitingReplaySettle {
        id: u64,
        generation: u64,
        asked_at: u64,
        asked_time: u64,
        snapshot: SnapshotData,
        replays: Vec<HerdrPane>,
        same_set: bool,
    },
}

/// Deterministic state machine mirroring `startStatusCollector` in `server/collector.ts`.
#[derive(Debug, Clone)]
pub struct StatusCollector {
    config: CollectorConfig,
    next_sub_id: u64,
    next_reconcile_id: u64,
    stopped: bool,
    ready: bool,
    structure_ready: bool,
    focus_ready: bool,
    status_sub: Option<StatusSubState>,
    subscribed_pane_ids: BTreeSet<String>,
    reconciling: bool,
    reconcile_pending: bool,
    pending_reconcile: Option<PendingReconcile>,
    reconcile_timer_active: bool,
    structure_timer_active: bool,
    backstop_active: bool,
    lifecycle: ResilientSubState,
    focus: Option<ResilientSubState>,
    recovering: bool,
    status_generation: u64,
    resync_for: Option<u64>,
    status_events: u64,
    last_event_of: IndexMap<String, u64>,
    heard: IndexMap<String, HeardState>,
    acted_on: IndexMap<String, u64>,
    tracked_panes: IndexMap<String, u64>,
    exited_at: IndexMap<String, u64>,
    focused_at: IndexMap<String, u64>,
    born: IndexMap<String, BornState>,
    unnamed_close_at: u64,
    gap: bool,
    replay_for: Option<u64>,
    status_started: bool,
    structure_live: bool,
    read_before_structure: bool,
    display_agents: IndexMap<String, Option<String>>,
}

impl StatusCollector {
    /// Creates and starts a `StatusCollector`, returning initial effects to execute.
    #[must_use]
    pub fn new(
        config: CollectorConfig,
        now_ms: u64,
        initial_liveness_identity: Option<String>,
    ) -> (Self, Vec<CollectorEffect>) {
        let focus_ready = !config.watch_focus;
        let focus = if config.watch_focus {
            Some(ResilientSubState {
                retry_timer_kind: TimerKind::FocusRetry,
                active_id: None,
                retry_timer_active: false,
                delay_ms: config.reconnect_min_ms,
                attempted: false,
                current_is_retry: false,
                attempted_to: None,
            })
        } else {
            None
        };
        let mut collector = Self {
            next_sub_id: 1,
            next_reconcile_id: 1,
            stopped: false,
            ready: false,
            structure_ready: false,
            focus_ready,
            status_sub: None,
            subscribed_pane_ids: BTreeSet::new(),
            reconciling: false,
            reconcile_pending: false,
            pending_reconcile: None,
            reconcile_timer_active: false,
            structure_timer_active: false,
            backstop_active: true,
            lifecycle: ResilientSubState {
                retry_timer_kind: TimerKind::LifecycleRetry,
                active_id: None,
                retry_timer_active: false,
                delay_ms: config.reconnect_min_ms,
                attempted: false,
                current_is_retry: false,
                attempted_to: None,
            },
            focus,
            recovering: false,
            status_generation: 0,
            resync_for: None,
            status_events: 0,
            last_event_of: IndexMap::new(),
            heard: IndexMap::new(),
            acted_on: IndexMap::new(),
            tracked_panes: IndexMap::new(),
            exited_at: IndexMap::new(),
            focused_at: IndexMap::new(),
            born: IndexMap::new(),
            unnamed_close_at: 0,
            gap: false,
            replay_for: None,
            status_started: false,
            structure_live: false,
            read_before_structure: false,
            display_agents: IndexMap::new(),
            config,
        };
        let mut effects = Vec::new();
        collector.open_lifecycle(initial_liveness_identity, &mut effects);
        if collector.focus.is_some() {
            collector.open_focus(&mut effects);
        }
        collector.start_reconcile(now_ms, &mut effects);
        effects.push(CollectorEffect::SetInterval {
            kind: TimerKind::Backstop,
            interval_ms: collector.config.backstop_ms,
        });
        (collector, effects)
    }

    #[must_use]
    pub const fn is_ready(&self) -> bool {
        self.ready
    }

    #[must_use]
    pub const fn is_structure_ready(&self) -> bool {
        self.structure_ready
    }

    #[must_use]
    pub const fn is_focus_ready(&self) -> bool {
        self.focus_ready
    }

    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    #[must_use]
    pub fn subscribed_pane_ids(&self) -> Vec<String> {
        self.subscribed_pane_ids.iter().cloned().collect()
    }

    fn alloc_sub_id(&mut self) -> SubId {
        let id = SubId(self.next_sub_id);
        self.next_sub_id += 1;
        id
    }

    fn open_lifecycle(
        &mut self,
        liveness_identity: Option<String>,
        effects: &mut Vec<CollectorEffect>,
    ) {
        self.lifecycle.retry_timer_active = false;
        if self.stopped {
            return;
        }
        let retry = self.lifecycle.attempted;
        self.lifecycle.attempted = true;
        self.lifecycle.current_is_retry = retry;
        self.lifecycle.attempted_to = if self.config.watch_liveness {
            liveness_identity
        } else {
            None
        };
        let id = self.alloc_sub_id();
        self.lifecycle.active_id = Some(id);
        let subscriptions = STRUCTURE_SUBSCRIPTION_TYPES
            .iter()
            .map(|t| SubscriptionSpec {
                sub_type: (*t).to_string(),
                pane_id: None,
            })
            .collect();
        effects.push(CollectorEffect::Subscribe {
            id,
            kind: SubscriptionKind::Lifecycle,
            subscriptions,
        });
    }

    fn open_focus(&mut self, effects: &mut Vec<CollectorEffect>) {
        let Some(ref mut focus) = self.focus else {
            return;
        };
        focus.retry_timer_active = false;
        if self.stopped {
            return;
        }
        let retry = focus.attempted;
        focus.attempted = true;
        focus.current_is_retry = retry;
        let id = SubId(self.next_sub_id);
        self.next_sub_id += 1;
        focus.active_id = Some(id);
        effects.push(CollectorEffect::Subscribe {
            id,
            kind: SubscriptionKind::Focus,
            subscriptions: vec![SubscriptionSpec {
                sub_type: "pane.focused".to_string(),
                pane_id: None,
            }],
        });
    }

    fn close_status_subscription(&mut self, effects: &mut Vec<CollectorEffect>) {
        self.status_started = false;
        self.subscribed_pane_ids.clear();
        if let Some(sub) = self.status_sub.take() {
            effects.push(CollectorEffect::CloseSubscription { id: sub.id });
        }
    }

    fn open_status_subscription(
        &mut self,
        pane_ids: &[String],
        effects: &mut Vec<CollectorEffect>,
    ) {
        if self.stopped || pane_ids.is_empty() {
            return;
        }
        self.subscribed_pane_ids = pane_ids.iter().cloned().collect();
        self.status_generation += 1;
        let generation = self.status_generation;
        self.gap = true;
        let id = self.alloc_sub_id();
        self.status_sub = Some(StatusSubState {
            id,
            generation,
            started: false,
            refused: false,
        });
        let subscriptions = pane_ids
            .iter()
            .map(|pane_id| SubscriptionSpec {
                sub_type: "pane.agent_status_changed".to_string(),
                pane_id: Some(pane_id.clone()),
            })
            .collect();
        effects.push(CollectorEffect::Subscribe {
            id,
            kind: SubscriptionKind::Status { generation },
            subscriptions,
        });
    }

    fn schedule_structure_change(&mut self, effects: &mut Vec<CollectorEffect>) {
        if self.stopped || self.structure_timer_active {
            return;
        }
        self.structure_timer_active = true;
        effects.push(CollectorEffect::SetTimer {
            kind: TimerKind::StructureDebounce,
            delay_ms: self.config.debounce_ms,
        });
    }

    fn start_reconcile(&mut self, now_ms: u64, effects: &mut Vec<CollectorEffect>) {
        if self.stopped {
            return;
        }
        if self.reconciling {
            self.reconcile_pending = true;
            return;
        }
        self.reconciling = true;
        let resync = self.resync_for.take();
        let replay = self.replay_for.take();
        let asked_at = self.status_events;
        let asked_time = now_ms;
        let id = self.next_reconcile_id;
        self.next_reconcile_id += 1;
        self.pending_reconcile = Some(PendingReconcile::AwaitingSnapshot {
            id,
            resync,
            replay,
            asked_at,
            asked_time,
        });
        effects.push(CollectorEffect::RequestSnapshot { id });
    }

    fn finish_reconcile(&mut self, now_ms: u64, effects: &mut Vec<CollectorEffect>) {
        self.reconciling = false;
        if self.reconcile_pending && !self.stopped {
            self.reconcile_pending = false;
            self.start_reconcile(now_ms, effects);
        }
    }

    fn newer_than(&self, pane_id: &str, seq: u64) -> bool {
        let a = self.last_event_of.get(pane_id).copied().unwrap_or(0);
        let b = self.acted_on.get(pane_id).copied().unwrap_or(0);
        let c = self.focused_at.get(pane_id).copied().unwrap_or(0);
        a.max(b).max(c) > seq
    }

    /// Handles a subscription `onStarted` callback.
    pub fn on_sub_started(
        &mut self,
        sub_id: SubId,
        now_ms: u64,
        liveness_identity_now: Option<String>,
    ) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        if self.lifecycle.active_id == Some(sub_id) {
            self.lifecycle.delay_ms = self.config.reconnect_min_ms;
            if self.config.watch_liveness {
                let matched = match (&self.lifecycle.attempted_to, &liveness_identity_now) {
                    (Some(before), Some(now)) if before == now => Some(now.clone()),
                    _ => None,
                };
                effects.push(CollectorEffect::OnHerdrLiveChange { identity: matched });
            }
            if self.lifecycle.current_is_retry {
                self.structure_ready = true;
                effects.push(CollectorEffect::OnStructureChange);
                self.start_reconcile(now_ms, &mut effects);
            } else {
                self.structure_live = true;
                self.structure_ready = true;
                if self.read_before_structure || !self.tracked_panes.is_empty() {
                    self.start_reconcile(now_ms, &mut effects);
                }
            }
            return effects;
        }
        if let Some(ref mut focus) = self.focus
            && focus.active_id == Some(sub_id)
        {
            focus.delay_ms = self.config.reconnect_min_ms;
            self.focus_ready = true;
            return effects;
        }
        if let Some(ref mut status_sub) = self.status_sub
            && status_sub.id == sub_id
        {
            status_sub.started = true;
            let generation = status_sub.generation;
            self.status_started = true;
            if self.recovering {
                self.resync_for = Some(generation);
            } else if self.gap {
                self.replay_for = Some(generation);
            }
            self.start_reconcile(now_ms, &mut effects);
        }
        effects
    }

    /// Handles a subscription `onError` callback with error code (e.g. `"events_lost"`, `"pane_not_found"`).
    pub fn on_sub_error(&mut self, sub_id: SubId, error_code: &str) {
        if let Some(ref mut status_sub) = self.status_sub
            && status_sub.id == sub_id
        {
            status_sub.refused = !matches!(
                error_code,
                "connect_failed" | "socket_error" | "timeout" | "error"
            );
        }
    }

    /// Handles a subscription `onClose` callback.
    pub fn on_sub_close(&mut self, sub_id: SubId, now_ms: u64) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        if self.lifecycle.active_id == Some(sub_id) {
            self.lifecycle.active_id = None;
            if self.config.watch_liveness {
                effects.push(CollectorEffect::OnHerdrLiveChange { identity: None });
            }
            self.born.clear();
            self.status_events += 1;
            self.unnamed_close_at = self.status_events;
            if !self.stopped {
                let delay = self.lifecycle.delay_ms;
                self.lifecycle.retry_timer_active = true;
                effects.push(CollectorEffect::SetTimer {
                    kind: self.lifecycle.retry_timer_kind,
                    delay_ms: delay,
                });
                self.lifecycle.delay_ms =
                    (delay.saturating_mul(2)).min(self.config.reconnect_max_ms);
            }
            return effects;
        }
        if let Some(ref mut focus) = self.focus
            && focus.active_id == Some(sub_id)
        {
            focus.active_id = None;
            if !self.stopped {
                let delay = focus.delay_ms;
                focus.retry_timer_active = true;
                effects.push(CollectorEffect::SetTimer {
                    kind: focus.retry_timer_kind,
                    delay_ms: delay,
                });
                focus.delay_ms = (delay.saturating_mul(2)).min(self.config.reconnect_max_ms);
            }
            return effects;
        }
        if let Some(ref status_sub) = self.status_sub
            && status_sub.id == sub_id
        {
            if self.stopped {
                return effects;
            }
            let started = status_sub.started;
            let refused = status_sub.refused;
            self.close_status_subscription(&mut effects);
            if started || !refused {
                self.recovering = true;
            }
            self.start_reconcile(now_ms, &mut effects);
        }
        effects
    }

    /// Handles a subscription `onEvent` callback. `focus_from_move` is consulted only for focus events.
    pub fn on_sub_event(
        &mut self,
        sub_id: SubId,
        frame: &EventFrame,
        focus_from_move: bool,
    ) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        if self.lifecycle.active_id == Some(sub_id) {
            let Some(parsed) = parse_structure_frame(frame) else {
                return effects;
            };
            match parsed {
                StructureEvent::PaneEnded { pane_id } => {
                    self.tracked_panes.shift_remove(&pane_id);
                    self.status_events += 1;
                    self.acted_on.insert(pane_id.clone(), self.status_events);
                    self.exited_at.insert(pane_id.clone(), self.status_events);
                    self.heard.shift_remove(&pane_id);
                    self.born.shift_remove(&pane_id);
                    effects.push(CollectorEffect::OnPaneEnded { pane_id });
                }
                StructureEvent::HolderLost => {
                    effects.push(CollectorEffect::OnHolderLost);
                }
                StructureEvent::StructureChanged(change) => {
                    if let Some(moved) = change.moved
                        && moved.previous_pane_id != moved.pane_id
                    {
                        let before = self.heard.shift_remove(&moved.previous_pane_id);
                        let next_heard = if before.is_none()
                            || moved.status == "working"
                            || moved.status == "blocked"
                        {
                            HeardState {
                                status: moved.status.clone(),
                                agent: moved.agent,
                            }
                        } else if let Some(prev) = before {
                            prev
                        } else {
                            HeardState {
                                status: moved.status.clone(),
                                agent: moved.agent,
                            }
                        };
                        self.heard.insert(moved.pane_id.clone(), next_heard);
                        self.born.shift_remove(&moved.previous_pane_id);
                        self.status_events += 1;
                        self.acted_on
                            .insert(moved.previous_pane_id.clone(), self.status_events);
                        self.last_event_of
                            .insert(moved.pane_id.clone(), self.status_events);
                        effects.push(CollectorEffect::OnPaneMoved {
                            previous_pane_id: moved.previous_pane_id,
                            pane_id: moved.pane_id,
                            status: moved.status,
                        });
                    }
                    if let Some(closed_id) = change.closed {
                        let exited = self.exited_at.shift_remove(&closed_id);
                        let last_ev = self.last_event_of.get(&closed_id).copied().unwrap_or(0);
                        let tracked = self.tracked_panes.get(&closed_id).copied().unwrap_or(0);
                        let cleaned = exited.is_some_and(|ex| last_ev.max(tracked) < ex);
                        self.tracked_panes.shift_remove(&closed_id);
                        self.status_events += 1;
                        self.acted_on.insert(closed_id.clone(), self.status_events);
                        self.heard.shift_remove(&closed_id);
                        self.born.shift_remove(&closed_id);
                        if !cleaned {
                            effects.push(CollectorEffect::OnPaneClosed { pane_id: closed_id });
                        }
                    }
                    if let Some(created) = change.created
                        && !self.heard.contains_key(&created.pane_id)
                        && !self.subscribed_pane_ids.contains(&created.pane_id)
                    {
                        self.status_events += 1;
                        self.born.insert(
                            created.pane_id,
                            BornState {
                                status: created.status,
                                seq: self.status_events,
                            },
                        );
                    }
                    if change.scoped_close {
                        self.status_events += 1;
                        self.unnamed_close_at = self.status_events;
                    }
                }
            }
            self.schedule_structure_change(&mut effects);
            return effects;
        }

        if let Some(ref focus) = self.focus
            && focus.active_id == Some(sub_id)
        {
            let Some(pane_id) = parse_focus_frame(frame) else {
                return effects;
            };
            let passing = focus_from_move;
            if !passing {
                self.status_events += 1;
                self.focused_at.insert(pane_id.clone(), self.status_events);
                if let Some(told) = self.heard.get(&pane_id)
                    && told.status != "working"
                    && told.status != "blocked"
                {
                    self.heard.shift_remove(&pane_id);
                }
            }
            effects.push(CollectorEffect::OnFocus { pane_id, passing });
            return effects;
        }

        if let Some(ref status_sub) = self.status_sub
            && status_sub.id == sub_id
        {
            let Some(parsed) = parse_status_frame(frame) else {
                return effects;
            };
            self.status_events += 1;
            self.last_event_of
                .insert(parsed.pane_id.clone(), self.status_events);
            self.heard.insert(
                parsed.pane_id.clone(),
                HeardState {
                    status: parsed.status.clone(),
                    agent: parsed.agent.clone(),
                },
            );
            self.born.shift_remove(&parsed.pane_id);
            effects.push(CollectorEffect::OnStatus {
                pane_id: parsed.pane_id.clone(),
                status: parsed.status,
                agent: parsed.agent,
                replay: None,
                time: parsed.time,
            });
            let shown = self.display_agents.get(&parsed.pane_id).cloned();
            self.display_agents
                .insert(parsed.pane_id, parsed.display_agent.clone());
            if let Some(prev) = shown
                && prev != parsed.display_agent
            {
                self.schedule_structure_change(&mut effects);
            }
        }
        effects
    }

    /// Handles a successful snapshot response.
    pub fn on_snapshot_ok(
        &mut self,
        reconcile_id: u64,
        snapshot: SnapshotData,
        now_ms: u64,
    ) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        let pending = match self.pending_reconcile.take() {
            Some(PendingReconcile::AwaitingSnapshot {
                id,
                resync,
                replay,
                asked_at,
                asked_time,
            }) if id == reconcile_id => (resync, replay, asked_at, asked_time),
            other => {
                self.pending_reconcile = other;
                return effects;
            }
        };
        let (resync, replay, asked_at, asked_time) = pending;
        if self.stopped {
            self.finish_reconcile(now_ms, &mut effects);
            return effects;
        }
        if !self.structure_live {
            self.read_before_structure = true;
        }

        let mut newer = BTreeSet::new();
        for (pane_id, &seq) in &self.last_event_of {
            if seq > asked_at {
                newer.insert(pane_id.clone());
            }
        }
        for (pane_id, &seq) in &self.acted_on {
            if seq > asked_at {
                newer.insert(pane_id.clone());
            }
        }

        let pane_ids: Vec<String> = snapshot.panes.iter().map(|p| p.pane_id.clone()).collect();
        let pane_id_set: BTreeSet<&str> = pane_ids.iter().map(String::as_str).collect();

        let closed_since = self.unnamed_close_at > asked_at;
        let mut created = IndexMap::new();
        for pane_id in &pane_ids {
            let Some(began) = self.born.get(pane_id) else {
                continue;
            };
            if newer.contains(pane_id) {
                continue;
            }
            if !closed_since {
                created.insert(pane_id.clone(), began.status.clone());
            }
            self.born.shift_remove(pane_id);
        }
        let born_to_remove: Vec<String> = self
            .born
            .iter()
            .filter(|(id, began)| began.seq <= asked_at && !pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in born_to_remove {
            self.born.shift_remove(&id);
        }

        effects.push(CollectorEffect::OnBaseline {
            panes: snapshot.panes.clone(),
            newer: newer.clone(),
            asked_at: asked_time,
            created,
            tabs: snapshot.tabs.clone(),
        });

        for pane in &snapshot.panes {
            if !self.display_agents.contains_key(&pane.pane_id) {
                self.display_agents
                    .insert(pane.pane_id.clone(), pane.display_agent.clone());
            }
        }

        let resynced =
            resync.is_some_and(|r| r == self.status_generation) && self.status_sub.is_some();
        if resynced {
            self.recovering = false;
            effects.push(CollectorEffect::OnResync {
                panes: snapshot.panes.clone(),
                newer: newer.clone(),
                asked_at: asked_time,
            });
            for pane in &snapshot.panes {
                if !newer.contains(&pane.pane_id) {
                    self.display_agents
                        .insert(pane.pane_id.clone(), pane.display_agent.clone());
                }
            }
            effects.push(CollectorEffect::OnStructureChange);
        }

        let missing_tracked: Vec<String> = self
            .tracked_panes
            .iter()
            .filter(|(id, seq)| **seq <= asked_at && !pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for pane_id in missing_tracked {
            self.tracked_panes.shift_remove(&pane_id);
            self.status_events += 1;
            self.acted_on.insert(pane_id.clone(), self.status_events);
            self.heard.shift_remove(&pane_id);
            effects.push(CollectorEffect::OnPaneEnded { pane_id });
        }

        let same_set = pane_ids.len() == self.subscribed_pane_ids.len()
            && pane_ids
                .iter()
                .all(|id| self.subscribed_pane_ids.contains(id));
        let leaving = !same_set && self.status_started && !self.recovering && !resynced;
        let after_gap = !resynced
            && !self.recovering
            && replay.is_some_and(|r| r == self.status_generation)
            && self.status_sub.is_some();
        let replaying = after_gap || leaving;
        if resynced || after_gap {
            self.gap = false;
        }

        let mut replays = Vec::new();
        for pane in &snapshot.panes {
            let last_ev = self.last_event_of.get(&pane.pane_id).copied().unwrap_or(0);
            let acted = self.acted_on.get(&pane.pane_id).copied().unwrap_or(0);
            let focus_only = resynced && last_ev.max(acted) <= asked_at;
            if self.newer_than(&pane.pane_id, asked_at) && !focus_only {
                continue;
            }
            let before_status = self.heard.get(&pane.pane_id).map(|h| h.status.clone());
            if before_status.is_none() || resynced {
                self.heard.insert(
                    pane.pane_id.clone(),
                    HeardState {
                        status: pane.agent_status.clone(),
                        agent: pane.agent.clone(),
                    },
                );
            } else if replaying && before_status.as_deref() != Some(pane.agent_status.as_str()) {
                replays.push(pane.clone());
            }
        }

        if !replays.is_empty() || leaving {
            let generation = self.status_generation;
            self.pending_reconcile = Some(PendingReconcile::AwaitingReplaySettle {
                id: reconcile_id,
                generation,
                asked_at,
                asked_time,
                snapshot,
                replays,
                same_set,
            });
            effects.push(CollectorEffect::SetTimer {
                kind: TimerKind::ReplaySettle { reconcile_id },
                delay_ms: self.config.replay_settle_ms,
            });
            return effects;
        }

        self.complete_reconcile_tail(&snapshot, asked_at, same_set, &mut effects);
        self.finish_reconcile(now_ms, &mut effects);
        effects
    }

    fn complete_reconcile_tail(
        &mut self,
        snapshot: &SnapshotData,
        asked_at: u64,
        same_set: bool,
        effects: &mut Vec<CollectorEffect>,
    ) {
        let pane_ids: Vec<String> = snapshot.panes.iter().map(|p| p.pane_id.clone()).collect();
        let pane_id_set: BTreeSet<&str> = pane_ids.iter().map(String::as_str).collect();

        let reconciled_panes: Vec<HerdrPane> = snapshot
            .panes
            .iter()
            .filter(|pane| !self.newer_than(&pane.pane_id, asked_at))
            .cloned()
            .collect();
        effects.push(CollectorEffect::OnReconciled {
            panes: reconciled_panes,
        });

        let rm_last_ev: Vec<String> = self
            .last_event_of
            .iter()
            .filter(|(id, seq)| **seq <= asked_at && !pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in rm_last_ev {
            self.last_event_of.shift_remove(&id);
        }

        let rm_heard: Vec<String> = self
            .heard
            .keys()
            .filter(|id| {
                !pane_id_set.contains(id.as_str())
                    && self.last_event_of.get(*id).copied().unwrap_or(0) <= asked_at
            })
            .cloned()
            .collect();
        for id in rm_heard {
            self.heard.shift_remove(&id);
        }

        let rm_acted: Vec<String> = self
            .acted_on
            .iter()
            .filter(|(id, seq)| **seq <= asked_at && !pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in rm_acted {
            self.acted_on.shift_remove(&id);
        }

        let rm_exited: Vec<String> = self
            .exited_at
            .iter()
            .filter(|(id, seq)| **seq <= asked_at && pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in rm_exited {
            self.exited_at.shift_remove(&id);
        }

        let rm_focused: Vec<String> = self
            .focused_at
            .iter()
            .filter(|(id, seq)| **seq <= asked_at && !pane_id_set.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in rm_focused {
            self.focused_at.shift_remove(&id);
        }

        let rm_display: Vec<String> = self
            .display_agents
            .keys()
            .filter(|id| {
                !pane_id_set.contains(id.as_str())
                    && self.last_event_of.get(*id).copied().unwrap_or(0) <= asked_at
            })
            .cloned()
            .collect();
        for id in rm_display {
            self.display_agents.shift_remove(&id);
        }

        if same_set {
            if self.status_started || pane_ids.is_empty() {
                self.ready = true;
            }
            return;
        }
        self.close_status_subscription(effects);
        self.open_status_subscription(&pane_ids, effects);
        if pane_ids.is_empty() {
            self.gap = false;
        }
    }

    /// Handles a failed snapshot request.
    pub fn on_snapshot_err(&mut self, reconcile_id: u64, now_ms: u64) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        let pending = match self.pending_reconcile.take() {
            Some(PendingReconcile::AwaitingSnapshot {
                id, resync, replay, ..
            }) if id == reconcile_id => (resync, replay),
            other => {
                self.pending_reconcile = other;
                return effects;
            }
        };
        let (resync, replay) = pending;
        if resync.is_some() && self.resync_for.is_none() {
            self.resync_for = resync;
        }
        if replay.is_some() && self.replay_for.is_none() {
            self.replay_for = replay;
        }
        if self.gap && !self.recovering {
            self.recovering = true;
            self.replay_for = None;
            if self.status_started {
                self.resync_for = Some(self.status_generation);
            }
        }
        if !self.stopped && !self.reconcile_timer_active {
            self.reconcile_timer_active = true;
            effects.push(CollectorEffect::SetTimer {
                kind: TimerKind::ReconcileRetry,
                delay_ms: self.config.snapshot_retry_ms,
            });
        }
        self.finish_reconcile(now_ms, &mut effects);
        effects
    }

    /// Handles any scheduled timer or interval firing.
    pub fn on_timer(
        &mut self,
        kind: TimerKind,
        now_ms: u64,
        liveness_identity: Option<String>,
    ) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        match kind {
            TimerKind::LifecycleRetry => {
                self.open_lifecycle(liveness_identity, &mut effects);
            }
            TimerKind::FocusRetry => {
                self.open_focus(&mut effects);
            }
            TimerKind::ReconcileRetry => {
                self.reconcile_timer_active = false;
                self.start_reconcile(now_ms, &mut effects);
            }
            TimerKind::StructureDebounce => {
                self.structure_timer_active = false;
                effects.push(CollectorEffect::OnStructureChange);
                self.start_reconcile(now_ms, &mut effects);
            }
            TimerKind::Backstop => {
                if self.backstop_active && !self.stopped {
                    self.start_reconcile(now_ms, &mut effects);
                }
            }
            TimerKind::ReplaySettle { reconcile_id } => {
                let pending = match self.pending_reconcile.take() {
                    Some(PendingReconcile::AwaitingReplaySettle {
                        id,
                        generation,
                        asked_at,
                        asked_time,
                        snapshot,
                        replays,
                        same_set,
                    }) if id == reconcile_id => (
                        generation, asked_at, asked_time, snapshot, replays, same_set,
                    ),
                    other => {
                        self.pending_reconcile = other;
                        return effects;
                    }
                };
                let (generation, asked_at, asked_time, snapshot, replays, same_set) = pending;
                if self.stopped {
                    self.finish_reconcile(now_ms, &mut effects);
                    return effects;
                }
                let still = !self.recovering
                    && generation == self.status_generation
                    && self.status_sub.is_some();
                if still {
                    for pane in replays {
                        let Some(before) = self.heard.get(&pane.pane_id).cloned() else {
                            continue;
                        };
                        if self.newer_than(&pane.pane_id, asked_at)
                            || before.status == pane.agent_status
                        {
                            continue;
                        }
                        self.heard.insert(
                            pane.pane_id.clone(),
                            HeardState {
                                status: pane.agent_status.clone(),
                                agent: pane.agent.clone(),
                            },
                        );
                        effects.push(CollectorEffect::OnStatus {
                            pane_id: pane.pane_id,
                            status: pane.agent_status,
                            agent: pane.agent,
                            replay: Some(ReplayInfo {
                                before: before.status,
                                agent: before.agent,
                                asked_at: Some(asked_time),
                            }),
                            time: pane.core_status_time,
                        });
                    }
                }
                self.complete_reconcile_tail(&snapshot, asked_at, same_set, &mut effects);
                self.finish_reconcile(now_ms, &mut effects);
            }
        }
        effects
    }

    /// Mirrors `collector.trackPane(paneId)`.
    pub fn track_pane(&mut self, pane_id: impl Into<String>, now_ms: u64) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        self.status_events += 1;
        self.tracked_panes
            .insert(pane_id.into(), self.status_events);
        self.start_reconcile(now_ms, &mut effects);
        effects
    }

    /// Mirrors `collector.refresh()`.
    pub fn refresh(&mut self, now_ms: u64) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        self.start_reconcile(now_ms, &mut effects);
        effects
    }

    /// Mirrors `collector.stop()`.
    pub fn stop(&mut self) -> Vec<CollectorEffect> {
        let mut effects = Vec::new();
        self.stopped = true;
        if self.reconcile_timer_active {
            self.reconcile_timer_active = false;
            effects.push(CollectorEffect::ClearTimer {
                kind: TimerKind::ReconcileRetry,
            });
        }
        if self.structure_timer_active {
            self.structure_timer_active = false;
            effects.push(CollectorEffect::ClearTimer {
                kind: TimerKind::StructureDebounce,
            });
        }
        if self.backstop_active {
            self.backstop_active = false;
            effects.push(CollectorEffect::ClearInterval {
                kind: TimerKind::Backstop,
            });
        }
        // Close lifecycle resilient subscription
        if self.lifecycle.retry_timer_active {
            self.lifecycle.retry_timer_active = false;
            effects.push(CollectorEffect::ClearTimer {
                kind: self.lifecycle.retry_timer_kind,
            });
        }
        if let Some(id) = self.lifecycle.active_id.take() {
            effects.push(CollectorEffect::CloseSubscription { id });
        }
        if self.config.watch_liveness {
            effects.push(CollectorEffect::OnHerdrLiveChange { identity: None });
        }
        // Close focus resilient subscription
        if let Some(ref mut focus) = self.focus {
            if focus.retry_timer_active {
                focus.retry_timer_active = false;
                effects.push(CollectorEffect::ClearTimer {
                    kind: focus.retry_timer_kind,
                });
            }
            if let Some(id) = focus.active_id.take() {
                effects.push(CollectorEffect::CloseSubscription { id });
            }
        }
        // Close status subscription
        self.close_status_subscription(&mut effects);
        effects
    }
}
