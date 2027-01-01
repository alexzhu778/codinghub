//! Core status aggregation, lifecycle broadcast state machine, alert/push timing,
//! turn-end/completion/waiting-card reconciliation, and sidebar status tracking.
//!
//! 1:1 port of `server/core/status.ts` (pruned to the 12 retained engines + `gemini`).

use std::collections::HashSet;

use indexmap::{IndexMap, IndexSet};
use ovis_conv_aux::finishes::Finishes;
use ovis_core_connections::sidebar_turns::{
    AgentLookup, SendHandle, SidebarCheckpoint, SidebarDeps, SidebarPane, SidebarSend,
    SidebarTurns, StatusFrame,
};
use ovis_pane_state::card_waits::{CardWaits, Roster, changed_hands};
use serde_json::Value;

use crate::error::{Result, StatusError};
use crate::policy::{alert_status, at_rest, codex_turn_over, is_valid_pane_id, shell_alone};
use crate::traits::{CopilotActivityProvider, NoopCopilotActivity, StatusHubHost};
use crate::types::{
    AgentSessionInfo, AgentStatus, AgentsMode, BackgroundWait, CARD_UNWATCHED_EVERY,
    CARD_UNWATCHED_EVERY_REMOTE, ClaudeTurnEnd, CompletionTracker, CoreStatusTime, FailureAgent,
    HOLDER_LOST_QUIET_MS, HerdrPane, HookStopKind, PROMPT_HISTORY_CAP, PaneStatusExtras,
    PendingFault, PushEvent, RawPane, RawSnapshot, ReplayContext, SessionSnapshot, StatusHubConfig,
    StatusPane, StatusServerMessage, StatusSnapshot, TabInfo, TaskAgent, TurnEndOutcome, TurnEvent,
    TurnPhase, TurnRest, VERSION_RETRY_MS, VISIT_READ_MS, WENT_ON_READ, herdr_lifetime,
    holds_task_turn,
};

#[derive(Debug, Clone)]
struct EventAgentRecord {
    agent: Option<String>,
    since: i64,
}

#[derive(Debug, Clone)]
struct HookStopMark {
    kind: HookStopKind,
    path: String,
    id: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct ToldFailure {
    agent: FailureAgent,
    thread: Option<String>,
    rested: bool,
    notified: bool,
}

#[derive(Debug, Clone)]
struct CodexAlertTurn {
    prompt: Option<String>,
    thread: Option<String>,
    failed: bool,
    after_failure: bool,
}

#[derive(Debug, Clone)]
struct FailedAgentBinding {
    rest: usize,
    agent: Option<String>,
    lifetime: u64,
}

#[derive(Debug, Clone)]
struct VisitVersionCache {
    session_key: String,
    version: Option<String>,
    at: i64,
}

/// Snapshot roster adapter implementing [`Roster`] for [`CardWaits`].
struct HubCardRoster {
    panes: IndexMap<String, HerdrPane>,
    lifetimes: IndexMap<String, u64>,
    stopped: bool,
}

impl Roster for HubCardRoster {
    fn all(&self) -> Vec<HerdrPane> {
        self.panes.values().cloned().collect()
    }

    fn pane(&self, pane_id: &str) -> Option<HerdrPane> {
        if self.stopped {
            return None;
        }
        self.panes.get(pane_id).cloned()
    }

    fn lifetime(&self, pane_id: &str) -> u64 {
        self.lifetimes.get(pane_id).copied().unwrap_or(0)
    }
}

/// Internal adapter wiring [`SidebarTurns`] to [`StatusHubHost`].
struct HubSidebarDeps<'a, H: StatusHubHost> {
    host: &'a mut H,
    epoch: String,
    agent_now: &'a IndexMap<String, Option<String>>,
    revisions: &'a IndexMap<String, u64>,
    remote_hc: bool,
    desktop_activity: bool,
}

impl<H: StatusHubHost> SidebarDeps for HubSidebarDeps<'_, H> {
    fn now_ms(&self) -> i64 {
        self.host.now_ms()
    }

    fn epoch(&self) -> String {
        self.epoch.clone()
    }

    fn agent(&self, pane: &str) -> AgentLookup {
        match self.agent_now.get(pane) {
            None => AgentLookup::Undefined,
            Some(None) => AgentLookup::Null,
            Some(Some(name)) => AgentLookup::Named(name.clone()),
        }
    }

    fn revision(&self, pane: &str) -> Option<u64> {
        self.revisions.get(pane).copied()
    }

    fn hc_machine_active(&self) -> bool {
        self.remote_hc
    }

    fn publish(&mut self, frame: StatusFrame) {
        if self.desktop_activity {
            self.host.desktop_activity_changed();
        }
        let msg = StatusServerMessage::PaneStatus {
            pane_id: frame.pane_id,
            agent_status: AgentStatus::from_str_lossy(&frame.agent_status),
            finish_epoch: frame.finish_epoch,
            finish_id: frame.finish_id.and_then(|s| s.parse::<u64>().ok()),
            turn_failed: frame.turn_failed,
            background_tasks: None,
            background_wait: frame.background_wait,
            plan: None,
            context: None,
            core_status_time: None,
            fap_working: frame.fap_working,
        };
        self.host.broadcast(msg);
    }
}

/// Central status aggregation, broadcast, and reconciliation hub (`createStatusHub` in `status.ts`).
pub struct StatusHub<C: CopilotActivityProvider = NoopCopilotActivity> {
    config: StatusHubConfig,
    completions: CompletionTracker,
    finishes: Finishes,
    sidebar_turns: SidebarTurns,
    waits: BackgroundWait,
    cards: CardWaits,
    copilot_activity: C,

    live_herdr: Option<String>,
    last_panes: Option<IndexMap<String, RawPane>>,
    revisions: IndexMap<String, u64>,
    settling: Option<String>,
    agent_now: IndexMap<String, Option<String>>,
    agent_read: IndexMap<String, u64>,
    agent_exited: IndexMap<String, u64>,
    pane_closed: IndexMap<String, u64>,
    agent_lifetime: IndexMap<String, u64>,
    agent_session: IndexMap<String, AgentSessionInfo>,
    agent_changed_at: IndexMap<String, u64>,
    event_agent: IndexMap<String, EventAgentRecord>,
    read_counter: u64,
    title_reads: u64,
    title_applied: u64,

    heard: IndexMap<String, AgentStatus>,
    rested_on_transcript: IndexSet<String>,
    stopped_on_hook: IndexMap<String, HookStopMark>,
    hook_prompts: IndexMap<String, Vec<Option<String>>>,
    copilot_prompted: IndexSet<String>,
    dropped_prompts: IndexMap<String, IndexSet<String>>,
    late_claude_failure: IndexMap<String, String>,

    told_failures: IndexMap<String, ToldFailure>,
    told_claude_prompts: IndexMap<String, IndexSet<String>>,
    codex_alert_turn: IndexMap<String, CodexAlertTurn>,
    failed_agents: IndexMap<String, FailedAgentBinding>,
    codex_failed: IndexSet<String>,
    claude_failed: IndexSet<String>,
    claude_fail_held: IndexMap<String, Option<i64>>,

    alert_roster: IndexMap<String, Option<String>>,
    holder_lost_at: Option<i64>,

    card_ticks: usize,
    cards_due: bool,
    card_follow_up: IndexSet<String>,
    stopped: bool,
    cards_stopped: bool,

    visit_read_at: Option<i64>,
    visit_versions: IndexMap<String, VisitVersionCache>,
}

impl StatusHub<NoopCopilotActivity> {
    /// Creates a new [`StatusHub`] with [`NoopCopilotActivity`].
    #[must_use]
    pub fn new(
        config: StatusHubConfig,
        herdr_identity: Box<dyn Fn() -> Option<String>>,
        reported_only: Box<dyn Fn() -> bool>,
    ) -> Self {
        Self::with_copilot(config, herdr_identity, reported_only, NoopCopilotActivity)
    }
}

impl<C: CopilotActivityProvider> StatusHub<C> {
    /// Creates a new [`StatusHub`] with a custom [`CopilotActivityProvider`].
    #[must_use]
    pub fn with_copilot(
        config: StatusHubConfig,
        herdr_identity: Box<dyn Fn() -> Option<String>>,
        reported_only: Box<dyn Fn() -> bool>,
        copilot_activity: C,
    ) -> Self {
        let completions = CompletionTracker::with_options(None, Box::new(|| None), reported_only);
        let finishes = Finishes::new(herdr_identity);
        let waits = BackgroundWait::with_limits(config.background_wait);
        Self {
            config,
            completions,
            finishes,
            sidebar_turns: SidebarTurns::new(),
            waits,
            cards: CardWaits::new(),
            copilot_activity,
            live_herdr: None,
            last_panes: None,
            revisions: IndexMap::new(),
            settling: None,
            agent_now: IndexMap::new(),
            agent_read: IndexMap::new(),
            agent_exited: IndexMap::new(),
            pane_closed: IndexMap::new(),
            agent_lifetime: IndexMap::new(),
            agent_session: IndexMap::new(),
            agent_changed_at: IndexMap::new(),
            event_agent: IndexMap::new(),
            read_counter: 0,
            title_reads: 0,
            title_applied: 0,
            heard: IndexMap::new(),
            rested_on_transcript: IndexSet::new(),
            stopped_on_hook: IndexMap::new(),
            hook_prompts: IndexMap::new(),
            copilot_prompted: IndexSet::new(),
            dropped_prompts: IndexMap::new(),
            late_claude_failure: IndexMap::new(),
            told_failures: IndexMap::new(),
            told_claude_prompts: IndexMap::new(),
            codex_alert_turn: IndexMap::new(),
            failed_agents: IndexMap::new(),
            codex_failed: IndexSet::new(),
            claude_failed: IndexSet::new(),
            claude_fail_held: IndexMap::new(),
            alert_roster: IndexMap::new(),
            holder_lost_at: None,
            card_ticks: 0,
            cards_due: false,
            card_follow_up: IndexSet::new(),
            stopped: false,
            cards_stopped: false,
            visit_read_at: None,
            visit_versions: IndexMap::new(),
        }
    }

    /// Returns immutable access to the configuration.
    #[must_use]
    pub fn config(&self) -> &StatusHubConfig {
        &self.config
    }

    /// Returns whether the hub has been stopped.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns the underlying [`CompletionTracker`].
    #[must_use]
    pub fn completions(&self) -> &CompletionTracker {
        &self.completions
    }

    /// Returns the underlying [`CardWaits`].
    #[must_use]
    pub fn cards(&self) -> &CardWaits {
        &self.cards
    }

    /// Returns the underlying [`BackgroundWait`].
    #[must_use]
    pub fn waits(&self) -> &BackgroundWait {
        &self.waits
    }

    /// Returns mutable access to the injected [`CopilotActivityProvider`].
    pub fn copilot_activity_mut(&mut self) -> &mut C {
        &mut self.copilot_activity
    }

    /// Returns the current agent name tracked for `pane_id`.
    #[must_use]
    pub fn agent_of(&self, pane_id: &str) -> Option<&str> {
        self.agent_now.get(pane_id).and_then(Option::as_deref)
    }

    /// Returns the current agent lifetime counter for `pane_id`.
    #[must_use]
    pub fn agent_lifetime_of(&self, pane_id: &str) -> u64 {
        self.agent_lifetime.get(pane_id).copied().unwrap_or(0)
    }

    /// Updates the live herdr daemon identity reported by the collector subscription.
    pub fn set_live_herdr(&mut self, identity: Option<String>) {
        self.live_herdr = identity;
    }

    /// Returns the opaque 32-hex `herdr_lifetime` digest when the daemon identity matches the
    /// live lifecycle subscription (`currentHerdrLifetime` in `status.ts:1547-1550`).
    #[must_use]
    pub fn current_herdr_lifetime(&self) -> Option<String> {
        let identity = self.finishes.herdr_identity()?;
        if self.live_herdr.as_deref() == Some(identity.as_str()) {
            Some(herdr_lifetime(&identity))
        } else {
            None
        }
    }

    /// Allocates a new monotonic snapshot/event read counter (mirroring `opencodeAgents.beginRead()`).
    pub fn begin_read(&mut self) -> u64 {
        self.read_counter = self.read_counter.saturating_add(1);
        self.read_counter
    }

    /// Returns whether `pane_id` is waiting on background work.
    #[must_use]
    pub fn waiting_on(&self, pane_id: &str) -> bool {
        self.waits.waiting(pane_id)
    }

