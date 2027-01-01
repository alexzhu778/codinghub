//! Stateful synchronization helpers ported from `server/herdr-core/adapter.ts` Part 1:
//! - [`HcEvent`]
//! - [`SessionLabeler`] (`sessionLabeler`)
//! - [`PanePlaces`]
//! - [`OpenCodeSessionTracker`] (`firstTurn`, `noteSession`, `sessionOf`, `forgetTurns`)

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use ovis_agent_rules::agent_identity::{
    pane_session, SessionFacts, UntitledShown, OPENCODE_UNTITLED_TITLE,
};
use ovis_herdr_layout::snapshot::{agent_of_status, opencode_records};
use ovis_herdr_layout::types::{AgentSessionInfo, HcStatus, HcTerminal, HerdrPane};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::constants::{
    is_place_keeping_event, is_turn_event, NAMED_SESSIONS, OPENCODE_SESSIONS_LABEL,
};
use crate::error::HcError;
use crate::traits::OpenCodeHooks;

/// A single event delivered on `hc`'s `events.subscribe` stream (`HcEvent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HcEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
}

/// Minimal `terminal.label` surface required by [`SessionLabeler`].
pub trait LabelHcClient {
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError>;
}

impl<T: crate::traits::AdapterHcClient + ?Sized> LabelHcClient for T {
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        crate::traits::AdapterHcClient::terminal_label(self, terminal, labels)
    }
}

/// Writes a terminal's named OpenCode sessions to `ovis.opencode` when they change (`sessionLabeler`).
///
/// A failed write clears its cached value so the next change retries. Once stopped, further writes
/// are ignored.
#[derive(Debug, Default, Clone)]
pub struct SessionLabeler {
    written: HashMap<String, String>,
    accepting: bool,
    stopped: bool,
}

impl SessionLabeler {
    /// Creates an active [`SessionLabeler`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            written: HashMap::new(),
            accepting: true,
            stopped: false,
        }
    }

    /// Returns whether the labeler is currently accepting new writes.
    #[must_use]
    pub const fn is_accepting(&self) -> bool {
        self.accepting
    }

    /// Returns whether the labeler has stopped.
    #[must_use]
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Returns the last value written for `address`, if any.
    #[must_use]
    pub fn last_written(&self, address: &str) -> Option<&str> {
        self.written.get(address).map(String::as_str)
    }

    /// Updates `ovis.opencode` on `address` if `named.join(" ")` differs from what was last written
    /// (or `kept` when never written yet).
    ///
    /// Returns `true` if a `terminal.label` call was issued and succeeded.
    pub fn label<H: LabelHcClient + ?Sized>(
        &mut self,
        hc: &H,
        address: &str,
        kept: &str,
        named: &[String],
    ) -> bool {
        let value = named.join(" ");
        let current = self.written.get(address).map_or(kept, String::as_str);
        if !self.accepting || value == current {
            return false;
        }
        self.written.insert(address.to_owned(), value.clone());
        if self.stopped {
            return false;
        }
        let mut labels = IndexMap::new();
        labels.insert(OPENCODE_SESSIONS_LABEL.to_owned(), value.clone());
        if hc.terminal_label(address, &labels).is_err() {
            if self.written.get(address).map(String::as_str) == Some(value.as_str()) {
                self.written.remove(address);
            }
            return false;
        }
        true
    }

    /// Forgets the cached written value for `address`.
    pub fn forget(&mut self, address: &str) -> bool {
        self.written.remove(address).is_some()
    }

    /// Stops accepting new label writes.
    pub fn stop(&mut self, _drain: bool) {
        self.accepting = false;
        self.stopped = true;
    }
}

#[derive(Debug, Clone)]
struct KeptPanes {
    from: u64,
    at: u64,
    panes: HashMap<String, HerdrPane>,
}

