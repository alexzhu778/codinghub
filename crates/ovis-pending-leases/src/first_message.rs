//! Create-request `first_message` tracking (`askFirstMessage`, `queueFirstMessage`,
//! `holdRequested`, `launchBound`, `launchedNames`, `requesters`, `requested`).

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use ovis_core_composer_input::ClientId;
use ovis_pending_queue::{Fault, PANE_GONE};

/// Opaque handle returned by [`crate::PendingController::ask_first_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FirstMessageAskId(pub u64);

/// Pane-scoped event recorded before `ask.at(pane_id)` knew which pane belonged to the request.
#[derive(Debug, Clone, Default)]
pub struct EarlyPaneEvent {
    pub left: bool,
    pub fault: Option<Fault>,
}

/// In-flight state of a `first_message` create request before it is enqueued.
#[derive(Debug, Clone)]
pub struct AskedState {
    pub page: Option<ClientId>,
    pub pane_id: Option<String>,
    pub left: bool,
    pub fault: Option<Fault>,
    pub early: HashMap<String, EarlyPaneEvent>,
}

/// Outcome of `bind_launched`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    Bound,
    Wait,
    Ended,
}

/// Tracks `first_message` create requests, requester ownership, and launch-bound metadata.
#[derive(Debug)]
pub struct FirstMessageTracker {
    pub asking: IndexMap<FirstMessageAskId, AskedState>,
    pub launch_bound: HashSet<String>,
    pub launched_names: HashMap<String, String>,
    pub requesters: HashMap<String, ClientId>,
    pub requested: HashMap<ClientId, HashSet<String>>,
    next_ask_id: u64,
    next_first_request_id: i64,
}

impl Default for FirstMessageTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FirstMessageTracker {
    /// Creates an empty [`FirstMessageTracker`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            asking: IndexMap::new(),
            launch_bound: HashSet::new(),
            launched_names: HashMap::new(),
            requesters: HashMap::new(),
            requested: HashMap::new(),
            next_ask_id: 1,
            next_first_request_id: -1,
        }
    }

    /// Allocates the next negative `request_id` for a `FIRST_MESSAGE_OWNER` row.
    pub fn next_request_id(&mut self) -> i64 {
        let id = self.next_first_request_id;
        self.next_first_request_id -= 1;
        id
    }

    /// Registers a new `askFirstMessage` handle for `page`.
    pub fn ask(&mut self, page: Option<ClientId>) -> FirstMessageAskId {
        let id = FirstMessageAskId(self.next_ask_id);
        self.next_ask_id = self.next_ask_id.saturating_add(1);
        self.asking.insert(
            id,
            AskedState {
                page,
                pane_id: None,
                left: false,
                fault: None,
                early: HashMap::new(),
            },
        );
        id
    }

    /// Associates `ask_id` with `pane_id`, folding any early events recorded for `pane_id`
    /// (`ask.at(paneId)`).
    pub fn at(&mut self, ask_id: FirstMessageAskId, pane_id: &str) {
        let Some(ask) = self.asking.get_mut(&ask_id) else {
            return;
        };
        if ask.pane_id.is_some() {
            return;
        }
        ask.pane_id = Some(pane_id.to_owned());
        let before = ask.early.remove(pane_id);
        ask.early.clear();
        if let Some(ev) = before {
            if ev.left {
                ask.left = true;
            }
            if let Some(fault) = ev.fault {
                ask.fault = Some(fault);
            }
        }
    }

    /// Removes `ask_id` from active `asking` tracking (`ask.end()`).
    pub fn end(&mut self, ask_id: FirstMessageAskId) {
        self.asking.shift_remove(&ask_id);
    }

    /// Returns a reference to an active [`AskedState`].
    #[must_use]
    pub fn get_ask(&self, ask_id: FirstMessageAskId) -> Option<&AskedState> {
        self.asking.get(&ask_id)
    }

    /// Records that `client` left `pane_id` (or all panes if `None`), updating all matching
    /// `asking` entries and returning the IDs of already-listed `first_message` items to hold.
    pub fn on_hold_requested(&mut self, client: ClientId, pane_id: Option<&str>) -> Vec<String> {
        for ask in self.asking.values_mut() {
            if ask.page != Some(client) {
                continue;
            }
            if pane_id.is_none() || ask.pane_id.as_deref() == pane_id {
                ask.left = true;
            } else if ask.pane_id.is_none()
                && let Some(pid) = pane_id
            {
                let entry = ask.early.entry(pid.to_owned()).or_default();
                entry.left = true;
            }
        }

        let Some(items) = self.requested.get_mut(&client) else {
            return Vec::new();
        };
        let to_hold: Vec<String> = items.iter().cloned().collect();
        // Caller filters by pane_id using PendingInputs because item.pane_id lives on PendingRecord.
        // We return all candidate IDs and let caller call `detach_requester` for the ones matching pane_id.
        to_hold
    }

    /// Detaches requester ownership for `item_id` owned by `client`.
    pub fn detach_requester(&mut self, client: ClientId, item_id: &str) {
        if let Some(set) = self.requested.get_mut(&client) {
            set.remove(item_id);
        }
        self.requesters.remove(item_id);
    }

    /// Records a pane-level fault on all active `asking` entries (`holdPendingPane`).
    ///
    /// A pane that ended (`pane_not_found`) stays ended regardless of subsequent faults.
    pub fn on_hold_pane(&mut self, pane_id: &str, fault: &Fault) {
        for ask in self.asking.values_mut() {
            if ask.pane_id.as_deref() == Some(pane_id) {
                let already_gone = ask.fault.as_ref().is_some_and(|f| f.code == PANE_GONE);
                if !already_gone {
                    ask.fault = Some(fault.clone());
                }
            } else if ask.pane_id.is_none() {
                let entry = ask.early.entry(pane_id.to_owned()).or_default();
                let already_gone = entry.fault.as_ref().is_some_and(|f| f.code == PANE_GONE);
                if !already_gone {
                    entry.fault = Some(fault.clone());
                }
            }
        }
    }

    /// Registers `page` as the delivering requester for `item_id`.
    pub fn register_requester(&mut self, item_id: &str, page: ClientId) {
        self.requesters.insert(item_id.to_owned(), page);
        self.requested
            .entry(page)
            .or_default()
            .insert(item_id.to_owned());
    }

    /// Returns the delivering requester for `item_id`, if any.
    #[must_use]
    pub fn requester_of(&self, item_id: &str) -> Option<ClientId> {
        self.requesters.get(item_id).copied()
    }

    /// Removes `client` from `requested` when its connection closes.
    pub fn remove_client(&mut self, client: ClientId) {
        self.requested.remove(&client);
    }
}