    /// Reserves a sidebar turn grace window for an outgoing send.
    pub fn sidebar_sending<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        send: SidebarSend,
    ) -> Option<SendHandle> {
        let epoch = self.finishes.epoch();
        let mut deps = HubSidebarDeps {
            host,
            epoch,
            agent_now: &self.agent_now,
            revisions: &self.revisions,
            remote_hc: self.config.remote_hc,
            desktop_activity: self.config.desktop_activity,
        };
        self.sidebar_turns.sending(&mut deps, send)
    }

    /// Confirms a reserved sidebar turn handle once delivery succeeds.
    pub fn sidebar_confirm<H: StatusHubHost>(&mut self, host: &mut H, handle: &SendHandle) {
        let epoch = self.finishes.epoch();
        let mut deps = HubSidebarDeps {
            host,
            epoch,
            agent_now: &self.agent_now,
            revisions: &self.revisions,
            remote_hc: self.config.remote_hc,
            desktop_activity: self.config.desktop_activity,
        };
        self.sidebar_turns.confirm(&mut deps, handle);
    }

    /// Expires any sidebar turn grace windows whose deadline has elapsed.
    pub fn sidebar_tick<H: StatusHubHost>(&mut self, host: &mut H) {
        let epoch = self.finishes.epoch();
        let mut deps = HubSidebarDeps {
            host,
            epoch,
            agent_now: &self.agent_now,
            revisions: &self.revisions,
            remote_hc: self.config.remote_hc,
            desktop_activity: self.config.desktop_activity,
        };
        self.sidebar_turns.tick(&mut deps);
    }

    /// Takes a sidebar checkpoint before an async snapshot read.
    #[must_use]
    pub fn sidebar_checkpoint(&self) -> SidebarCheckpoint {
        self.sidebar_turns.checkpoint()
    }

    /// Returns the display status with the out-of-band failure overlay applied (`displayStatus`).
    #[must_use]
    pub fn display_status(&self, pane_id: &str, status: &AgentStatus) -> AgentStatus {
        if *status != AgentStatus::Blocked && self.told_failures.contains_key(pane_id) {
            AgentStatus::Idle
        } else {
            status.clone()
        }
    }

    /// Returns the status shown to clients and alerts: waiting card first, then failure overlay.
    #[must_use]
    pub fn shown_status(&self, pane_id: &str, status: &AgentStatus) -> AgentStatus {
        let displayed = self.display_status(pane_id, status);
        self.cards.status(pane_id, &displayed)
    }

    /// Returns whether `pane_id` rests on a tracked completion failure for the current agent stay.
    pub fn tracked_failure(&mut self, pane_id: &str) -> bool {
        let Some(rest) = self.completions.failure(pane_id) else {
            self.failed_agents.shift_remove(pane_id);
            return false;
        };
        let agent = self.agent_now.get(pane_id).and_then(Clone::clone);
        let lifetime = self.agent_lifetime.get(pane_id).copied().unwrap_or(0);
        let needs_bind = self
            .failed_agents
            .get(pane_id)
            .is_none_or(|b| b.rest != rest);
        if needs_bind {
            self.failed_agents.insert(
                pane_id.to_owned(),
                FailedAgentBinding {
                    rest,
                    agent: agent.clone(),
                    lifetime,
                },
            );
        }
        self.failed_agents
            .get(pane_id)
            .is_some_and(|b| b.agent == agent && b.lifetime == lifetime)
    }

    fn failed_rest(&mut self, pane_id: &str, shown: &AgentStatus) -> Option<bool> {
        if *shown == AgentStatus::Idle
            && (self.tracked_failure(pane_id) || self.told_failures.contains_key(pane_id))
        {
            Some(true)
        } else {
            None
        }
    }

    fn alert<H: StatusHubHost>(&self, host: &mut H, pane_id: &str, status: &AgentStatus) {
        let reported = self.display_status(pane_id, status);
        let alerted = self.cards.status(pane_id, &reported);
        host.push_event(PushEvent::Status {
            pane_id: pane_id.to_owned(),
            status: alerted,
            machine_id: "local".to_owned(),
            reported,
        });
    }

    fn broadcast_all<H: StatusHubHost>(&mut self, host: &mut H, mut msg: StatusServerMessage) {
        if let StatusServerMessage::PaneStatus {
            pane_id,
            agent_status,
            finish_epoch,
            finish_id,
            turn_failed,
            background_wait,
            fap_working,
            ..
        } = &mut msg
        {
            let frame_in = StatusFrame {
                msg_type: "pane-status".to_owned(),
                pane_id: pane_id.clone(),
                agent_status: agent_status.as_str().to_owned(),
                finish_epoch: finish_epoch.clone(),
                finish_id: finish_id.map(|id| id.to_string()),
                background_wait: *background_wait,
                turn_failed: *turn_failed,
                fap_working: *fap_working,
            };
            let epoch = self.finishes.epoch();
            let deps = HubSidebarDeps {
                host,
                epoch,
                agent_now: &self.agent_now,
                revisions: &self.revisions,
                remote_hc: self.config.remote_hc,
                desktop_activity: self.config.desktop_activity,
            };
            let out = self.sidebar_turns.frame(&deps, frame_in);
            *agent_status = AgentStatus::from_str_lossy(&out.agent_status);
            *finish_epoch = out.finish_epoch;
            *finish_id = out.finish_id.and_then(|s| s.parse::<u64>().ok());
            *background_wait = out.background_wait;
            *turn_failed = out.turn_failed;
            *fap_working = out.fap_working;
        }
        if self.config.desktop_activity
            && matches!(
                msg,
                StatusServerMessage::PaneStatus { .. }
                    | StatusServerMessage::PaneExited { .. }
                    | StatusServerMessage::SessionChanged
            )
        {
            host.desktop_activity_changed();
        }
        host.broadcast(msg);
    }

    fn build_pane_status(
        &mut self,
        pane_id: &str,
        status: &AgentStatus,
        extras: PaneStatusExtras,
    ) -> StatusServerMessage {
        let shown = self.shown_status(pane_id, status);
        let turn_failed = self.failed_rest(pane_id, &shown);
        let fin = self.finishes.status(pane_id, status.clone());
        let background_wait = self.waiting_on(pane_id).then_some(true);
        StatusServerMessage::PaneStatus {
            pane_id: pane_id.to_owned(),
            agent_status: shown,
            finish_epoch: Some(fin.finish_epoch),
            finish_id: Some(fin.finish_id),
            turn_failed,
            background_tasks: extras.background_tasks,
            background_wait,
            plan: extras.plan,
            context: extras.context,
            core_status_time: extras.core_status_time,
            fap_working: None,
        }
    }

    fn broadcast_display_status<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        status: &AgentStatus,
    ) {
        let shown = self.shown_status(pane_id, status);
        let turn_failed = self.failed_rest(pane_id, &shown);
        let background_wait = self.waiting_on(pane_id).then_some(true);
        self.broadcast_all(
            host,
            StatusServerMessage::PaneStatus {
                pane_id: pane_id.to_owned(),
                agent_status: shown,
                finish_epoch: None,
                finish_id: None,
                turn_failed,
                background_tasks: None,
                background_wait,
                plan: None,
                context: None,
                core_status_time: None,
                fap_working: None,
            },
        );
    }

    fn hands_changed(&mut self, pane_id: &str) {
        self.sidebar_turns.vacated(pane_id);
        self.copilot_activity.forget(pane_id);
        let next = self.agent_lifetime.get(pane_id).copied().unwrap_or(0) + 1;
        self.agent_lifetime.insert(pane_id.to_owned(), next);
    }

    fn drop_prompts(&mut self, pane_id: &str, ready: bool) {
        let open: Vec<String> = self
            .hook_prompts
            .shift_remove(pane_id)
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .collect();
        if ready {
            if let Some(last) = open.last() {
                self.late_claude_failure
                    .insert(pane_id.to_owned(), last.clone());
            }
        } else {
            self.late_claude_failure.shift_remove(pane_id);
        }
        if !open.is_empty() {
            let mut merged: Vec<String> = self
                .dropped_prompts
                .get(pane_id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            merged.extend(open);
            let start = merged.len().saturating_sub(PROMPT_HISTORY_CAP);
            let capped: IndexSet<String> = merged.into_iter().skip(start).collect();
            self.dropped_prompts.insert(pane_id.to_owned(), capped);
        }
    }

    fn resting_copilot(
        &self,
        pane_id: &str,
        agent: Option<&str>,
        status: &AgentStatus,
    ) -> AgentStatus {
        if agent == Some("copilot")
            && *status == AgentStatus::Working
            && self.agent_now.get(pane_id).and_then(Option::as_deref) == Some("copilot")
            && self
                .stopped_on_hook
                .get(pane_id)
                .is_some_and(|m| m.kind == HookStopKind::Copilot)
        {
            AgentStatus::Idle
        } else {
            status.clone()
        }
    }

    fn resting_claude<H: StatusHubHost>(
        &self,
        host: &H,
        pane_id: &str,
        agent: Option<&str>,
        status: &AgentStatus,
    ) -> AgentStatus {
        if agent != Some("claude")
            || self.agent_now.get(pane_id).and_then(Option::as_deref) != Some("claude")
        {
            return status.clone();
        }
        if *status != AgentStatus::Working {
            return status.clone();
        }
        if host.claude_rests_on(pane_id) || self.stopped_on_hook.contains_key(pane_id) {
            AgentStatus::Idle
        } else {
            status.clone()
        }
    }

    /// Computes the effective resting status for a pane (handling Claude & Copilot early rests).
    #[must_use]
    pub fn resting<H: StatusHubHost>(
        &self,
        host: &H,
        pane_id: &str,
        agent: Option<&str>,
        status: &AgentStatus,
    ) -> AgentStatus {
        if agent == Some("copilot") {
            self.resting_copilot(pane_id, agent, status)
        } else {
            self.resting_claude(host, pane_id, agent, status)
        }
    }

    fn hear_claude<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        agent: Option<&str>,
        status: &AgentStatus,
        is_event: bool,
    ) {
        if agent != Some("claude") || *status != AgentStatus::Working {
            self.rested_on_transcript.shift_remove(pane_id);
        }
        if let Some(stopped) = self.stopped_on_hook.get(pane_id)
            && (agent != Some(stopped.kind.as_str()) || *status != AgentStatus::Working || is_event)
        {
            self.stopped_on_hook.shift_remove(pane_id);
        }
        if agent != Some("claude") {
            self.hook_prompts.shift_remove(pane_id);
            self.dropped_prompts.shift_remove(pane_id);
        }
        if agent != Some("claude") || (is_event && *status == AgentStatus::Working) {
            self.late_claude_failure.shift_remove(pane_id);
        } else if is_event && *status != AgentStatus::Working {
            self.drop_prompts(pane_id, at_rest(status));
        }
        if agent != Some("copilot") || (is_event && at_rest(status)) {
            self.copilot_prompted.shift_remove(pane_id);
        }
        if agent == Some("copilot") {
            self.heard.insert(pane_id.to_owned(), status.clone());
            return;
        }
        if agent != Some("claude") {
            self.heard.shift_remove(pane_id);
            return;
        }
        let before = self.heard.get(pane_id).cloned();
        self.heard.insert(pane_id.to_owned(), status.clone());
        if *status == AgentStatus::Working
            && (is_event || before.as_ref().is_some_and(|b| *b != AgentStatus::Working))
        {
            host.claude_busy(pane_id, "herdr", None);
        } else if *status != AgentStatus::Working {
            host.claude_quiet(pane_id, is_event);
        }
    }

    /// Computes the status exposed to the pending input queue (`queueStatus` in `status.ts:361-368`).
    #[must_use]
    pub fn queue_status<H: StatusHubHost>(
        &self,
        host: &H,
        pane_id: &str,
        status: &AgentStatus,
    ) -> AgentStatus {
        let current_agent = self.agent_now.get(pane_id).and_then(Option::as_deref);
        if current_agent == Some("copilot")
            && self
                .stopped_on_hook
                .get(pane_id)
                .is_some_and(|m| m.kind == HookStopKind::Copilot)
            && matches!(status, AgentStatus::Idle | AgentStatus::Done)
        {
            return AgentStatus::Working;
        }
        if current_agent != Some("claude")
            || !matches!(status, AgentStatus::Idle | AgentStatus::Done)
        {
            return status.clone();
        }
        if self.stopped_on_hook.contains_key(pane_id) {
            return AgentStatus::Working;
        }
        if (self.heard.get(pane_id) == Some(&AgentStatus::Working)
            && host.claude_holds_queue(pane_id))
            || host.claude_loop_holds(pane_id)
        {
            AgentStatus::Working
        } else {
            status.clone()
        }
    }

    /// Checks whether the pending queue is currently held for `pane_id` (`queueHeld` in `status.ts:1539-1545`).
    #[must_use]
    pub fn queue_held<H: StatusHubHost>(&self, host: &H, pane_id: &str, fresh: bool) -> bool {
        if !fresh {
            return self.queue_status(host, pane_id, &AgentStatus::Idle) == AgentStatus::Working;
        }
        let current_agent = self.agent_now.get(pane_id).and_then(Option::as_deref);
        if current_agent == Some("copilot") {
            return self
                .stopped_on_hook
                .get(pane_id)
                .is_some_and(|m| m.kind == HookStopKind::Copilot);
        }
        if current_agent != Some("claude") {
            return false;
        }
        if host.claude_loop_holds_now(pane_id) {
            return true;
        }
        (self.rested_on_transcript.contains(pane_id)
            || self.resting_claude(host, pane_id, Some("claude"), &AgentStatus::Working)
                != AgentStatus::Working)
            && !host.claude_rests_on_now(pane_id)
    }

    fn tell_queue<H: StatusHubHost>(&self, host: &mut H, pane_id: &str) {
        if let Some(status) = self.completions.current(pane_id) {
            let qs = self.queue_status(host, pane_id, &status);
            if host.pending_current(pane_id).as_ref() != Some(&qs) {
                host.pending_status(pane_id, qs);
                host.drain_pending(pane_id);
            }
        }
    }

    /// Notifies the hub that a chat prompt was submitted to `pane_id` (`onChatSubmitted`).
    pub fn on_chat_submitted<H: StatusHubHost>(
        &self,
        host: &mut H,
        pane_id: &str,
        prompt: &str,
        sent_at: i64,
    ) {
        if prompt.is_empty()
            || self.agent_now.get(pane_id).and_then(Option::as_deref) != Some("claude")
        {
            return;
        }
        host.claude_busy(pane_id, "chat", Some(sent_at));
    }

    /// Returns whether `tracker` (`"claude"` or `"opencode"`) owns background-wait updates for `pane_id`.
    #[must_use]
    pub fn owns<H: StatusHubHost>(&self, host: &H, pane_id: &str, tracker: &str) -> bool {
        let other = if tracker == "claude" {
            "opencode"
        } else {
            "claude"
        };
        if let Some(agent) = self.agent_now.get(pane_id)
            && agent.as_deref() != Some(other)
        {
            return true;
        }
        if tracker == "claude" {
            !host.opencode_session_live(pane_id)
        } else {
            !host.claude_session_live(pane_id)
        }
    }

    /// Resets background wait state when a tracker detects a new session lifetime.
    pub fn new_lifetime<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        keep: Option<&str>,
    ) {
        let held = self.waits.waiting(pane_id);
        let seen_since = self.event_agent.get(pane_id).and_then(|s| {
            if keep.is_some() && s.agent.as_deref() == keep {
                Some(s.since)
            } else {
                None
            }
        });
        if let Some(since) = seen_since {
            self.waits.reset_before(pane_id, since);
        } else {
            self.waits.reset(pane_id);
        }
        self.claude_agents_changed(host, pane_id, 0, 0, None, held, None, false, true);
    }

    /// Returns the background task count for `pane_id` across Claude, OpenCode, and task agents.
    #[must_use]
    pub fn background_of<H: StatusHubHost>(&self, host: &H, pane_id: &str) -> usize {
        let Some(agent) = self.agent_now.get(pane_id).and_then(Option::as_deref) else {
            return 0;
        };
        if TaskAgent::parse(agent).is_some() {
            return host.task_agent_count_of(pane_id, agent);
        }
        if agent == "claude" {
            return host.claude_count_of(pane_id);
        }
        if agent == "opencode" {
            return host.opencode_count_of(pane_id);
        }
        0
    }

    fn tell_failure<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str, agent: FailureAgent) {
        let thread = if agent == FailureAgent::Codex {
            host.codex_served_thread(pane_id)
        } else {
            None
        };
        let status = self.completions.current(pane_id);
        let rested = matches!(status, Some(AgentStatus::Idle | AgentStatus::Done));
        self.told_failures.insert(
            pane_id.to_owned(),
            ToldFailure {
                agent,
                thread,
                rested,
                notified: false,
            },
        );
        self.broadcast_display_status(host, pane_id, &status.unwrap_or(AgentStatus::Idle));
        self.notify_told_failure(host, pane_id);
    }

    fn notify_told_failure<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        let can_notify = self.told_failures.get(pane_id).is_some_and(|f| !f.notified)
            && !self.waits.waiting(pane_id)
            && self.completions.current(pane_id) != Some(AgentStatus::Blocked)
            && self.cards.status(pane_id, &AgentStatus::Idle) != AgentStatus::Blocked;
        if !can_notify {
            return;
        }
        if let Some(failure) = self.told_failures.get_mut(pane_id) {
            failure.notified = true;
        }
        self.alert(host, pane_id, &AgentStatus::Idle);
        host.push_event(PushEvent::Failed {
            pane_id: pane_id.to_owned(),
            machine_id: None,
            force_notify: false,
        });
    }

    /// Handles Codex app-server served status changes (`onServedStatus`).
    pub fn on_codex_served_changed(&mut self, pane_id: &str, thread_id: Option<&str>) {
        if let Some(failure) = self.told_failures.get(pane_id)
            && failure.agent == FailureAgent::Codex
            && failure.thread.as_deref() != thread_id
        {
            self.told_failures.shift_remove(pane_id);
        }
        if self
            .codex_alert_turn
            .get(pane_id)
            .is_some_and(|t| t.thread.as_deref() != thread_id)
        {
            self.codex_alert_turn.shift_remove(pane_id);
        }
    }

    fn claude_working(&mut self, pane_id: &str) {
        self.claude_failed.shift_remove(pane_id);
        self.claude_fail_held.shift_remove(pane_id);
    }

    fn claude_failed_alert<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        if self.waits.waiting(pane_id) {
            self.claude_fail_held
                .insert(pane_id.to_owned(), self.waits.prompt_at(pane_id));
            return;
        }
        self.claude_fail_held.shift_remove(pane_id);
        host.push_event(PushEvent::Failed {
            pane_id: pane_id.to_owned(),
            machine_id: None,
            force_notify: false,
        });
    }

    fn claude_fail_held_ends<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        self.notify_told_failure(host, pane_id);
        if !self.claude_fail_held.contains_key(pane_id)
            || self.waits.waiting(pane_id)
            || !self.claude_failed.contains(pane_id)
            || self.completions.current(pane_id) != Some(AgentStatus::Idle)
        {
            return;
        }
        self.claude_failed_alert(host, pane_id);
    }

    /// Processes a late Claude transcript turn-end reading (`claudeLate` in `status.ts:515-537`).
    pub fn claude_late<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        end: Option<ClaudeTurnEnd>,
    ) {
        let Some(told) = self.completions.current(pane_id) else {
            return;
        };
        if matches!(told, AgentStatus::Working | AgentStatus::Blocked) {
            return;
        }
        if end == Some(ClaudeTurnEnd::Answered) && self.claude_failed.shift_remove(pane_id) {
            self.claude_fail_held.shift_remove(pane_id);
            let status = self.completions.observe(
                pane_id,
                AgentStatus::Idle,
                Some("claude"),
                Some(TurnRest::Answered),
            );
            let qs = self.queue_status(host, pane_id, &status);
            host.pending_status(pane_id, qs);
            host.drain_pending(pane_id);
            self.waits.status(pane_id, &status, host.now_ms());
            let msg = self.build_pane_status(pane_id, &status, PaneStatusExtras::default());
            self.broadcast_all(host, msg);
            let alerted = alert_status(&status, self.waits.waiting(pane_id));
            self.alert(host, pane_id, &alerted);
            return;
        }
        if end != Some(ClaudeTurnEnd::Failed) || self.claude_failed.contains(pane_id) {
            return;
        }
        self.claude_failed.insert(pane_id.to_owned());
        let status = self.completions.observe(
            pane_id,
            AgentStatus::Idle,
            Some("claude"),
            Some(TurnRest::Failed),
        );
        let qs = self.queue_status(host, pane_id, &status);
        host.pending_status(pane_id, qs);
        host.drain_pending(pane_id);
        self.waits.status(pane_id, &status, host.now_ms());
        let msg = self.build_pane_status(pane_id, &status, PaneStatusExtras::default());
        self.broadcast_all(host, msg);
        let alerted = alert_status(&status, self.waits.waiting(pane_id));
        self.alert(host, pane_id, &alerted);
        if !self.told_failures.contains_key(pane_id) {
            self.claude_failed_alert(host, pane_id);
        }
    }

    /// Processes a Codex turn-end determination (`codexEnded` in `status.ts:1244-1266`).
    pub fn codex_ended<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        end: TurnEndOutcome,
    ) {
        if end == TurnEndOutcome::Answered {
            if !self.codex_failed.shift_remove(pane_id) {
                return;
            }
            let status = self.completions.observe(
                pane_id,
                AgentStatus::Idle,
                Some("codex"),
                Some(TurnRest::Answered),
            );
            let qs = self.queue_status(host, pane_id, &status);
            host.pending_status(pane_id, qs);
            host.drain_pending(pane_id);
            self.waits.status(pane_id, &status, host.now_ms());
            let msg = self.build_pane_status(pane_id, &status, PaneStatusExtras::default());
            self.broadcast_all(host, msg);
            self.alert(host, pane_id, &status);
            return;
        }
        let now = self.completions.current(pane_id);
        if matches!(now, Some(AgentStatus::Working | AgentStatus::Blocked))
            || self.codex_failed.contains(pane_id)
        {
            return;
        }
        self.codex_failed.insert(pane_id.to_owned());
        if let Some(told) = self.codex_alert_turn.get_mut(pane_id) {
            told.after_failure = false;
        }
        let status = self.completions.observe(
            pane_id,
            AgentStatus::Idle,
            Some("codex"),
            Some(TurnRest::Failed),
        );
        let qs = self.queue_status(host, pane_id, &status);
        host.pending_status(pane_id, qs);
        host.drain_pending(pane_id);
        self.waits.status(pane_id, &status, host.now_ms());
        let msg = self.build_pane_status(pane_id, &status, PaneStatusExtras::default());
        self.broadcast_all(host, msg);
        self.alert(host, pane_id, &status);
        if self.told_failures.contains_key(pane_id) {
            self.notify_told_failure(host, pane_id);
        } else {
            host.push_event(PushEvent::Failed {
                pane_id: pane_id.to_owned(),
                machine_id: None,
                force_notify: false,
            });
        }
    }

    /// Processes background subagent/task count updates (`claudeAgentsChanged` in `status.ts:841-856`).
    #[allow(clippy::too_many_arguments)]
    pub fn claude_agents_changed<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        running: usize,
        turn_running: usize,
        prompt_at: Option<i64>,
        reset_hold: bool,
        agent: Option<&str>,
        settled: bool,
        capped: bool,
    ) {
        let now = host.now_ms();
        let changed = self
            .waits
            .running(pane_id, turn_running, prompt_at, capped, settled, now)
            || reset_hold;
        if let Some(held) = self.claude_fail_held.get(pane_id).copied()
            && let Some(p) = prompt_at
            && held.is_none_or(|h| p > h)
        {
            self.claude_fail_held.shift_remove(pane_id);
        }
        if self.settling.as_deref() == Some(pane_id) {
            return;
        }
        if agent == Some("claude")
            && self.agent_now.get(pane_id).and_then(Option::as_deref) == Some("claude")
            && self.heard.get(pane_id) == Some(&AgentStatus::Working)
        {
            let rest_now =
                self.resting_claude(host, pane_id, Some("claude"), &AgentStatus::Working);
            let currently_working = self.completions.current(pane_id) == Some(AgentStatus::Working);
            if currently_working == (rest_now != AgentStatus::Working) {
                self.report_status(host, pane_id, rest_now, Some("claude"), None, None, None);
                return;
            }
        }
        let Some(status) = self.completions.current(pane_id) else {
            return;
        };
        let msg = self.build_pane_status(
            pane_id,
            &status,
            PaneStatusExtras {
                background_tasks: Some(running),
                ..PaneStatusExtras::default()
            },
        );
        self.broadcast_all(host, msg);
        if changed {
            let alerted = alert_status(&status, self.waits.waiting(pane_id));
            self.alert(host, pane_id, &alerted);
            self.claude_fail_held_ends(host, pane_id);
        }
    }

    /// Handles task-agent background count changes (`taskAgents.onChange` in `status.ts:396-405`).
    #[allow(clippy::too_many_arguments)]
    pub fn on_task_agent_changed<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        agent: &str,
        running: usize,
        turn_running: usize,
        prompt_at: Option<i64>,
        capped: bool,
        baseline: bool,
    ) {
        if self.agent_now.get(pane_id).and_then(Option::as_deref) != Some(agent) {
            return;
        }
        if holds_task_turn(Some(agent)) {
            if !baseline {
                self.waits
                    .rested_unseen(pane_id, turn_running, prompt_at, host.now_ms());
            }
            self.claude_agents_changed(
                host,
                pane_id,
                running,
                turn_running,
                prompt_at,
                false,
                None,
                false,
                capped,
            );
        } else if let Some(status) = self.completions.current(pane_id) {
            let msg = self.build_pane_status(
                pane_id,
                &status,
                PaneStatusExtras {
                    background_tasks: Some(running),
                    ..PaneStatusExtras::default()
                },
            );
            self.broadcast_all(host, msg);
        }
    }

    /// Broadcasts a plan summary update for `pane_id`.
    pub fn plan_changed<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        plan: Option<Value>,
    ) {
        if let Some(status) = self.completions.current(pane_id) {
            let msg = self.build_pane_status(
                pane_id,
                &status,
                PaneStatusExtras {
                    plan: Some(plan),
                    ..PaneStatusExtras::default()
                },
            );
            self.broadcast_all(host, msg);
        }
    }

    /// Broadcasts a pane context update for `pane_id`.
    pub fn context_changed<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        context: Option<Value>,
    ) {
        if let Some(status) = self.completions.current(pane_id) {
            let msg = self.build_pane_status(
                pane_id,
                &status,
                PaneStatusExtras {
                    context: Some(context),
                    ..PaneStatusExtras::default()
                },
            );
            self.broadcast_all(host, msg);
        }
    }

    /// Periodic 1-second timer tick: expires background waits and checks post-Stop transcript growth.
    pub fn wait_timer_tick<H: StatusHubHost>(&mut self, host: &mut H) {
        if self.stopped {
            return;
        }
        self.waits_ran_out(host);
        self.hook_turn_went_on(host);
    }

    /// Expires any background waits whose grace or limit elapsed (`waitsRanOut` in `status.ts:858-866`).
    pub fn waits_ran_out<H: StatusHubHost>(&mut self, host: &mut H) {
        let expired = self.waits.tick(host.now_ms());
        for pane_id in expired {
            let Some(status) = self.completions.current(&pane_id) else {
                continue;
            };
            let msg = self.build_pane_status(&pane_id, &status, PaneStatusExtras::default());
            self.broadcast_all(host, msg);
            let alerted = alert_status(&status, self.waiting_on(&pane_id));
            self.alert(host, &pane_id, &alerted);
            self.claude_fail_held_ends(host, &pane_id);
        }
    }

    /// Handles a collector `onStatus` event (`onStatus` in `status.ts:880-957`).
    pub fn on_status<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        read: AgentStatus,
        agent: Option<&str>,
        replay: Option<&ReplayContext>,
        time: Option<CoreStatusTime>,
    ) -> Result<()> {
        if !is_valid_pane_id(pane_id) {
            return Err(StatusError::InvalidPaneId(pane_id.to_owned()));
        }
        host.observe_hook_agent(pane_id, agent);
        if agent != Some("opencode")
            && (replay.is_none() || agent.is_some() || read != AgentStatus::Unknown)
        {
            host.opencode_forget_prompt_state(pane_id);
            if replay.is_none() {
                host.opencode_release_pane(pane_id, None);
            }
        }
        let ran = self.agent_now.get(pane_id).and_then(Clone::clone);
        if replay.is_none() {
            let rev = self.revisions.get(pane_id).copied();
            let epoch = self.finishes.epoch();
            let mut deps = HubSidebarDeps {
                host,
                epoch,
                agent_now: &self.agent_now,
                revisions: &self.revisions,
                remote_hc: self.config.remote_hc,
                desktop_activity: self.config.desktop_activity,
            };
            self.sidebar_turns
                .observe(&mut deps, pane_id, Some(read.as_str()), rev, None);
        }
        if agent != Some("copilot") {
            self.copilot_activity.forget(pane_id);
        }
        self.agent_now
            .insert(pane_id.to_owned(), agent.map(str::to_owned));

        if agent.is_none() {
            let waited = self.cards.waiting(pane_id);
            self.cards.forget(pane_id);
            self.agent_session.shift_remove(pane_id);
            let last_had_agent = self
                .last_panes
                .as_ref()
                .and_then(|m| m.get(pane_id))
                .is_some_and(|p| p.pane.agent.is_some());
            if ran.is_some() || last_had_agent {
                if replay.is_none() {
                    host.forget_browser_token(pane_id, true);
                }
                let exited_at = self.begin_read();
                self.agent_exited.insert(pane_id.to_owned(), exited_at);
                self.agent_changed_at.insert(pane_id.to_owned(), exited_at);
                self.hands_changed(pane_id);
            }
            if let Some(last) = self.last_panes.as_mut().and_then(|m| m.get_mut(pane_id))
                && last.pane.agent.is_some()
            {
                last.pane.agent = None;
                last.pane.agent_session = None;
            }
            if waited {
                self.broadcast_all(host, StatusServerMessage::SessionChanged);
            }
        }

        let was = self.settling.take();
        self.settling = Some(pane_id.to_owned());
        let resumed = host.claude_loop_told(pane_id);
        self.hear_claude(host, pane_id, agent, &read, replay.is_none());
        if agent == Some("claude") {
            host.claude_poll(pane_id);
        }
        self.settling = was;

        let settled_launch = host.launched_settle(pane_id, read.clone());
        let raw = self.resting(host, pane_id, agent, &settled_launch);
        if let Some(rep) = replay
            && !self.completions.replayed(
                pane_id,
                raw.clone(),
                rep.before.clone(),
                rep.agent.as_deref(),
            )
        {
            if host.claude_loop_told(pane_id) != resumed {
                self.tell_queue(host, pane_id);
            }
            return Ok(());
        }

        if agent == Some("copilot") && read == AgentStatus::Working {
            self.copilot_activity.forget(pane_id);
        }

        host.local_agents(&[(pane_id.to_owned(), agent.map(str::to_owned))]);
        if ran.is_some() && agent.is_none() {
            self.sidebar_turns.vacated(pane_id);
        }
        let read_at = self.begin_read();
        if let Some(new_agent) = agent {
            let before_pane = HerdrPane {
                pane_id: pane_id.to_owned(),
                workspace_id: String::new(),
                tab_id: String::new(),
                focused: false,
                cwd: None,
                foreground_cwd: None,
                agent: ran.clone(),
                agent_status: AgentStatus::Unknown,
                agent_session: None,
                agent_kind: None,
                agent_message: None,
            };
            let now_pane = HerdrPane {
                agent: Some(new_agent.to_owned()),
                ..before_pane.clone()
            };
            if changed_hands(&before_pane, &now_pane) {
                self.hands_changed(pane_id);
                self.agent_session.shift_remove(pane_id);
                self.agent_changed_at.insert(pane_id.to_owned(), read_at);
                if let Some(last) = self.last_panes.as_mut().and_then(|m| m.get_mut(pane_id))
                    && last.pane.agent_session.is_some()
                {
                    last.pane.agent_session = None;
                }
            }
        }
        self.agent_now
            .insert(pane_id.to_owned(), agent.map(str::to_owned));
        self.agent_read.insert(pane_id.to_owned(), read_at);
        if self
            .event_agent
            .get(pane_id)
            .is_none_or(|e| e.agent.as_deref() != agent)
        {
            self.event_agent.insert(
                pane_id.to_owned(),
                EventAgentRecord {
                    agent: agent.map(str::to_owned),
                    since: host.now_ms(),
                },
            );
        }
        self.report_status(
            host,
            pane_id,
            raw,
            agent,
            replay.and_then(|r| r.asked_at),
            time,
            None,
        );
        Ok(())
    }

    /// Core status reporting pipeline (`reportStatus` in `status.ts:1049-1103`).
    #[allow(clippy::too_many_arguments)]
    pub fn report_status<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        raw: AgentStatus,
        agent: Option<&str>,
        asked_at: Option<i64>,
        time: Option<CoreStatusTime>,
        claude_end: Option<ClaudeTurnEnd>,
    ) {
        if let Some(told) = self.told_failures.get_mut(pane_id) {
            if Some(told.agent.as_str()) != agent
                || (told.rested && matches!(raw, AgentStatus::Working | AgentStatus::Blocked))
            {
                self.told_failures.shift_remove(pane_id);
            } else if at_rest(&raw) {
                told.rested = true;
            }
        }
        if raw == AgentStatus::Working {
            host.prompt_wait_ended(pane_id);
        }
        host.telemetry_pane_status(pane_id, &raw);
        if raw == AgentStatus::Working || agent != Some("codex") {
            self.codex_failed.shift_remove(pane_id);
        }
        if raw == AgentStatus::Working || agent != Some("claude") {
            self.claude_working(pane_id);
        }
        let claude_failed_now =
            claude_end == Some(ClaudeTurnEnd::Failed) && !self.claude_failed.contains(pane_id);
        if claude_failed_now {
            self.claude_failed.insert(pane_id.to_owned());
        }
        let claude_answered =
            claude_end == Some(ClaudeTurnEnd::Answered) && self.claude_failed.shift_remove(pane_id);
        let failed_rest = (self.codex_failed.contains(pane_id)
            || (agent == Some("claude") && self.claude_failed.contains(pane_id)))
            && raw != AgentStatus::Blocked;
        let observed_input = if failed_rest || claude_answered {
            AgentStatus::Idle
        } else {
            raw
        };
        let turn_rest = if failed_rest {
            Some(TurnRest::Failed)
        } else if claude_answered {
            Some(TurnRest::Answered)
        } else {
            None
        };
        let status = self
            .completions
            .observe(pane_id, observed_input, agent, turn_rest);
        let qs = self.queue_status(host, pane_id, &status);
        if let Some(at) = asked_at {
            host.pending_baseline(pane_id, qs, at);
        } else {
            host.pending_status(pane_id, qs);
        }
        host.drain_pending(pane_id);

        let tracker_kind = match agent {
            Some("claude") => Some("claude"),
            Some("opencode") => Some("opencode"),
            a if holds_task_turn(a) => a,
            _ => None,
        };
        let bg_tasks = if let Some(kind) = tracker_kind {
            let resumed = host.claude_loop_told(pane_id);
            self.settling = Some(pane_id.to_owned());
            match kind {
                "claude" => host.claude_poll(pane_id),
                "opencode" => host.opencode_poll(pane_id),
                _ => host.task_agent_poll(pane_id),
            }
            self.settling = None;
            if host.claude_loop_told(pane_id) != resumed {
                self.tell_queue(host, pane_id);
            }
            self.waits.status(pane_id, &status, host.now_ms());
            Some(match kind {
                "claude" => host.claude_count_of(pane_id),
                "opencode" => host.opencode_count_of(pane_id),
                other => host.task_agent_count_of(pane_id, other),
            })
        } else {
            self.waits.forget(pane_id);
            None
        };

        let msg = self.build_pane_status(
            pane_id,
            &status,
            PaneStatusExtras {
                background_tasks: bg_tasks,
                core_status_time: time,
                ..PaneStatusExtras::default()
            },
        );
        self.broadcast_all(host, msg);
        let alerted = alert_status(&status, self.waiting_on(pane_id));
        self.alert(host, pane_id, &alerted);
        self.notify_told_failure(host, pane_id);

        if claude_failed_now
            && status == AgentStatus::Idle
            && !self.told_failures.contains_key(pane_id)
        {
            self.claude_failed_alert(host, pane_id);
        }
    }

    /// Processes a turn event from an agent hook or app server (`hookTurn` in `status.ts:1113-1181`).
    ///
    /// Keeps `codex`, `copilot`, and `claude` branches; pruned engines (`omo`, `cmd`) are ignored.
    pub fn hook_turn<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        kind: &str,
        event: TurnEvent,
    ) {
        if kind == "codex" {
            if self.agent_now.get(pane_id).and_then(Option::as_deref) != Some("codex") {
                return;
            }
            let previous = self.codex_alert_turn.get(pane_id).cloned();
            let thread = host.codex_served_thread(pane_id);
            if event.turn == TurnPhase::Began {
                let after_failure = self.codex_failed.contains(pane_id);
                self.codex_alert_turn.insert(
                    pane_id.to_owned(),
                    CodexAlertTurn {
                        prompt: event.prompt,
                        thread,
                        failed: false,
                        after_failure,
                    },
                );
                if self.told_failures.shift_remove(pane_id).is_some() {
                    let next = if self.completions.current(pane_id) == Some(AgentStatus::Blocked) {
                        AgentStatus::Blocked
                    } else {
                        AgentStatus::Working
                    };
                    self.broadcast_display_status(host, pane_id, &next);
                    self.alert(host, pane_id, &next);
                }
                return;
            }
            if !event.failed
                || previous
                    .as_ref()
                    .and_then(|p| p.prompt.as_ref())
                    .is_some_and(|prev_p| event.prompt.as_ref() != Some(prev_p))
                || previous.as_ref().is_some_and(|p| p.failed)
            {
                return;
            }
            self.codex_alert_turn.insert(
                pane_id.to_owned(),
                CodexAlertTurn {
                    prompt: event.prompt,
                    thread,
                    failed: true,
                    after_failure: false,
                },
            );
            if !self.codex_failed.contains(pane_id)
                || previous.as_ref().is_some_and(|p| p.after_failure)
            {
                self.tell_failure(host, pane_id, FailureAgent::Codex);
            }
            return;
        }

        if kind == "copilot" {
            self.copilot_hook_turn(host, pane_id, event);
            return;
        }

        if kind != "claude"
            || self.agent_now.get(pane_id).and_then(Option::as_deref) != Some("claude")
        {
            return;
        }

        let open = self.hook_prompts.get(pane_id).cloned().unwrap_or_default();
        if event.turn == TurnPhase::Began {
            self.late_claude_failure.shift_remove(pane_id);
            self.told_failures.shift_remove(pane_id);
            let mut next = open;
            next.push(event.prompt);
            self.hook_prompts.insert(pane_id.to_owned(), next);
            self.hook_rest_ends(host, pane_id);
            return;
        }

        let at = open.iter().position(|p| p == &event.prompt);
        if event.failed {
            if let Some(ref prompt) = event.prompt {
                if at.is_none()
                    && (!open.is_empty()
                        || self.late_claude_failure.get(pane_id).map(String::as_str)
                            != Some(prompt.as_str()))
                {
                    return;
                }
                let mut seen: Vec<String> = self
                    .told_claude_prompts
                    .get(pane_id)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                if seen.iter().any(|p| p == prompt) {
                    return;
                }
                seen.push(prompt.clone());
                let start = seen.len().saturating_sub(PROMPT_HISTORY_CAP);
                let capped: IndexSet<String> = seen.into_iter().skip(start).collect();
                self.told_claude_prompts.insert(pane_id.to_owned(), capped);
            } else if self.told_failures.contains_key(pane_id) {
                return;
            }
            if at.is_some_and(|idx| idx + 1 < open.len()) {
                host.push_event(PushEvent::Failed {
                    pane_id: pane_id.to_owned(),
                    machine_id: None,
                    force_notify: true,
                });
            } else if !self.claude_failed.contains(pane_id) || at.is_some() {
                self.tell_failure(host, pane_id, FailureAgent::Claude);
            }
            return;
        }

        if at.is_none()
            && let Some(ref prompt) = event.prompt
            && self
                .dropped_prompts
                .get_mut(pane_id)
                .is_some_and(|set| set.shift_remove(prompt))
        {
            return;
        }
        let left = match at {
            Some(idx) => open[idx + 1..].to_vec(),
            None => open,
        };
        if !left.is_empty() {
            self.hook_prompts.insert(pane_id.to_owned(), left);
            return;
        }
        self.hook_prompts.shift_remove(pane_id);
        let Some(path) = host.claude_session_live_path(pane_id) else {
            return;
        };
        let Some(file) = host.stat_plain_file(&path) else {
            return;
        };
        if self.completions.current(pane_id) != Some(AgentStatus::Working) {
            return;
        }
        self.stopped_on_hook.insert(
            pane_id.to_owned(),
            HookStopMark {
                kind: HookStopKind::Claude,
                path,
                id: file.id,
                size: file.size,
            },
        );
        self.report_status(
            host,
            pane_id,
            AgentStatus::Idle,
            Some("claude"),
            None,
            None,
            None,
        );
    }

    fn copilot_hook_turn<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        event: TurnEvent,
    ) {
        if self.agent_now.get(pane_id).and_then(Option::as_deref) != Some("copilot") {
            return;
        }
        if event.turn == TurnPhase::Began {
            self.copilot_prompted.insert(pane_id.to_owned());
            self.hook_rest_ends(host, pane_id);
            return;
        }
        if !self.copilot_prompted.shift_remove(pane_id) {
            return;
        }
        let Some(transcript) = event.transcript else {
            return;
        };
        let Some(file) = host.stat_plain_file(&transcript) else {
            return;
        };
        if self.completions.current(pane_id) != Some(AgentStatus::Working) {
            return;
        }
        self.stopped_on_hook.insert(
            pane_id.to_owned(),
            HookStopMark {
                kind: HookStopKind::Copilot,
                path: transcript,
                id: file.id,
                size: file.size,
            },
        );
        self.report_status(
            host,
            pane_id,
            AgentStatus::Idle,
            Some("copilot"),
            None,
            None,
            None,
        );
    }

    fn hook_rest_ends<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        let Some(stopped) = self.stopped_on_hook.shift_remove(pane_id) else {
            return;
        };
        if self.heard.get(pane_id) == Some(&AgentStatus::Working) {
            let next = self.resting(
                host,
                pane_id,
                Some(stopped.kind.as_str()),
                &AgentStatus::Working,
            );
            self.report_status(
                host,
                pane_id,
                next,
                Some(stopped.kind.as_str()),
                None,
                None,
                None,
            );
        }
    }

    /// Checks whether any hook-stopped Claude or Copilot pane answered again in its transcript
    /// (`hookTurnWentOn` in `status.ts:1217-1241`).
    pub fn hook_turn_went_on<H: StatusHubHost>(&mut self, host: &mut H) {
        let pane_ids: Vec<String> = self.stopped_on_hook.keys().cloned().collect();
        for pane_id in pane_ids {
            let Some(mark) = self.stopped_on_hook.get(&pane_id).cloned() else {
                continue;
            };
            let Some(file) = host.stat_plain_file(&mark.path) else {
                continue;
            };
            if file.id != mark.id || file.size <= mark.size {
                continue;
            }
            let diff = file.size.saturating_sub(mark.size);
            let length = usize::try_from(diff.min(WENT_ON_READ as u64)).unwrap_or(WENT_ON_READ);
            let Ok(bytes) = host.read_file_slice(&mark.path, mark.size, length) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let whole = match text.rfind('\n') {
                Some(pos) => &text[..=pos],
                None => "",
            };
            if whole.is_empty() && length == WENT_ON_READ {
                self.hook_rest_ends(host, &pane_id);
                continue;
            }
            let expected_type = mark.kind.continuation_entry_type();
            let answered = whole.split('\n').any(|line| {
                serde_json::from_str::<Value>(line)
                    .ok()
                    .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
                    .is_some_and(|t| t == expected_type)
            });
            if answered {
                self.hook_rest_ends(host, &pane_id);
            } else if let Some(entry) = self.stopped_on_hook.get_mut(&pane_id) {
                entry.size = entry.size.saturating_add(whole.len() as u64);
            }
        }
    }

    /// Handles a pane focus event (`onFocus` in `status.ts:1317-1325`).
    pub fn on_focus<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str, passing: bool) {
        self.broadcast_all(host, StatusServerMessage::SessionChanged);
        if passing {
            return;
        }
        self.broadcast_all(
            host,
            StatusServerMessage::PaneFocused {
                pane_id: pane_id.to_owned(),
            },
        );
        if !self.completions.seen(pane_id) {
            return;
        }
        let qs = self.queue_status(host, pane_id, &AgentStatus::Idle);
        host.pending_status(pane_id, qs);
        host.drain_pending(pane_id);
        let msg = self.build_pane_status(pane_id, &AgentStatus::Idle, PaneStatusExtras::default());
        self.broadcast_all(host, msg);
        let alerted = alert_status(&AgentStatus::Idle, self.waiting_on(pane_id));
        self.alert(host, pane_id, &alerted);
    }

    /// Cleans up all per-pane tracking when a pane ends or closes (`paneGone` in `status.ts:1270-1311`).
    fn pane_gone<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        self.sidebar_turns.vacated(pane_id);
        self.copilot_activity.forget(pane_id);
        self.cards.forget(pane_id);
        host.forget_prompt_asking(pane_id);
        if let Some(panes) = self.last_panes.as_mut() {
            panes.shift_remove(pane_id);
        }
        self.revisions.shift_remove(pane_id);
        let closed_at = self.begin_read();
        self.pane_closed.insert(pane_id.to_owned(), closed_at);
        self.codex_failed.shift_remove(pane_id);
        self.claude_working(pane_id);
        host.opencode_forget_prompt_state(pane_id);
        host.opencode_release_pane(pane_id, None);
        self.finishes.ended(pane_id);
        if let Some(provider) = host.usage_login_ended(pane_id) {
            host.usage_invalidate(&provider);
        }
        host.hold_pending_pane(
            pane_id,
            PendingFault {
                code: "pane_not_found".to_owned(),
                message: "The pane ended; its pending messages were not sent".to_owned(),
            },
        );
        host.pending_forget(pane_id);
        self.waits.forget(pane_id);
        host.task_agent_forget(pane_id);
        self.completions.forget(pane_id);
        self.heard.shift_remove(pane_id);
        self.rested_on_transcript.shift_remove(pane_id);
        self.stopped_on_hook.shift_remove(pane_id);
        self.hook_prompts.shift_remove(pane_id);
        self.copilot_prompted.shift_remove(pane_id);
        self.dropped_prompts.shift_remove(pane_id);
        self.late_claude_failure.shift_remove(pane_id);
        self.told_claude_prompts.shift_remove(pane_id);
        self.told_failures.shift_remove(pane_id);
        self.codex_alert_turn.shift_remove(pane_id);
        self.agent_now.shift_remove(pane_id);
        let read_at = self.begin_read();
        self.agent_read.insert(pane_id.to_owned(), read_at);
        self.agent_exited.shift_remove(pane_id);
        self.agent_session.shift_remove(pane_id);
        self.agent_changed_at.shift_remove(pane_id);
        self.card_follow_up.shift_remove(pane_id);
        self.event_agent.shift_remove(pane_id);
        host.forget_pane_transcript_state(pane_id);
    }

    /// Handles a pane that exited on its own (`onPaneEnded` in `status.ts:1406-1412`).
    pub fn on_pane_ended<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        self.pane_gone(host, pane_id);
        host.forget_browser_token(pane_id, false);
        host.pane_vacated(pane_id);
        self.broadcast_all(
            host,
            StatusServerMessage::PaneExited {
                pane_id: pane_id.to_owned(),
            },
        );
        host.push_event(PushEvent::Ended {
            pane_id: pane_id.to_owned(),
        });
    }

    /// Handles a pane explicitly closed by the user (`onPaneClosed` in `status.ts:1413-1418`).
    pub fn on_pane_closed<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str) {
        self.pane_gone(host, pane_id);
        host.forget_browser_token(pane_id, false);
        host.pane_vacated(pane_id);
        host.push_event(PushEvent::Closed {
            pane_id: pane_id.to_owned(),
        });
    }

    /// Handles a `herdr-core` holder-lost event with burst suppression (`onHolderLost` in `status.ts:1419-1426`).
    pub fn on_holder_lost<H: StatusHubHost>(&mut self, host: &mut H) {
        let at = host.now_ms();
        if self
            .holder_lost_at
            .is_some_and(|prev| at.saturating_sub(prev) < HOLDER_LOST_QUIET_MS)
        {
            return;
        }
        self.holder_lost_at = Some(at);
        self.broadcast_all(host, StatusServerMessage::TerminalsLost);
        host.push_event(PushEvent::TerminalsLost);
    }

    /// Handles a pane move (`onPaneMoved` in `status.ts:1427-1457`).
    pub fn on_pane_moved<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        from: &str,
        to: &str,
        status: AgentStatus,
    ) {
        host.move_browser_token(from, to);
        for pane in self.alert_roster.values_mut() {
            if pane.as_deref() == Some(from) {
                *pane = Some(to.to_owned());
            }
        }
        self.sidebar_turns.vacated(from);
        host.pane_vacated(from);
        let renumber = self.finishes.moved(from, to);
        if let Some(v) = self.codex_alert_turn.shift_remove(from) {
            self.codex_alert_turn.insert(to.to_owned(), v);
        }
        if let Some(v) = self.told_failures.shift_remove(from) {
            self.told_failures.insert(to.to_owned(), v);
        }
        if let Some(v) = self.told_claude_prompts.shift_remove(from) {
            self.told_claude_prompts.insert(to.to_owned(), v);
        }
        if self.claude_failed.shift_remove(from) {
            self.claude_failed.insert(to.to_owned());
        }
        if self.codex_failed.shift_remove(from) {
            self.codex_failed.insert(to.to_owned());
        }
        if let Some(v) = self.stopped_on_hook.shift_remove(from) {
            self.stopped_on_hook.insert(to.to_owned(), v);
        }
        if let Some(v) = self.hook_prompts.shift_remove(from) {
            self.hook_prompts.insert(to.to_owned(), v);
        }
        if self.copilot_prompted.shift_remove(from) {
            self.copilot_prompted.insert(to.to_owned());
        }
        if let Some(v) = self.dropped_prompts.shift_remove(from) {
            self.dropped_prompts.insert(to.to_owned(), v);
        }
        if let Some(v) = self.late_claude_failure.shift_remove(from) {
            self.late_claude_failure.insert(to.to_owned(), v);
        }
        if let Some(v) = self.claude_fail_held.shift_remove(from) {
            self.claude_fail_held.insert(to.to_owned(), v);
        }
        host.seen_moved(from, to, renumber);
        self.broadcast_all(
            host,
            StatusServerMessage::PaneMoved {
                from: from.to_owned(),
                to: to.to_owned(),
            },
        );
        let push_status = if self.cards.waiting(from) {
            AgentStatus::Unknown
        } else {
            status
        };
        host.push_event(PushEvent::Moved {
            from: from.to_owned(),
            to: to.to_owned(),
            status: push_status,
        });
        host.pane_moved(from, to);
    }

    /// Broadcasts a structural layout/tab/workspace change (`onStructureChange` in `status.ts:1458`).
    pub fn on_structure_change<H: StatusHubHost>(&mut self, host: &mut H) {
        self.broadcast_all(host, StatusServerMessage::SessionChanged);
    }

    /// Processes a collector baseline snapshot (`onBaseline` in `status.ts:1326-1382`).
    pub fn on_baseline<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        panes: &[RawPane],
        newer: &IndexSet<String>,
        asked_at: i64,
        created: &IndexMap<String, AgentStatus>,
        _tabs: &[TabInfo],
    ) {
        let mut roster: IndexMap<String, Option<String>> = IndexMap::new();
        for rp in panes {
            if let Some(ref tid) = rp.terminal_id
                && !tid.is_empty()
            {
                if roster.contains_key(tid) {
                    roster.insert(tid.clone(), None);
                } else {
                    roster.insert(tid.clone(), Some(rp.pane.pane_id.clone()));
                }
            }
        }
        for (terminal, pane) in &roster {
            if let (Some(Some(before)), Some(after)) = (self.alert_roster.get(terminal), pane)
                && before != after
            {
                host.move_browser_token(before, after);
            }
        }
        let with_agent: IndexSet<String> = panes
            .iter()
            .filter(|rp| rp.pane.agent.is_some())
            .map(|rp| rp.pane.pane_id.clone())
            .collect();
        let present_ids: IndexSet<String> =
            panes.iter().map(|rp| rp.pane.pane_id.clone()).collect();
        let mut keep_ids = with_agent.clone();
        for rp in panes {
            if newer.contains(&rp.pane.pane_id) {
                keep_ids.insert(rp.pane.pane_id.clone());
            }
        }
        host.keep_browser_tokens(&keep_ids, asked_at, &present_ids, &with_agent);

        let now = host.now_ms();
        let projected: Vec<RawPane> = panes
            .iter()
            .map(|rp| {
                let mut next = rp.clone();
                next.pane.agent_status = self.resting(
                    host,
                    &rp.pane.pane_id,
                    rp.pane.agent.as_deref(),
                    &rp.pane.agent_status,
                );
                next
            })
            .collect();
        for rp in &projected {
            if matches!(rp.pane.agent.as_deref(), Some("claude" | "opencode"))
                || holds_task_turn(rp.pane.agent.as_deref())
            {
                self.waits
                    .seed(&rp.pane.pane_id, &rp.pane.agent_status, now);
            }
        }

        let mut reported_by_pane: IndexMap<String, AgentStatus> = IndexMap::new();
        let mut alerted: Vec<(RawPane, AgentStatus)> = Vec::with_capacity(projected.len());
        for rp in &projected {
            let rep = alert_status(&rp.pane.agent_status, self.waiting_on(&rp.pane.pane_id));
            let card_st = self.cards.status(&rp.pane.pane_id, &rep);
            reported_by_pane.insert(rp.pane.pane_id.clone(), rep);
            alerted.push((rp.clone(), card_st));
        }

        for (rp, card_st) in &alerted {
            if let Some(began) = created.get(&rp.pane.pane_id) {
                host.push_event(PushEvent::FirstStatus {
                    pane_id: rp.pane.pane_id.clone(),
                    began: began.clone(),
                    status: card_st.clone(),
                    machine_id: "local".to_owned(),
                    reported: reported_by_pane.get(&rp.pane.pane_id).cloned(),
                });
            }
        }

        let present_set: IndexSet<&str> = alerted
            .iter()
            .map(|(rp, _)| rp.pane.pane_id.as_str())
            .collect();
        for (rp, card_st) in &alerted {
            if *card_st == AgentStatus::Blocked
                && let Some(ref tid) = rp.terminal_id
                && let Some(Some(before)) = self.alert_roster.get(tid)
                && roster.get(tid).and_then(Option::as_deref) == Some(rp.pane.pane_id.as_str())
                && !present_set.contains(before.as_str())
            {
                host.push_event(PushEvent::MovedQuestion {
                    from: before.clone(),
                    to: rp.pane.pane_id.clone(),
                    has_newer_event: newer.contains(&rp.pane.pane_id),
                });
            }
        }
        self.alert_roster = roster;

        host.push_event(PushEvent::Seed {
            pane_ids: alerted
                .iter()
                .map(|(rp, _)| rp.pane.pane_id.clone())
                .collect(),
            reported: reported_by_pane,
        });
        host.push_event(PushEvent::Gone {
            present_pane_ids: projected.iter().map(|rp| rp.pane.pane_id.clone()).collect(),
            newer: newer.iter().cloned().collect(),
        });

        for rp in &projected {
            if newer.contains(&rp.pane.pane_id) {
                continue;
            }
            host.telemetry_pane_status(&rp.pane.pane_id, &rp.pane.agent_status);
            let read_ok = matches!(
                rp.pane.agent_status,
                AgentStatus::Idle | AgentStatus::Done | AgentStatus::Working
            );
            let status = if read_ok {
                rp.pane.agent_status.clone()
            } else {
                self.completions
                    .current(&rp.pane.pane_id)
                    .unwrap_or_else(|| rp.pane.agent_status.clone())
            };
            if read_ok || status != AgentStatus::Working {
                let qs = self.queue_status(host, &rp.pane.pane_id, &status);
                host.pending_baseline(&rp.pane.pane_id, qs, asked_at);
            }
            host.drain_pending(&rp.pane.pane_id);
        }
    }

    /// Reconciles native OpenCode ownership against a reconciled pane roster (`onReconciled`).
    pub fn on_reconciled<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        panes: &[HerdrPane],
        shell_snapshot_panes: &IndexSet<String>,
        verification_checkpoint: Option<u64>,
    ) {
        let verified: IndexSet<String> = host.opencode_verified_panes().into_iter().collect();
        for pane in panes {
            if !verified.contains(&pane.pane_id) {
                continue;
            }
            let in_shell = shell_snapshot_panes.contains(&pane.pane_id);
            let left = if pane.agent.as_deref() == Some("opencode") {
                in_shell
            } else {
                pane.agent.is_some() || pane.agent_status != AgentStatus::Unknown || in_shell
            };
            if left {
                host.opencode_release_pane(&pane.pane_id, verification_checkpoint);
            }
        }
        host.reconciled_agents(panes);
    }

    /// Evaluates which verified OpenCode panes have only the shell in front (double-checked,
    /// respecting Ctrl+Z stopped jobs and skipping on Windows).
    pub fn detect_opencode_shell_alone<H: StatusHubHost>(
        &self,
        host: &mut H,
        panes: &[HerdrPane],
    ) -> IndexSet<String> {
        let mut shell_panes = IndexSet::new();
        if self.config.is_win32 || self.stopped {
            return shell_panes;
        }
        let verified: IndexSet<String> = host.opencode_verified_panes().into_iter().collect();
        for pane in panes {
            if self.stopped || !verified.contains(&pane.pane_id) {
                continue;
            }
            let matches_candidate = match pane.agent.as_deref() {
                Some(a) => a == "opencode",
                None => pane.agent_status == AgentStatus::Unknown,
            };
            if !matches_candidate {
                continue;
            }
            let info = host.pane_process_info(&pane.pane_id);
            let Some(shell_pid) = shell_alone(info.as_ref()) else {
                continue;
            };
            if host.stopped_agent_job(shell_pid, "opencode", &pane.pane_id) {
                continue;
            }
            let again = host.pane_process_info(&pane.pane_id);
            if shell_alone(again.as_ref()) == Some(shell_pid) {
                shell_panes.insert(pane.pane_id.clone());
            }
        }
        shell_panes
    }

    /// Processes a collector resync after dropped events (`onResync` in `status.ts:1393-1405`).
    pub fn on_resync<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        panes: &[RawPane],
        newer: &IndexSet<String>,
        asked_at: i64,
    ) {
        let projected: Vec<HerdrPane> = panes
            .iter()
            .map(|rp| {
                let mut p = rp.pane.clone();
                p.agent_status =
                    self.resting(host, &p.pane_id, p.agent.as_deref(), &p.agent_status);
                p
            })
            .collect();
        let newer_std: HashSet<String> = newer.iter().cloned().collect();
        self.finishes
            .resync(&mut self.completions, &projected, &newer_std);

        let now = host.now_ms();
        let mut reported_by_pane: IndexMap<String, AgentStatus> = IndexMap::new();
        let mut pane_ids = Vec::with_capacity(panes.len());
        for rp in panes {
            let settled = self
                .completions
                .current(&rp.pane.pane_id)
                .unwrap_or_else(|| rp.pane.agent_status.clone());
            if !newer.contains(&rp.pane.pane_id) {
                let qs = self.queue_status(host, &rp.pane.pane_id, &settled);
                host.pending_baseline(&rp.pane.pane_id, qs, asked_at);
                if matches!(rp.pane.agent.as_deref(), Some("claude" | "opencode"))
                    || holds_task_turn(rp.pane.agent.as_deref())
                {
                    self.waits.status(&rp.pane.pane_id, &settled, now);
                }
            }
            host.drain_pending(&rp.pane.pane_id);
            let rep = alert_status(&settled, self.waiting_on(&rp.pane.pane_id));
            reported_by_pane.insert(rp.pane.pane_id.clone(), rep);
            pane_ids.push(rp.pane.pane_id.clone());
        }

        host.push_event(PushEvent::Resync {
            pane_ids,
            newer: newer.iter().cloned().collect(),
            machine_id: "local".to_owned(),
            reported: reported_by_pane,
        });
    }

    /// Applies a raw snapshot read, handling out-of-order snapshot rejection, `changed_hands`,
    /// stale pane cleanup, and failed-rest normalization (`rawSnapshot` in `status.ts:545-675`).
    pub fn apply_raw_snapshot<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        raw: RawSnapshot,
        read_id: u64,
        title_read: u64,
        sidebar_before: Option<&SidebarCheckpoint>,
    ) -> RawSnapshot {
        if self.stopped {
            return raw;
        }
        if let Some(before) = sidebar_before {
            for rp in &raw.panes {
                if self.agent_read.get(&rp.pane.pane_id).copied().unwrap_or(0) <= read_id {
                    let epoch = self.finishes.epoch();
                    let mut deps = HubSidebarDeps {
                        host,
                        epoch,
                        agent_now: &self.agent_now,
                        revisions: &self.revisions,
                        remote_hc: self.config.remote_hc,
                        desktop_activity: self.config.desktop_activity,
                    };
                    self.sidebar_turns.observe(
                        &mut deps,
                        &rp.pane.pane_id,
                        Some(rp.pane.agent_status.as_str()),
                        rp.revision,
                        Some(before),
                    );
                }
            }
        }

        // Normalize failed rests on codex/claude (`failedRests` in status.ts:539-544).
        let mut named = raw;
        if !self.codex_failed.is_empty() || !self.claude_failed.is_empty() {
            for rp in &mut named.panes {
                let is_failed = (rp.pane.agent.as_deref() == Some("codex")
                    && self.codex_failed.contains(&rp.pane.pane_id))
                    || (rp.pane.agent.as_deref() == Some("claude")
                        && self.claude_failed.contains(&rp.pane.pane_id));
                if is_failed
                    && matches!(
                        rp.pane.agent_status,
                        AgentStatus::Done | AgentStatus::Unknown
                    )
                {
                    rp.pane.agent_status = AgentStatus::Idle;
                }
            }
            for ag in &mut named.agents {
                let is_failed = (ag.agent.as_deref() == Some("codex")
                    && self.codex_failed.contains(&ag.pane_id))
                    || (ag.agent.as_deref() == Some("claude")
                        && self.claude_failed.contains(&ag.pane_id));
                if is_failed && matches!(ag.agent_status, AgentStatus::Done | AgentStatus::Unknown)
                {
                    ag.agent_status = AgentStatus::Idle;
                }
            }
        }

        let newest = title_read > self.title_applied;
        if newest {
            self.title_applied = title_read;
        }
        let ids: IndexSet<String> = named
            .panes
            .iter()
            .map(|rp| rp.pane.pane_id.clone())
            .collect();

        if newest {
            let mut next_last = IndexMap::new();
            for rp in &named.panes {
                if self.pane_closed.get(&rp.pane.pane_id).copied().unwrap_or(0) >= read_id {
                    continue;
                }
                let mut adjusted = rp.clone();
                if self
                    .agent_exited
                    .get(&rp.pane.pane_id)
                    .copied()
                    .unwrap_or(0)
                    > read_id
                {
                    adjusted.pane.agent = None;
                    adjusted.pane.agent_session = None;
                } else if self
                    .agent_changed_at
                    .get(&rp.pane.pane_id)
                    .copied()
                    .unwrap_or(0)
                    > read_id
                {
                    adjusted.pane.agent_session = None;
                }
                if let Some(rev) = adjusted.revision {
                    self.revisions.insert(adjusted.pane.pane_id.clone(), rev);
                }
                next_last.insert(adjusted.pane.pane_id.clone(), adjusted);
            }
            self.last_panes = Some(next_last);

            let expired_closed: Vec<String> = self
                .pane_closed
                .iter()
                .filter(|&(_, &closed)| closed <= read_id)
                .map(|(id, _)| id.clone())
                .collect();
            for pane_id in expired_closed {
                self.pane_closed.shift_remove(&pane_id);
                if !ids.contains(&pane_id) {
                    self.agent_lifetime.shift_remove(&pane_id);
                    self.agent_session.shift_remove(&pane_id);
                    self.agent_changed_at.shift_remove(&pane_id);
                }
            }

            let stale_sessions: Vec<String> = self
                .agent_session
                .keys()
                .filter(|id| {
                    !ids.contains(id.as_str())
                        && self.agent_read.get(id.as_str()).copied().unwrap_or(0) <= read_id
                })
                .cloned()
                .collect();
            for pane_id in stale_sessions {
                self.agent_session.shift_remove(&pane_id);
                self.agent_changed_at.shift_remove(&pane_id);
            }

            for rp in &named.panes {
                let pane_id = &rp.pane.pane_id;
                if self.pane_closed.get(pane_id).copied().unwrap_or(0) >= read_id
                    || self.agent_exited.get(pane_id).copied().unwrap_or(0) > read_id
                    || self.agent_changed_at.get(pane_id).copied().unwrap_or(0) > read_id
                {
                    continue;
                }
                let known_agent = self.agent_now.get(pane_id).and_then(Clone::clone);
                if self.agent_read.get(pane_id).copied().unwrap_or(0) > read_id
                    && known_agent != rp.pane.agent
                {
                    continue;
                }
                let previous_session = self.agent_session.get(pane_id).cloned();
                let reported_session = rp.pane.agent.as_deref().and_then(|a| {
                    rp.pane
                        .agent_session
                        .as_ref()
                        .filter(|s| s.agent == a)
                        .cloned()
                });
                let before_stub = HerdrPane {
                    pane_id: pane_id.clone(),
                    workspace_id: String::new(),
                    tab_id: String::new(),
                    focused: false,
                    cwd: None,
                    foreground_cwd: None,
                    agent: known_agent,
                    agent_status: AgentStatus::Unknown,
                    agent_session: previous_session.clone(),
                    agent_kind: None,
                    agent_message: None,
                };
                let after_stub = HerdrPane {
                    agent: rp.pane.agent.clone(),
                    agent_session: reported_session.clone(),
                    ..before_stub.clone()
                };
                if changed_hands(&before_stub, &after_stub) {
                    self.hands_changed(pane_id);
                }
                if rp.pane.agent.is_none() {
                    self.agent_session.shift_remove(pane_id);
                } else if let Some(rep) = reported_session {
                    self.agent_session.insert(pane_id.clone(), rep);
                } else if previous_session
                    .as_ref()
                    .is_some_and(|s| Some(s.agent.as_str()) != rp.pane.agent.as_deref())
                {
                    self.agent_session.shift_remove(pane_id);
                }
            }

            let folders: Vec<String> = named
                .panes
                .iter()
                .flat_map(|rp| [rp.pane.cwd.clone(), rp.pane.foreground_cwd.clone()])
                .flatten()
                .collect();
            host.note_pane_folders(&folders);
        }

        let gone_agents: Vec<String> = self
            .agent_now
            .keys()
            .filter(|id| {
                !ids.contains(id.as_str())
                    && self.agent_read.get(id.as_str()).copied().unwrap_or(0) <= read_id
            })
            .cloned()
            .collect();
        for pane_id in gone_agents {
            self.sidebar_turns.vacated(&pane_id);
            self.codex_failed.shift_remove(&pane_id);
            self.agent_now.shift_remove(&pane_id);
            self.agent_read.shift_remove(&pane_id);
            self.agent_exited.shift_remove(&pane_id);
            self.agent_lifetime.shift_remove(&pane_id);
            self.agent_session.shift_remove(&pane_id);
            self.agent_changed_at.shift_remove(&pane_id);
            self.event_agent.shift_remove(&pane_id);
            self.heard.shift_remove(&pane_id);
            self.rested_on_transcript.shift_remove(&pane_id);
            self.stopped_on_hook.shift_remove(&pane_id);
            self.hook_prompts.shift_remove(&pane_id);
            self.copilot_prompted.shift_remove(&pane_id);
            self.dropped_prompts.shift_remove(&pane_id);
            self.late_claude_failure.shift_remove(&pane_id);
            self.told_claude_prompts.shift_remove(&pane_id);
            self.told_failures.shift_remove(&pane_id);
            self.codex_alert_turn.shift_remove(&pane_id);
        }

        for rp in &named.panes {
            let pane_id = &rp.pane.pane_id;
            if self.agent_read.get(pane_id).copied().unwrap_or(0) > read_id {
                continue;
            }
            host.observe_hook_agent(pane_id, rp.pane.agent.as_deref());
            self.agent_now
                .insert(pane_id.clone(), rp.pane.agent.clone());
            self.agent_read.insert(pane_id.clone(), read_id);
            self.hear_claude(
                host,
                pane_id,
                rp.pane.agent.as_deref(),
                &rp.pane.agent_status,
                false,
            );
        }

        for rp in &mut named.panes {
            let pane_id = &rp.pane.pane_id;
            rp.pane.agent_status = host.launched_settle(pane_id, rp.pane.agent_status.clone());
            if !self.config.remote_hc
                && !self.stopped
                && rp.pane.agent.as_deref() == Some("claude")
                && self.agent_now.get(pane_id).and_then(Option::as_deref) == Some("claude")
            {
                host.claude_poll(pane_id);
            }
            if !self.config.remote_hc
                && self.agent_read.get(pane_id).copied() == Some(read_id)
                && rp.pane.agent_status == AgentStatus::Working
                && self.resting_claude(
                    host,
                    pane_id,
                    rp.pane.agent.as_deref(),
                    &AgentStatus::Working,
                ) != AgentStatus::Working
            {
                self.rested_on_transcript.insert(pane_id.clone());
            }
        }

        named
    }

    /// Produces a delivery snapshot (without waiting-card or failure-display overlays)
    /// (`deliverySnapshot` in `status.ts:689-713`).
    pub fn delivery_snapshot<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        raw: RawSnapshot,
    ) -> StatusSnapshot {
        let order = host.order_sequence_read();
        let identity_before = self.finishes.herdr_identity();
        let ticket = self.completions.begin_snapshot_read();
        self.title_reads = self.title_reads.saturating_add(1);
        let title_read = self.title_reads;
        let read_id = self.begin_read();
        let before_sidebar = self.sidebar_checkpoint();

        let applied =
            self.apply_raw_snapshot(host, raw, read_id, title_read, Some(&before_sidebar));
        let resting_panes: Vec<HerdrPane> = applied
            .panes
            .iter()
            .map(|rp| {
                let mut p = rp.pane.clone();
                p.agent_status =
                    self.resting(host, &p.pane_id, p.agent.as_deref(), &p.agent_status);
                p
            })
            .collect();
        let session_raw = SessionSnapshot {
            panes: resting_panes,
            agents: applied.agents.clone(),
        };
        let completed = self
            .completions
            .finish_snapshot_read(ticket, &session_raw, None);

        let identity_after = self.finishes.herdr_identity();
        let lifetime = match (&identity_before, &identity_after) {
            (Some(a), Some(b)) if a == b => Some(herdr_lifetime(a)),
            _ => None,
        };

        let meta_by_id: IndexMap<&str, &RawPane> = applied
            .panes
            .iter()
            .map(|rp| (rp.pane.pane_id.as_str(), rp))
            .collect();
        let finished = self.finishes.snapshot(&completed, &self.completions);

        let mut panes = Vec::with_capacity(finished.panes.len());
        for fp in finished.panes {
            let pane_id = &fp.pane.pane_id;
            let bg = self.background_of(host, pane_id);
            let waiting = self.waiting_on(pane_id);
            let plan = host.plan_summary_of(pane_id);
            let context = host
                .hook_context_of(pane_id, fp.pane.agent.as_deref())
                .or_else(|| host.plan_context_of(pane_id));
            let tracked_fail =
                fp.pane.agent_status == AgentStatus::Idle && self.tracked_failure(pane_id);
            let told_fail = fp.pane.agent_status != AgentStatus::Blocked
                && self
                    .told_failures
                    .get(pane_id)
                    .is_some_and(|f| Some(f.agent.as_str()) == fp.pane.agent.as_deref());
            let turn_failed = (tracked_fail || told_fail).then_some(true);
            let raw_meta = meta_by_id.get(pane_id.as_str());
            panes.push(StatusPane {
                pane: fp.pane,
                terminal_id: raw_meta.and_then(|m| m.terminal_id.clone()),
                revision: raw_meta.and_then(|m| m.revision),
                finish_id: fp.finish_id,
                turn_failed,
                background_tasks: (bg > 0).then_some(bg),
                background_wait: waiting.then_some(true),
                plan,
                context,
                copilot_processing: None,
                fap_working: None,
                waiting_kind: None,
            });
        }

        StatusSnapshot {
            panes,
            agents: finished.agents,
            finish_epoch: finished.finish_epoch,
            herdr_lifetime: lifetime,
            order_epoch: order.as_ref().map(|o| o.epoch.clone()),
            order_seq: order.map(|o| o.seq),
        }
    }

    /// Produces a client-facing snapshot with Copilot activity, failure display overlay,
    /// waiting-card overlay, and sidebar grace hints (`clientSnapshot` in `status.ts:715-721`).
    pub fn client_snapshot<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        raw: RawSnapshot,
    ) -> StatusSnapshot {
        let mut snap = self.delivery_snapshot(host, raw);
        for sp in &mut snap.panes {
            if let Some(proc_state) = self.copilot_activity.processing_of(&sp.pane.pane_id) {
                sp.copilot_processing = Some(proc_state);
            }
            if let Some(failure) = self.told_failures.get(&sp.pane.pane_id)
                && Some(failure.agent.as_str()) == sp.pane.agent.as_deref()
            {
                sp.pane.agent_status = self.display_status(&sp.pane.pane_id, &sp.pane.agent_status);
            }
            sp.pane.agent_status = self.cards.status(&sp.pane.pane_id, &sp.pane.agent_status);
            if let Some(kind) = self.cards.kind_of(&sp.pane.pane_id) {
                sp.waiting_kind = kind;
            }
        }
        for ag in &mut snap.agents {
            if let Some(failure) = self.told_failures.get(&ag.pane_id)
                && Some(failure.agent.as_str()) == ag.agent.as_deref()
            {
                ag.agent_status = self.display_status(&ag.pane_id, &ag.agent_status);
            }
            ag.agent_status = self.cards.status(&ag.pane_id, &ag.agent_status);
        }

        // Apply sidebar turn grace hints.
        let sb_in = ovis_core_connections::sidebar_turns::SessionSnapshot {
            finish_epoch: Some(snap.finish_epoch.clone()),
            panes: snap
                .panes
                .iter()
                .map(|sp| SidebarPane {
                    pane_id: sp.pane.pane_id.clone(),
                    agent: sp.pane.agent.clone(),
                    agent_status: Some(sp.pane.agent_status.as_str().to_owned()),
                    revision: sp.revision,
                    finish_id: Some(sp.finish_id.to_string()),
                    background_wait: sp.background_wait,
                    turn_failed: sp.turn_failed,
                    fap_working: sp.fap_working,
                })
                .collect(),
        };
        let epoch = self.finishes.epoch();
        let deps = HubSidebarDeps {
            host,
            epoch,
            agent_now: &self.agent_now,
            revisions: &self.revisions,
            remote_hc: self.config.remote_hc,
            desktop_activity: self.config.desktop_activity,
        };
        let sb_out = self.sidebar_turns.apply(&deps, sb_in);
        for (sp, out_p) in snap.panes.iter_mut().zip(sb_out.panes.into_iter()) {
            if let Some(st) = out_p.agent_status {
                sp.pane.agent_status = AgentStatus::from_str_lossy(&st);
            }
            sp.fap_working = out_p.fap_working;
        }
        snap
    }

    fn build_card_roster(&self) -> HubCardRoster {
        let mut panes = IndexMap::new();
        if let Some(ref last) = self.last_panes {
            for (pane_id, rp) in last {
                let agent = self
                    .agent_now
                    .get(pane_id)
                    .and_then(Clone::clone)
                    .or_else(|| rp.pane.agent.clone());
                let kept = self.agent_session.get(pane_id);
                let session = if rp
                    .pane
                    .agent_session
                    .as_ref()
                    .is_some_and(|s| Some(s.agent.as_str()) == agent.as_deref())
                {
                    rp.pane.agent_session.clone()
                } else if kept.is_some_and(|s| Some(s.agent.as_str()) == agent.as_deref()) {
                    kept.cloned()
                } else {
                    None
                };
                let status = self
                    .completions
                    .current(pane_id)
                    .unwrap_or_else(|| rp.pane.agent_status.clone());
                let mut adjusted = rp.pane.clone();
                adjusted.agent = agent;
                adjusted.agent_session = session;
                adjusted.agent_status = status;
                panes.insert(pane_id.clone(), adjusted);
            }
        }
        HubCardRoster {
            panes,
            lifetimes: self.agent_lifetime.clone(),
            stopped: self.cards_stopped,
        }
    }

    fn card_changed<H: StatusHubHost>(&mut self, host: &mut H, pane_id: &str, waiting: bool) {
        if !waiting {
            host.drain_pending(pane_id);
        }
        let status = self
            .completions
            .current(pane_id)
            .or_else(|| {
                self.last_panes
                    .as_ref()
                    .and_then(|m| m.get(pane_id))
                    .map(|rp| rp.pane.agent_status.clone())
            })
            .unwrap_or(AgentStatus::Unknown);
        if status == AgentStatus::Blocked {
            return;
        }
        let told = alert_status(&status, self.waiting_on(pane_id));
        if waiting {
            host.push_event(PushEvent::Assume {
                pane_id: pane_id.to_owned(),
                status: told.clone(),
            });
        }
        let msg = self.build_pane_status(pane_id, &status, PaneStatusExtras::default());
        self.broadcast_all(host, msg);
        self.alert(host, pane_id, &told);
        self.broadcast_all(host, StatusServerMessage::SessionChanged);
    }

    /// Runs one paced card-wait tick (`cardPace` in `status.ts:1505-1516`).
    pub fn card_pace<H: StatusHubHost>(&mut self, host: &mut H, shown_panes: &IndexSet<String>) {
        let unwatched_every = if self.config.remote_hc {
            CARD_UNWATCHED_EVERY_REMOTE
        } else {
            CARD_UNWATCHED_EVERY
        };
        if self.card_ticks.is_multiple_of(unwatched_every) {
            self.cards_due = true;
        }
        self.card_ticks = self.card_ticks.wrapping_add(1);
        if self.cards_due {
            self.cards_due = false;
            self.card_tick(host, None);
        } else if !shown_panes.is_empty() {
            self.card_tick(host, Some(shown_panes));
        }
    }

    /// Runs a synchronous waiting-card read tick across eligible panes (`cardTick` in `status.ts:1010-1029`).
    pub fn card_tick<H: StatusHubHost>(&mut self, host: &mut H, only: Option<&IndexSet<String>>) {
        if self.cards_stopped
            || host.agents_mode() != AgentsMode::Reported
            || self.last_panes.is_none()
        {
            return;
        }
        let roster = self.build_card_roster();
        let mut changed_events: Vec<(String, bool)> = Vec::new();
        let mut plan = self.cards.begin_tick(
            &roster,
            |pane| {
                matches!(
                    pane.agent_status,
                    AgentStatus::Working | AgentStatus::Unknown
                )
            },
            |_pane_id| false,
            only,
            &mut |pane_id, waiting| changed_events.push((pane_id.to_owned(), waiting)),
        );
        let all_panes = plan.panes().to_vec();
        while let Some(batch) = self.cards.next_batch(&mut plan, &roster, |_| false) {
            let results: Vec<crate::types::CardRead> = batch
                .panes_to_read()
                .into_iter()
                .map(|p| host.waiting_card(p, &all_panes))
                .collect();
            self.cards.finish_batch(
                batch,
                results,
                &roster,
                |_| false,
                &mut |pane_id, waiting| changed_events.push((pane_id.to_owned(), waiting)),
            );
        }
        for (pane_id, waiting) in changed_events {
            self.card_changed(host, &pane_id, waiting);
        }
        if !self.card_follow_up.is_empty() && !self.cards_stopped {
            let next: IndexSet<String> = self
                .card_follow_up
                .drain(..)
                .filter(|id| self.cards.waiting(id))
                .collect();
            if !next.is_empty() {
                self.card_tick(host, Some(&next));
            }
        }
    }

    /// Records a delivered prompt answer against card-wait tracking (`onPromptAnswering` in `status.ts:1037-1046`).
    pub fn on_prompt_answered<H: StatusHubHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        delivered: bool,
        asking: Option<&str>,
    ) {
        if !delivered || self.cards_stopped || host.agents_mode() != AgentsMode::Reported {
            return;
        }
        let wait_gen = self.cards.generation(pane_id);
        let began_asking = self.cards.asking_of(pane_id).map(str::to_owned);
        let lifetime = self.agent_lifetime_of(pane_id);
        self.cards.answer(
            pane_id,
            wait_gen,
            asking,
            Some(lifetime),
            began_asking.as_deref(),
        );
        if self.cards.waiting(pane_id) {
            let mut set = IndexSet::new();
            set.insert(pane_id.to_owned());
            self.card_tick(host, Some(&set));
        }
    }

    /// Runs one Copilot activity tick (`activityTimer` in `status.ts:1523-1526`).
    ///
    /// Refreshes local machines quietly when a badge changes without emitting `session-changed`.
    pub fn copilot_activity_tick<H: StatusHubHost>(&mut self, host: &mut H, has_clients: bool) {
        if self.stopped {
            return;
        }
        let roster = self.build_card_roster();
        let panes = roster.all();
        let lifetime = self.current_herdr_lifetime();
        let watched = has_clients || host.machines_roster_watched();
        if self
            .copilot_activity
            .tick(&panes, lifetime.as_deref(), watched)
        {
            host.refresh_local_machines();
        }
    }

    /// Notifies push service that pane alert mutes changed.
    pub fn on_mutes_changed<H: StatusHubHost>(&self, host: &mut H) {
        host.push_event(PushEvent::MutesChanged);
    }

    /// Notifies push service that a device durably paired.
    pub fn on_device_paired<H: StatusHubHost>(
        &self,
        host: &mut H,
        device_id: &str,
        origin: Option<&str>,
    ) {
        host.push_event(PushEvent::DevicePaired {
            device_id: device_id.to_owned(),
            origin: origin.map(str::to_owned),
        });
    }

    /// Returns whether a telemetry visit should read a fresh snapshot (`VISIT_READ_MS` gating).
    pub fn should_read_visit<H: StatusHubHost>(&mut self, host: &H, has_snapshot: bool) -> bool {
        let now = host.now_ms();
        if has_snapshot
            || self
                .visit_read_at
                .is_none_or(|prev| now.saturating_sub(prev) >= VISIT_READ_MS)
        {
            self.visit_read_at = Some(now);
            true
        } else {
            false
        }
    }

    /// Looks up or updates the cached agent version for telemetry visits (`VERSION_RETRY_MS`).
    pub fn cached_visit_version<H: StatusHubHost, F>(
        &mut self,
        host: &H,
        pane_id: &str,
        agent: Option<&str>,
        session: Option<&AgentSessionInfo>,
        read_version: F,
    ) -> Option<String>
    where
        F: FnOnce() -> Option<String>,
    {
        if !matches!(agent, Some("claude" | "codex" | "opencode")) {
            return None;
        }
        let agent_str = agent.unwrap_or_default();
        let session_json = serde_json::to_string(&session).unwrap_or_else(|_| "null".to_owned());
        let session_key = format!("{agent_str}\0{session_json}");
        let now = host.now_ms();
        if let Some(known) = self.visit_versions.get(pane_id)
            && known.session_key == session_key
            && (known.version.is_some() || now.saturating_sub(known.at) < VERSION_RETRY_MS)
        {
            return known.version.clone();
        }
        let version = read_version();
        self.visit_versions.insert(
            pane_id.to_owned(),
            VisitVersionCache {
                session_key,
                version: version.clone(),
                at: now,
            },
        );
        version
    }

    /// Prunes visit version cache entries for panes no longer running an agent.
    pub fn prune_visit_versions(&mut self, active_agent_panes: &IndexSet<String>) {
        self.visit_versions
            .retain(|pane_id, _| active_agent_panes.contains(pane_id));
    }

    /// Returns whether a Codex pane's status qualifies for a rollout turn-end check.
    #[must_use]
    pub fn should_check_codex_turn_over<H: StatusHubHost>(
        &self,
        host: &H,
        status: &AgentStatus,
    ) -> bool {
        codex_turn_over(status, host.agents_mode() == AgentsMode::Reported)
    }

    /// Stops the hub, halting future snapshot updates, card reads, and Copilot activity ticks.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.cards_stopped = true;
        self.card_follow_up.clear();
        self.sidebar_turns.clear();
        self.copilot_activity.stop();
    }
}
