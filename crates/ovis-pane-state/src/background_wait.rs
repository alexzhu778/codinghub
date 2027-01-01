use indexmap::IndexMap;

use crate::types::AgentStatus;

/// How long a turn's end is still held once its work ended: Claude goes on with the notice in about 2 s.
pub const WAIT_GRACE_MS: i64 = 60_000;

/// The longest one rest is held before reading DONE and alerting.
pub const WAIT_LIMIT_MS: i64 = 30 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitLimits {
    pub grace: i64,
    pub limit: i64,
}

impl Default for WaitLimits {
    fn default() -> Self {
        Self {
            grace: WAIT_GRACE_MS,
            limit: WAIT_LIMIT_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneState {
    status_seen: bool,
    busy: bool,
    rest_at: Option<i64>,
    prompt_at: Option<i64>,
    turn_running: usize,
    ended_at: Option<i64>,
    waiting: bool,
    /// Held at most `WAIT_LIMIT_MS`: false for an OmO pane, whose count drops what its dead host left.
    capped: bool,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            status_seen: false,
            busy: false,
            rest_at: None,
            prompt_at: None,
            turn_running: 0,
            ended_at: None,
            waiting: false,
            capped: true,
        }
    }
}

/// Tracks panes that came to rest while background work started by their turn still runs.
#[derive(Debug, Clone)]
pub struct BackgroundWait {
    panes: IndexMap<String, PaneState>,
    limits: WaitLimits,
}

impl Default for BackgroundWait {
    fn default() -> Self {
        Self::new()
    }
}

impl BackgroundWait {
    pub fn new() -> Self {
        Self::with_limits(WaitLimits::default())
    }

    pub fn with_limits(limits: WaitLimits) -> Self {
        Self {
            panes: IndexMap::new(),
            limits,
        }
    }

    pub fn status(&mut self, pane_id: &str, status: &AgentStatus, now: i64) -> bool {
        let limits = self.limits;
        let pane = self.pane_mut(pane_id);
        pane.status_seen = true;
        if matches!(status, AgentStatus::Working | AgentStatus::Blocked) {
            pane.busy = true;
            pane.ended_at = None;
        } else if pane.busy {
            pane.busy = false;
            pane.rest_at = Some(now);
        }
        Self::settle(pane, now, limits)
    }

    pub fn seed(&mut self, pane_id: &str, status: &AgentStatus, now: i64) {
        if !self.panes.get(pane_id).is_some_and(|p| p.status_seen) {
            self.status(pane_id, status, now);
        }
    }

    pub fn running(
        &mut self,
        pane_id: &str,
        turn_running: usize,
        prompt_at: Option<i64>,
        capped: bool,
        settled: bool,
        now: i64,
    ) -> bool {
        let limits = self.limits;
        let pane = self.pane_mut(pane_id);
        pane.capped = capped;
        let new_prompt = prompt_at.is_some() && prompt_at != pane.prompt_at;
        if new_prompt {
            pane.prompt_at = prompt_at;
            pane.ended_at = None;
        }
        if !new_prompt && turn_running == 0 && pane.turn_running > 0 && !pane.busy && !settled {
            pane.ended_at = Some(now);
        }
        pane.turn_running = turn_running;
        Self::settle(pane, now, limits)
    }

    /// A count that rose while the pane was at rest, with no status between.
    /// Called before `running` takes the count.
    pub fn rested_unseen(
        &mut self,
        pane_id: &str,
        turn_running: usize,
        prompt_at: Option<i64>,
        now: i64,
    ) {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return;
        };
        if !pane.status_seen || pane.busy || turn_running == 0 {
            return;
        }
        let newer_prompt = match (prompt_at, pane.prompt_at) {
            (Some(_), None) => true,
            (Some(p), Some(prev)) => p > prev,
            _ => false,
        };
        if turn_running > pane.turn_running || newer_prompt {
            pane.rest_at = Some(now);
        }
    }

    pub fn tick(&mut self, now: i64) -> Vec<String> {
        let limits = self.limits;
        let mut changed = Vec::new();
        for (pane_id, pane) in &mut self.panes {
            if Self::settle(pane, now, limits) {
                changed.push(pane_id.clone());
            }
        }
        changed
    }

    pub fn waiting(&self, pane_id: &str) -> bool {
        self.panes.get(pane_id).is_some_and(|p| p.waiting)
    }

    pub fn prompt_at(&self, pane_id: &str) -> Option<i64> {
        self.panes.get(pane_id).and_then(|p| p.prompt_at)
    }

    pub fn reset(&mut self, pane_id: &str) {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return;
        };
        pane.rest_at = None;
        pane.prompt_at = None;
        pane.turn_running = 0;
        pane.ended_at = None;
        pane.waiting = false;
    }

    pub fn reset_before(&mut self, pane_id: &str, since: i64) {
        let Some(pane) = self.panes.get(pane_id) else {
            return;
        };
        let rest_at = pane.rest_at.filter(|&r| r >= since);
        self.reset(pane_id);
        if let Some(pane) = self.panes.get_mut(pane_id) {
            pane.rest_at = rest_at;
        }
    }

    pub fn forget(&mut self, pane_id: &str) {
        self.panes.shift_remove(pane_id);
    }

    fn pane_mut(&mut self, pane_id: &str) -> &mut PaneState {
        self.panes.entry(pane_id.to_string()).or_default()
    }

    fn settle(pane: &mut PaneState, now: i64, limits: WaitLimits) -> bool {
        let rest_at = match (pane.rest_at, pane.prompt_at) {
            (Some(r), None) => Some(r),
            (Some(r), Some(p)) if r >= p => Some(r),
            _ => None,
        };
        let within_limit = match rest_at {
            Some(r) => !pane.capped || now.saturating_sub(r) < limits.limit,
            None => false,
        };
        let has_work = pane.turn_running > 0
            || pane
                .ended_at
                .is_some_and(|ended| now.saturating_sub(ended) < limits.grace);
        let waiting = !pane.busy && rest_at.is_some() && within_limit && has_work;
        let changed = waiting != pane.waiting;
        pane.waiting = waiting;
        changed
    }
}
