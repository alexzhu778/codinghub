//! Sidebar turn coalescing and optimistic working-indicator grace window
//! (`server/core/sidebar-turns.ts`).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// How long to allow for a turn report after typing (15 seconds).
pub const HOOK_GRACE_MS: i64 = 15_000;

/// Metadata for a send initiated toward a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarSend {
    pub pane: String,
    pub id: String,
    pub agent: String,
    pub at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<u64>,
}

/// Handle returned by [`SidebarTurns::sending`] used to confirm delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendHandle {
    pane: String,
    token: u64,
}

/// Snapshot of active window tokens taken before an async read (`checkpoint` in TS).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidebarCheckpoint {
    tokens: IndexMap<String, u64>,
}

/// A pane-status frame emitted or transformed by [`SidebarTurns`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusFrame {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub pane_id: String,
    pub agent_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_wait: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fap_working: Option<bool>,
}

impl StatusFrame {
    /// Creates a standard `pane-status` frame with only required fields populated.
    #[must_use]
    pub fn pane_status(pane_id: impl Into<String>, agent_status: impl Into<String>) -> Self {
        Self {
            msg_type: "pane-status".to_owned(),
            pane_id: pane_id.into(),
            agent_status: agent_status.into(),
            finish_epoch: None,
            finish_id: None,
            background_wait: None,
            turn_failed: None,
            fap_working: None,
        }
    }
}

/// Pane row inside a [`SessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarPane {
    pub pane_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_wait: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fap_working: Option<bool>,
}

/// Session snapshot passed to [`SidebarTurns::apply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_epoch: Option<String>,
    pub panes: Vec<SidebarPane>,
}

/// Three-state agent lookup matching JavaScript `string | null | undefined`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLookup {
    /// Equivalent to JS `undefined` (agent unknown / omitted -> matches any send agent).
    Undefined,
    /// Equivalent to JS `null` (pane has no agent -> does not match send agent).
    Null,
    /// Equivalent to JS `string` (pane has a named agent -> must equal `send.agent`).
    Named(String),
}

/// Injectable environment dependencies for [`SidebarTurns`].
pub trait SidebarDeps {
    /// Current timestamp in milliseconds.
    fn now_ms(&self) -> i64;
    /// Current finish epoch identifier.
    fn epoch(&self) -> String;
    /// Current agent for `pane`.
    fn agent(&self, pane: &str) -> AgentLookup;
    /// Current pane revision, if known.
    fn revision(&self, pane: &str) -> Option<u64>;
    /// Whether `hcMachine()` is active (non-null). When `true`, sidebar grace hints are suppressed.
    fn hc_machine_active(&self) -> bool {
        false
    }
    /// Publishes a status frame to subscribers.
    fn publish(&mut self, frame: StatusFrame);
}

#[derive(Debug, Clone)]
struct TurnWindow {
    token: u64,
    send: SidebarSend,
    epoch: String,
    expires: i64,
    timer_at: i64,
    confirmed: bool,
    base: Option<u64>,
}

/// Display-only sidebar turn coalescer (`SidebarTurns` in TS).
#[derive(Debug, Default)]
pub struct SidebarTurns {
    windows: IndexMap<String, TurnWindow>,
    snapshot: Option<SessionSnapshot>,
    since_snapshot: IndexMap<String, Option<StatusFrame>>,
    next_token: u64,
}

