use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use ovis_pane_state::{AgentStatus, SessionSnapshot};
use ovis_store_primitives::state_document::{
    DefaultStateDocumentOps, StateDocumentOps, write_state_document_with_ops,
};
use serde::{Deserialize, Serialize};

/// Rest state reported for a turn that ended in a failure or answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TurnRest {
    Failed,
    FailedBefore,
    Answered,
}

/// Pane entry passed to [`CompletionTracker::resync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResyncPane {
    pub pane_id: String,
    pub agent_status: AgentStatus,
    pub agent: Option<String>,
}

/// Token tracking an in-flight snapshot read so concurrent updates take precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotReadTicket {
    order: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedCompletionState {
    herdr: String,
    finished: Vec<String>,
    #[serde(default, rename = "finishedAgents")]
    finished_agents: BTreeMap<String, String>,
}

/// Tracks agent working/done/idle transitions across panes, surviving transient `unknown`
/// handoffs, out-of-order snapshots, and server restarts for the same herdr instance.
pub struct CompletionTracker {
    worked: HashMap<String, Option<String>>,
    finished: HashMap<String, Option<String>>,
    failed_rest: HashSet<String>,
    failed_rest_ends: HashMap<String, usize>,
    reported: HashMap<String, AgentStatus>,
    pending: BTreeMap<u64, HashMap<String, Option<AgentStatus>>>,
    order: u64,
    saved: String,
    file: Option<PathBuf>,
    herdr: Box<dyn Fn() -> Option<String>>,
    reported_only: Box<dyn Fn() -> bool>,
    state_ops: Box<dyn StateDocumentOps>,
}