/// Caches pane metadata (`workspace_id`, `tab_id`, `revision`) from the latest core snapshot so
/// `pane.read` avoids re-reading the entire core when no invalidating `hc` event has arrived
/// (`PanePlaces`).
#[derive(Debug, Clone)]
pub struct PanePlaces {
    recent_ms: Option<u64>,
    hearing: i64,
    count: u64,
    all: u64,
    named: HashMap<String, u64>,
    kept: Option<KeptPanes>,
}

impl PanePlaces {
    /// Creates a new [`PanePlaces`] cache with optional remote recency fallback `recent_ms`.
    #[must_use]
    pub fn new(recent_ms: Option<u64>) -> Self {
        Self {
            recent_ms,
            hearing: 0,
            count: 0,
            all: 0,
            named: HashMap::new(),
            kept: None,
        }
    }

    /// Stamps the beginning of a core read.
    #[must_use]
    pub const fn begin(&self) -> u64 {
        self.count
    }

    /// Stores panes from a read begun at `from` at timestamp `now_ms`.
    ///
    /// Ignores reads older than the currently kept stamp.
    pub fn keep(&mut self, from: u64, now_ms: u64, panes: &[HerdrPane]) {
        if self
            .kept
            .as_ref()
            .is_some_and(|existing| from < existing.from)
        {
            return;
        }
        let map: HashMap<String, HerdrPane> = panes
            .iter()
            .map(|p| (p.pane_id.clone(), p.clone()))
            .collect();
        self.kept = Some(KeptPanes {
            from,
            at: now_ms,
            panes: map,
        });
        self.named.retain(|_, at| *at > from);
    }

    /// Records an `hc` event heard on an active subscription.
    pub fn hear(&mut self, event: &HcEvent) {
        if is_place_keeping_event(&event.event_type) {
            return;
        }
        self.count = self.count.saturating_add(1);
        if is_turn_event(&event.event_type) {
            if let Some(ref terminal) = event.terminal {
                self.named.insert(terminal.clone(), self.count);
            } else {
                self.all = self.count;
            }
        } else {
            self.all = self.count;
        }
    }

    /// Updates the count of active event subscriptions hearing `hc`.
    pub fn hearing_changed(&mut self, on: bool) {
        self.hearing += if on { 1 } else { -1 };
        self.count = self.count.saturating_add(1);
        self.all = self.count;
    }

    /// Returns the cached [`HerdrPane`] for `pane_id` if the cache is still valid at `now_ms`.
    #[must_use]
    pub fn pane(&self, pane_id: &str, now_ms: u64) -> Option<&HerdrPane> {
        let kept = self.kept.as_ref()?;
        let named_at = self.named.get(pane_id).copied().unwrap_or(0);
        let heard = self.hearing > 0 && self.all <= kept.from && named_at <= kept.from;
        if !heard {
            let recent_ms = self.recent_ms?;
            if now_ms.saturating_sub(kept.at) >= recent_ms {
                return None;
            }
        }
        kept.panes.get(pane_id)
    }
}

/// Tracks per-terminal `firstTurns`, OpenCode candidate sessions, `severalNamed`, and
/// [`SessionLabeler`] state across snapshots and event streams.
#[derive(Debug, Default, Clone)]
pub struct OpenCodeSessionTracker {
    first_turns: HashMap<String, u64>,
    sessions: HashMap<String, Vec<String>>,
    several_named: HashSet<String>,
    labeler: SessionLabeler,
}