impl SidebarTurns {
    /// Creates an empty [`SidebarTurns`] state machine.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves a grace window for an outgoing send (`sending` in TS).
    ///
    /// Returns `Some(SendHandle)` that the caller passes to [`Self::confirm`] once delivery succeeds,
    /// or `None` if the grace window has already elapsed (`delay <= 0`).
    pub fn sending(
        &mut self,
        deps: &mut impl SidebarDeps,
        send: SidebarSend,
    ) -> Option<SendHandle> {
        let pane = send.pane.clone();
        let previous = self.windows.shift_remove(&pane);
        if let Some(prev) = previous
            && prev.confirmed
            && prev.epoch == deps.epoch()
        {
            self.changed(deps, &pane);
        }

        let now = deps.now_ms();
        let expires = send.at.saturating_add(HOOK_GRACE_MS);
        let delay = HOOK_GRACE_MS.min(expires.saturating_sub(now));
        if delay <= 0 {
            return None;
        }

        self.next_token = self.next_token.saturating_add(1);
        let token = self.next_token;
        let base = send.base.or_else(|| deps.revision(&pane));
        let epoch = deps.epoch();
        let win = TurnWindow {
            token,
            send,
            epoch,
            expires,
            timer_at: now.saturating_add(delay),
            confirmed: false,
            base,
        };
        self.windows.insert(pane.clone(), win);
        Some(SendHandle { pane, token })
    }

    /// Confirms a previously reserved send handle (equivalent to calling the closure returned by `sending`).
    pub fn confirm(&mut self, deps: &mut impl SidebarDeps, handle: &SendHandle) {
        let should_confirm = {
            let Some(win) = self.windows.get(&handle.pane) else {
                return;
            };
            if win.token != handle.token {
                return;
            }
            let agent = deps.agent(&handle.pane);
            self.is_current(deps, win, &agent)
        };
        if !should_confirm {
            return;
        }
        if let Some(win) = self.windows.get_mut(&handle.pane) {
            win.confirmed = true;
        }
        self.changed(deps, &handle.pane);
    }

    fn is_current(&self, deps: &impl SidebarDeps, win: &TurnWindow, agent: &AgentLookup) -> bool {
        if deps.hc_machine_active() {
            return false;
        }
        if deps.now_ms() >= win.expires {
            return false;
        }
        let agent_ok = match agent {
            AgentLookup::Undefined => true,
            AgentLookup::Null => false,
            AgentLookup::Named(name) => name == &win.send.agent,
        };
        agent_ok && deps.epoch() == win.epoch
    }

    fn is_active(&self, deps: &impl SidebarDeps, pane: &str, agent: &AgentLookup) -> bool {
        let Some(win) = self.windows.get(pane) else {
            return false;
        };
        win.confirmed && self.is_current(deps, win, agent)
    }

    /// Applies active sidebar hints to a session snapshot (`apply` in TS).
    #[must_use]
    pub fn apply(
        &mut self,
        deps: &impl SidebarDeps,
        mut snapshot: SessionSnapshot,
    ) -> SessionSnapshot {
        self.snapshot = Some(snapshot.clone());
        self.since_snapshot.clear();
        if self.windows.is_empty() {
            return snapshot;
        }
        for pane in &snapshot.panes {
            if pane.agent_status.as_deref() == Some("blocked") {
                self.forget(&pane.pane_id);
            }
        }
        for pane in &mut snapshot.panes {
            let lookup = match &pane.agent {
                Some(a) => AgentLookup::Named(a.clone()),
                None => AgentLookup::Undefined,
            };
            if self.is_active(deps, &pane.pane_id, &lookup) {
                pane.fap_working = Some(true);
            }
        }
        snapshot
    }

    /// Transforms a live `pane-status` frame (`frame` in TS).
    #[must_use]
    pub fn frame(&mut self, deps: &impl SidebarDeps, mut message: StatusFrame) -> StatusFrame {
        self.since_snapshot
            .insert(message.pane_id.clone(), Some(message.clone()));
        if message.agent_status == "blocked" {
            self.forget(&message.pane_id);
        }
        let agent = deps.agent(&message.pane_id);
        if self.is_active(deps, &message.pane_id, &agent) {
            message.fap_working = Some(true);
        }
        message
    }