impl Default for CompletionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CompletionTracker {
    /// Creates an in-memory tracker with no persistence and `reported_only = false`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_ops(
            None,
            Box::new(|| None),
            Box::new(|| false),
            Box::new(DefaultStateDocumentOps),
        )
    }

    /// Creates a tracker with optional persistence file, herdr identity provider, and `reported_only` mode.
    #[must_use]
    pub fn with_options(
        file: Option<PathBuf>,
        herdr: Box<dyn Fn() -> Option<String>>,
        reported_only: Box<dyn Fn() -> bool>,
    ) -> Self {
        Self::with_ops(
            file,
            herdr,
            reported_only,
            Box::new(DefaultStateDocumentOps),
        )
    }

    /// Creates a tracker with custom [`StateDocumentOps`] for atomic persistence testing.
    #[must_use]
    pub fn with_ops(
        file: Option<PathBuf>,
        herdr: Box<dyn Fn() -> Option<String>>,
        reported_only: Box<dyn Fn() -> bool>,
        state_ops: Box<dyn StateDocumentOps>,
    ) -> Self {
        let mut tracker = Self {
            worked: HashMap::new(),
            finished: HashMap::new(),
            failed_rest: HashSet::new(),
            failed_rest_ends: HashMap::new(),
            reported: HashMap::new(),
            pending: BTreeMap::new(),
            order: 0,
            saved: String::new(),
            file,
            herdr,
            reported_only,
            state_ops,
        };
        tracker.load_persisted();
        tracker
    }

    fn load_persisted(&mut self) {
        let Some(ref path) = self.file else {
            return;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return;
        };
        let Some(obj) = value.as_object() else {
            return;
        };
        let Some(current) = (self.herdr)() else {
            return;
        };
        if obj.get("herdr").and_then(serde_json::Value::as_str) != Some(current.as_str()) {
            return;
        }
        let agents = obj
            .get("finishedAgents")
            .and_then(serde_json::Value::as_object);
        if let Some(finished_arr) = obj.get("finished").and_then(serde_json::Value::as_array) {
            for pane in finished_arr {
                if let Some(pane_id) = pane.as_str() {
                    let agent = agents
                        .and_then(|map| map.get(pane_id))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    self.finished.insert(pane_id.to_string(), agent);
                }
            }
        }
        self.saved = self.serialize(&current);
    }

    /// Observes a pane status update and returns the settled status to display.
    pub fn observe(
        &mut self,
        pane_id: &str,
        status: AgentStatus,
        agent: Option<&str>,
        rest: Option<TurnRest>,
    ) -> AgentStatus {
        if status == AgentStatus::Idle
            && matches!(rest, Some(TurnRest::Failed | TurnRest::FailedBefore))
        {
            self.worked.remove(pane_id);
            if rest == Some(TurnRest::Failed) {
                self.finished.remove(pane_id);
            }
        }
        if status == AgentStatus::Idle
            && rest == Some(TurnRest::Answered)
            && self.failed_rest.contains(pane_id)
        {
            self.worked
                .insert(pane_id.to_string(), agent.map(str::to_string));
        }
        let reported = self.settle(pane_id, status.clone(), agent);
        if status == AgentStatus::Idle
            && matches!(rest, Some(TurnRest::Failed | TurnRest::FailedBefore))
        {
            self.failed_rest.insert(pane_id.to_string());
        } else if rest == Some(TurnRest::Answered) {
            self.failed_rest.remove(pane_id);
        }
        self.order += 1;
        let order = self.order;
        self.record(pane_id, Some(reported.clone()), order);
        self.save();
        reported
    }

    /// Whether the pane rests on a turn that ended in a failure.
    #[must_use]
    pub fn failed(&self, pane_id: &str) -> bool {
        self.failed_rest.contains(pane_id)
    }

    /// Which failed rest generation the pane is in, or `None` if not resting on a failure.
    #[must_use]
    pub fn failure(&self, pane_id: &str) -> Option<usize> {
        if self.failed_rest.contains(pane_id) {
            Some(self.failed_rest_ends.get(pane_id).copied().unwrap_or(0))
        } else {
            None
        }
    }

    /// Marks a finished pane as seen by the user. Returns `true` if a `done` finish was cleared.
    pub fn seen(&mut self, pane_id: &str) -> bool {
        let changed = self.finished.remove(pane_id).is_some();
        let current = self.reported.get(pane_id).cloned();
        if changed || current.is_some() {
            self.order += 1;
            let order = self.order;
            let next_status = if changed {
                Some(AgentStatus::Idle)
            } else {
                current
            };
            self.record(pane_id, next_status, order);
        }
        if changed {
            self.save();
        }
        changed
    }

    /// Transfers tracked finished/worked ownership when an agent identity is adopted.
    pub fn adopt(&mut self, pane_id: &str, agent: &str, from: &[&str]) {
        let mut kept = false;
        if let Some(was) = self.finished.get(pane_id).cloned() {
            let matches = was.is_none()
                || was.as_deref() == Some(agent)
                || was.as_deref().is_some_and(|w| from.contains(&w));
            if matches {
                self.finished
                    .insert(pane_id.to_string(), Some(agent.to_string()));
                kept = true;
            } else {
                self.finished.remove(pane_id);
            }
        }
        if let Some(was) = self.worked.get(pane_id).cloned() {
            let matches = was.is_none()
                || was.as_deref() == Some(agent)
                || was.as_deref().is_some_and(|w| from.contains(&w));
            if matches {
                self.worked
                    .insert(pane_id.to_string(), Some(agent.to_string()));
                kept = true;
            } else {
                self.worked.remove(pane_id);
            }
        }
        if !kept {
            self.reported.remove(pane_id);
            for changes in self.pending.values_mut() {
                changes.remove(pane_id);
            }
        }
        self.save();
    }

    /// Decides whether a status replayed from a snapshot represents news worth observing.
    pub fn replayed(
        &mut self,
        pane_id: &str,
        status: AgentStatus,
        before: AgentStatus,
        agent: Option<&str>,
    ) -> bool {
        let busy = |v: &AgentStatus| matches!(v, AgentStatus::Working | AgentStatus::Blocked);
        let shown = self.reported.get(pane_id).cloned();
        let unseen_work = busy(&before)
            && !busy(&status)
            && !self.worked.contains_key(pane_id)
            && !self.finished.contains_key(pane_id)
            && shown.as_ref().is_none_or(|s| !busy(s));
        if shown.is_none() || unseen_work {
            self.observe(pane_id, before, agent, None);
            return true;
        }
        if (self.reported_only)() && shown.as_ref() != Some(&status) {
            return true;
        }
        shown.as_ref().is_some_and(busy) || busy(&status) || busy(&before)
    }

    /// Reconciles tracker state against a full pane roster after dropped events.
    pub fn resync(&mut self, panes: &[ResyncPane], newer: &HashSet<String>) {
        let live: HashSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();
        let reported_only = (self.reported_only)();
        for pane in panes {
            if newer.contains(&pane.pane_id) {
                continue;
            }
            let agent = pane.agent.as_deref();
            if !matches!(
                pane.agent_status,
                AgentStatus::Working | AgentStatus::Blocked
            ) && let Some(worker) = self.worked.remove(&pane.pane_id)
                && let Some(agent_name) = agent
                && (!reported_only
                    || (pane.agent_status == AgentStatus::Idle
                        && worker.as_deref() == Some(agent_name)))
            {
                self.finished
                    .insert(pane.pane_id.clone(), Some(agent_name.to_string()));
            }
            let settled = self.settle(&pane.pane_id, pane.agent_status.clone(), agent);
            self.order += 1;
            let order = self.order;
            self.record(&pane.pane_id, Some(settled), order);
        }
        let tracked: Vec<String> = self
            .worked
            .keys()
            .chain(self.finished.keys())
            .chain(self.reported.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for pane_id in tracked {
            if !live.contains(pane_id.as_str()) && !newer.contains(&pane_id) {
                self.order += 1;
                let order = self.order;
                self.drop_pane(&pane_id, order);
            }
        }
        self.save();
    }

    /// Returns the last reported status for `pane_id`, if any.
    #[must_use]
    pub fn current(&self, pane_id: &str) -> Option<AgentStatus> {
        self.reported.get(pane_id).cloned()
    }

    /// Begins an asynchronous/deferred snapshot read, recording subsequent updates against it.
    pub fn begin_snapshot_read(&mut self) -> SnapshotReadTicket {
        self.order += 1;
        let order = self.order;
        self.pending.insert(order, HashMap::new());
        SnapshotReadTicket { order }
    }

    /// Cancels an in-flight snapshot read ticket without projecting a snapshot.
    pub fn cancel_snapshot_read(&mut self, ticket: SnapshotReadTicket) {
        self.pending.remove(&ticket.order);
    }

    /// Completes an in-flight snapshot read, merging any newer updates recorded since `ticket`.
    pub fn finish_snapshot_read(
        &mut self,
        ticket: SnapshotReadTicket,
        raw: &SessionSnapshot,
        display: Option<&SessionSnapshot>,
    ) -> SessionSnapshot {
        let newer = self.pending.remove(&ticket.order).unwrap_or_default();
        self.project(raw, &newer, ticket.order, display.unwrap_or(raw))
    }

    /// Projects a snapshot immediately with no prior in-flight updates.
    pub fn present(&mut self, snapshot: &SessionSnapshot) -> SessionSnapshot {
        self.order += 1;
        let order = self.order;
        let empty = HashMap::new();
        self.project(snapshot, &empty, order, snapshot)
    }

    /// Forgets all tracked state for `pane_id`.
    pub fn forget(&mut self, pane_id: &str) {
        self.order += 1;
        let order = self.order;
        self.drop_pane(pane_id, order);
        self.save();
    }

    fn project(
        &mut self,
        snapshot: &SessionSnapshot,
        newer: &HashMap<String, Option<AgentStatus>>,
        order: u64,
        display: &SessionSnapshot,
    ) -> SessionSnapshot {
        let mut statuses: HashMap<String, AgentStatus> = HashMap::new();
        let mut ended: HashSet<String> = HashSet::new();

        for pane in &snapshot.panes {
            if let Some(newer_entry) = newer.get(&pane.pane_id) {
                match newer_entry {
                    None => {
                        ended.insert(pane.pane_id.clone());
                        continue;
                    }
                    Some(status) => {
                        if *status != pane.agent_status {
                            statuses.insert(pane.pane_id.clone(), status.clone());
                        }
                    }
                }
            } else {
                let status = self.settle(
                    &pane.pane_id,
                    pane.agent_status.clone(),
                    pane.agent.as_deref(),
                );
                self.record(&pane.pane_id, Some(status.clone()), order);
                if status != pane.agent_status {
                    statuses.insert(pane.pane_id.clone(), status);
                }
            }
        }

        let live: HashSet<&str> = snapshot.panes.iter().map(|p| p.pane_id.as_str()).collect();
        let tracked: Vec<String> = self
            .worked
            .keys()
            .chain(self.finished.keys())
            .chain(self.reported.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for pane_id in tracked {
            if !live.contains(pane_id.as_str()) && !newer.contains_key(&pane_id) {
                self.drop_pane(&pane_id, order);
            }
        }
        self.save();

        if statuses.is_empty() && ended.is_empty() {
            return display.clone();
        }
        SessionSnapshot {
            panes: display
                .panes
                .iter()
                .filter(|pane| !ended.contains(&pane.pane_id))
                .map(|pane| {
                    let mut p = pane.clone();
                    if let Some(st) = statuses.get(&pane.pane_id) {
                        p.agent_status = st.clone();
                    }
                    p
                })
                .collect(),
            agents: display
                .agents
                .iter()
                .filter(|agent| !ended.contains(&agent.pane_id))
                .map(|agent| {
                    let mut a = agent.clone();
                    if let Some(st) = statuses.get(&agent.pane_id) {
                        a.agent_status = st.clone();
                    }
                    a
                })
                .collect(),
        }
    }

    fn drop_pane(&mut self, pane_id: &str, order: u64) {
        self.worked.remove(pane_id);
        self.failed_rest.remove(pane_id);
        self.finished.remove(pane_id);
        self.record(pane_id, None, order);
    }

    fn record(&mut self, pane_id: &str, status: Option<AgentStatus>, order: u64) {
        match &status {
            None => {
                self.reported.remove(pane_id);
            }
            Some(st) => {
                self.reported.insert(pane_id.to_string(), st.clone());
            }
        }
        for (&requested, changes) in &mut self.pending {
            if requested < order {
                changes.insert(pane_id.to_string(), status.clone());
            }
        }
    }

    fn serialize(&self, herdr: &str) -> String {
        let mut finished: Vec<String> = self.finished.keys().cloned().collect();
        finished.sort();
        let mut finished_agents = BTreeMap::new();
        for pane in &finished {
            if let Some(Some(agent)) = self.finished.get(pane) {
                finished_agents.insert(pane.clone(), agent.clone());
            }
        }
        let doc = PersistedCompletionState {
            herdr: herdr.to_string(),
            finished,
            finished_agents,
        };
        serde_json::to_string(&doc).unwrap_or_default()
    }

    fn save(&mut self) {
        let Some(ref path) = self.file else {
            return;
        };
        let Some(herdr) = (self.herdr)() else {
            return;
        };
        let state = self.serialize(&herdr);
        if state == self.saved {
            return;
        }
        if write_state_document_with_ops(Path::new(path), &state, false, self.state_ops.as_ref())
            .is_ok()
        {
            self.saved = state;
        }
    }

    fn end_failed_rest(&mut self, pane_id: &str) {
        if self.failed_rest.remove(pane_id) {
            let count = self.failed_rest_ends.get(pane_id).copied().unwrap_or(0);
            self.failed_rest_ends.insert(pane_id.to_string(), count + 1);
        }
    }

    fn settle(&mut self, pane_id: &str, status: AgentStatus, agent: Option<&str>) -> AgentStatus {
        if let Some(finished_agent) = self.finished.get(pane_id).cloned() {
            let drop_finished = match agent {
                None => true,
                Some(a) => match finished_agent.as_deref() {
                    None => status != AgentStatus::Idle,
                    Some(fa) => fa != a,
                },
            };
            if drop_finished {
                self.finished.remove(pane_id);
            }
        }

        let reported_only = (self.reported_only)();
        match status {
            AgentStatus::Working | AgentStatus::Blocked => {
                if status == AgentStatus::Blocked && reported_only {
                    self.worked.remove(pane_id);
                } else {
                    self.worked
                        .insert(pane_id.to_string(), agent.map(str::to_string));
                }
                self.finished.remove(pane_id);
                self.end_failed_rest(pane_id);
                status
            }
            AgentStatus::Done => {
                self.end_failed_rest(pane_id);
                self.worked.remove(pane_id);
                self.finished.remove(pane_id);
                status
            }
            AgentStatus::Idle => {
                if reported_only
                    && let Some(worker) = self.worked.get(pane_id)
                    && (agent.is_none() || worker.as_deref() != agent)
                {
                    self.worked.remove(pane_id);
                }
                if self.worked.remove(pane_id).is_some() {
                    self.finished
                        .insert(pane_id.to_string(), agent.map(str::to_string));
                }
                if self.finished.contains_key(pane_id) {
                    AgentStatus::Done
                } else {
                    status
                }
            }
            other => {
                if reported_only {
                    self.worked.remove(pane_id);
                    self.finished.remove(pane_id);
                    return other;
                }
                if let Some(worker) = self.worked.get(pane_id).cloned() {
                    let Some(agent_name) = agent else {
                        self.worked.remove(pane_id);
                        return other;
                    };
                    if worker.as_deref() != Some(agent_name) {
                        return AgentStatus::Working;
                    }
                    self.worked.remove(pane_id);
                    self.finished
                        .insert(pane_id.to_string(), Some(agent_name.to_string()));
                }
                if self.finished.contains_key(pane_id) && agent.is_some() {
                    AgentStatus::Done
                } else {
                    other
                }
            }
        }
    }
}