impl OpenCodeSessionTracker {
    /// Creates a new [`OpenCodeSessionTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            first_turns: HashMap::new(),
            sessions: HashMap::new(),
            several_named: HashSet::new(),
            labeler: SessionLabeler::new(),
        }
    }

    /// Returns a reference to the underlying [`SessionLabeler`].
    #[must_use]
    pub const fn labeler(&self) -> &SessionLabeler {
        &self.labeler
    }

    /// Returns a mutable reference to the underlying [`SessionLabeler`].
    pub fn labeler_mut(&mut self) -> &mut SessionLabeler {
        &mut self.labeler
    }

    /// Records and returns the initial turn observed for `address` (`firstTurn`).
    pub fn first_turn(&mut self, address: &str, turn: Option<u64>) -> u64 {
        *self
            .first_turns
            .entry(address.to_owned())
            .or_insert_with(|| turn.unwrap_or(0))
    }

    /// Updates candidate OpenCode sessions for `address`, persisting changes via `ovis.opencode`
    /// (`noteSession`).
    pub fn note_session<H: LabelHcClient + ?Sized>(
        &mut self,
        hc: &H,
        address: &str,
        status: Option<&HcStatus>,
        records: Option<&Value>,
        labels: Option<&IndexMap<String, String>>,
    ) -> Vec<String> {
        let kept = labels
            .and_then(|map| map.get(OPENCODE_SESSIONS_LABEL))
            .map_or("", String::as_str);
        if agent_of_status(status).as_deref() != Some("opencode") {
            self.sessions.insert(address.to_owned(), Vec::new());
            self.several_named.remove(address);
            self.labeler.label(hc, address, kept, &[]);
            return Vec::new();
        }
        let pending = opencode_records(records);
        if pending.len() > 1 {
            self.several_named.insert(address.to_owned());
        } else if pending.len() == 1 {
            self.several_named.remove(address);
        }
        let before: Vec<String> = match self.sessions.get(address) {
            Some(existing) => existing.clone(),
            None => kept
                .split(' ')
                .filter(|id| !id.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
        };
        let mut named: Vec<String> = before
            .into_iter()
            .filter(|id| !pending.contains(id))
            .collect();
        named.extend(pending);
        if named.len() > NAMED_SESSIONS {
            let drop_count = named.len() - NAMED_SESSIONS;
            named.drain(0..drop_count);
        }
        self.sessions.insert(address.to_owned(), named.clone());
        self.labeler.label(hc, address, kept, &named);
        named
    }

    /// Resolves the [`AgentSessionInfo`] for `terminal` (`sessionOf`).
    pub fn session_of<H: LabelHcClient + ?Sized>(
        &mut self,
        hc: &H,
        terminal: &HcTerminal,
        hooks: Option<&dyn OpenCodeHooks>,
    ) -> Option<AgentSessionInfo> {
        let named = self.note_session(
            hc,
            &terminal.address,
            terminal.status.as_ref(),
            terminal.records.as_ref(),
            terminal.labels.as_ref(),
        );
        let titled: Vec<String> = match (named.is_empty(), terminal.title.as_deref(), hooks) {
            (false, Some(title), Some(h)) if !title.is_empty() => h.titled(title),
            _ => Vec::new(),
        };
        let untitled_shown: Option<Vec<UntitledShown>> = if !named.is_empty()
            && terminal.title.as_deref() == Some(OPENCODE_UNTITLED_TITLE)
            && !self.several_named.contains(&terminal.address)
        {
            hooks.and_then(|h| h.roots(&named, terminal.foreground.as_ref().map(|fg| fg.pid)))
        } else {
            None
        };
        let pending = opencode_records(terminal.records.as_ref());
        let facts = SessionFacts {
            named: Some(named),
            titled: Some(titled),
            untitled_shown,
            pending: Some(pending),
        };
        let agent = agent_of_status(terminal.status.as_ref());
        pane_session(agent.as_deref(), &facts).map(|info| AgentSessionInfo {
            agent: info.agent,
            source: info.source,
            kind: info.kind,
            value: info.value,
        })
    }

    /// Drops state for terminals no longer in `live` (`forgetTurns`).
    pub fn forget_turns(&mut self, live: &HashSet<String>) {
        self.first_turns.retain(|addr, _| live.contains(addr));
        let gone: Vec<String> = self
            .sessions
            .keys()
            .filter(|addr| !live.contains(*addr))
            .cloned()
            .collect();
        for addr in gone {
            self.sessions.remove(&addr);
            self.several_named.remove(&addr);
            self.labeler.forget(&addr);
        }
    }
}