    fn changed(&self, deps: &mut impl SidebarDeps, pane: &str) {
        let epoch = deps.epoch();
        if let Some(Some(last)) = self.since_snapshot.get(pane)
            && (last.finish_epoch.is_none() || last.finish_epoch.as_deref() == Some(epoch.as_str()))
        {
            deps.publish(last.clone());
            return;
        }
        let has_since_entry = self.since_snapshot.contains_key(pane);
        let row = if !has_since_entry {
            self.snapshot.as_ref().and_then(|snap| {
                if snap.finish_epoch.as_deref() == Some(epoch.as_str()) {
                    snap.panes.iter().find(|p| p.pane_id == pane)
                } else {
                    None
                }
            })
        } else {
            None
        };
        let frame = StatusFrame {
            msg_type: "pane-status".to_owned(),
            pane_id: pane.to_owned(),
            agent_status: row
                .and_then(|r| r.agent_status.clone())
                .unwrap_or_else(|| "unknown".to_owned()),
            finish_epoch: Some(epoch),
            finish_id: row.and_then(|r| r.finish_id.clone()),
            background_wait: row.and_then(|r| r.background_wait).filter(|&b| b),
            turn_failed: row.and_then(|r| r.turn_failed).filter(|&b| b),
            fap_working: None,
        };
        deps.publish(frame);
    }

    /// Observes a pane status/revision update and retires matching grace windows (`observe` in TS).
    pub fn observe(
        &mut self,
        deps: &mut impl SidebarDeps,
        pane_id: &str,
        agent_status: Option<&str>,
        revision: Option<u64>,
        before: Option<&SidebarCheckpoint>,
    ) {
        let (send_id, should_retire) = {
            let Some(win) = self.windows.get_mut(pane_id) else {
                return;
            };
            if let Some(cp) = before
                && cp.tokens.get(pane_id).copied() != Some(win.token)
            {
                return;
            }
            if win.base.is_none() {
                win.base = revision;
            }
            let retire = win.epoch != deps.epoch()
                || agent_status == Some("working")
                || agent_status == Some("blocked")
                || match (revision, win.base) {
                    (Some(rev), Some(base)) => rev > base,
                    _ => false,
                };
            (win.send.id.clone(), retire)
        };
        if should_retire {
            if before.is_some() {
                self.ended(deps, pane_id, &send_id);
            } else {
                self.forget(pane_id);
            }
        }
    }

    /// Takes a snapshot of currently active window tokens (`checkpoint` in TS).
    #[must_use]
    pub fn checkpoint(&self) -> SidebarCheckpoint {
        let tokens = self
            .windows
            .iter()
            .map(|(pane, win)| (pane.clone(), win.token))
            .collect();
        SidebarCheckpoint { tokens }
    }

    /// Ends a window matching `(pane, id)` and re-publishes if it was confirmed in the current epoch.
    pub fn ended(&mut self, deps: &mut impl SidebarDeps, pane: &str, id: &str) {
        let Some(win) = self.windows.get(pane) else {
            return;
        };
        if win.send.id != id {
            return;
        }
        let should_publish = win.confirmed && win.epoch == deps.epoch();
        self.forget(pane);
        if should_publish {
            self.changed(deps, pane);
        }
    }

    fn forget(&mut self, pane: &str) {
        self.windows.shift_remove(pane);
    }

    /// Marks `pane` as vacated (`vacated` in TS).
    pub fn vacated(&mut self, pane: &str) {
        self.forget(pane);
        let in_snapshot = self
            .snapshot
            .as_ref()
            .is_some_and(|snap| snap.panes.iter().any(|row| row.pane_id == pane));
        if in_snapshot {
            self.since_snapshot.insert(pane.to_owned(), None);
        } else {
            self.since_snapshot.shift_remove(pane);
        }
    }

    /// Clears all windows, frames, and cached snapshot (`clear` in TS).
    pub fn clear(&mut self) {
        self.windows.clear();
        self.since_snapshot.clear();
        self.snapshot = None;
    }

    /// Fires all expired grace-window timers (`timer_at <= deps.now_ms()`).
    pub fn tick(&mut self, deps: &mut impl SidebarDeps) {
        let now = deps.now_ms();
        let due: Vec<(String, String)> = self
            .windows
            .iter()
            .filter(|(_, w)| w.timer_at <= now)
            .map(|(pane, w)| (pane.clone(), w.send.id.clone()))
            .collect();
        for (pane, id) in due {
            self.ended(deps, &pane, &id);
        }
    }

    /// Returns the number of active grace windows.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }
}
