//! Minimal port of `src/lib/pendingMessages.ts` (`PendingMessageStore`) needed by
//! two integration tests in `server/pending-input.test.ts`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use pending_input::{Fault, PendingMessage, PendingState, PendingWaiting, Removed};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "ovis:pending:";

pub trait StoragePort {
    fn get_item(&self, key: &str) -> Option<String>;
    fn set_item(&mut self, key: &str, value: String);
    fn remove_item(&mut self, key: &str);
}

#[derive(Default, Clone)]
pub struct MemoryStorage {
    data: Rc<RefCell<HashMap<String, String>>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl StoragePort for MemoryStorage {
    fn get_item(&self, key: &str) -> Option<String> {
        self.data.borrow().get(key).cloned()
    }

    fn set_item(&mut self, key: &str, value: String) {
        self.data.borrow_mut().insert(key.to_owned(), value);
    }

    fn remove_item(&mut self, key: &str) {
        self.data.borrow_mut().remove(key);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMessageView {
    pub id: String,
    pub request_id: i64,
    pub text: String,
    pub state: PendingState,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sending_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Fault>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<PendingWaiting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_only: Option<bool>,
    #[serde(skip)]
    pub server_owned: bool,
    #[serde(rename = "resendInFlight", skip_serializing_if = "Option::is_none")]
    pub resend_in_flight: Option<bool>,
    #[serde(rename = "resendGeneration", skip_serializing_if = "Option::is_none")]
    pub resend_generation: Option<u64>,
    #[serde(rename = "heldByRequest", skip_serializing_if = "Option::is_none")]
    pub held_by_request: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredPayload {
    #[serde(default)]
    version: u32,
    messages: Vec<PendingMessageView>,
}

fn requested_hold(message: &PendingMessage) -> bool {
    message.state == PendingState::Held && message.error.is_none()
}

pub struct PendingMessageStore<S: StoragePort> {
    storage: S,
    rows: IndexMap<String, Vec<PendingMessageView>>,
    scopes: HashMap<String, HashMap<String, String>>,
    removed: HashMap<String, HashMap<String, HashSet<String>>>,
    saved: HashMap<String, Option<String>>,
    busy: HashSet<(String, String)>,
    unconfirmed: HashSet<(String, String)>,
}

impl<S: StoragePort> PendingMessageStore<S> {
    pub fn new(storage: S) -> Self {
        Self {
            storage,
            rows: IndexMap::new(),
            scopes: HashMap::new(),
            removed: HashMap::new(),
            saved: HashMap::new(),
            busy: HashSet::new(),
            unconfirmed: HashSet::new(),
        }
    }

    fn is_busy(&self, owner: &str, id: &str) -> bool {
        self.busy.contains(&(owner.to_owned(), id.to_owned()))
    }

    fn restored(raw: Option<&str>, saved: bool) -> Vec<PendingMessageView> {
        let Some(raw) = raw else {
            return Vec::new();
        };
        let Ok(payload) = serde_json::from_str::<StoredPayload>(raw) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for msg in payload.messages {
            if msg.id.is_empty() || !seen.insert(msg.id.clone()) {
                continue;
            }
            let held_by_request = msg.held_by_request == Some(true)
                || (msg.state == PendingState::Held && msg.error.is_none());
            let state = if (saved || held_by_request)
                && msg.state == PendingState::Held
                && msg.resend_in_flight != Some(true)
            {
                PendingState::Held
            } else {
                PendingState::Uncertain
            };
            out.push(PendingMessageView {
                id: msg.id,
                request_id: msg.request_id,
                text: msg.text,
                state,
                created_at: msg.created_at,
                sending_at: None,
                error: msg.error,
                waiting: None,
                agent_only: msg.agent_only.filter(|&b| b),
                server_owned: false,
                resend_in_flight: msg.resend_in_flight.filter(|&b| b),
                resend_generation: msg.resend_generation,
                held_by_request: if held_by_request { Some(true) } else { None },
            });
        }
        out
    }

    pub fn read(&mut self, owner: &str) -> Vec<PendingMessageView> {
        if let Some(cached) = self.rows.get(owner) {
            return cached.clone();
        }
        let raw = self.storage.get_item(&format!("{PREFIX}{owner}"));
        let messages = Self::restored(raw.as_deref(), false);
        self.saved.insert(owner.to_owned(), raw);
        self.rows.insert(owner.to_owned(), messages.clone());
        messages
    }

    pub fn refresh(&mut self, owner: &str) {
        let raw = self.storage.get_item(&format!("{PREFIX}{owner}"));
        if self.saved.get(owner).map(Option::as_deref) == Some(raw.as_deref()) {
            return;
        }
        let mut next = Self::restored(raw.as_deref(), false);
        let current = self.read(owner);
        for own in current
            .into_iter()
            .filter(|m| m.server_owned || self.is_busy(owner, &m.id))
        {
            if let Some(slot) = next.iter_mut().find(|m| m.id == own.id) {
                if slot.resend_in_flight == Some(true) {
                    let gen = slot.resend_generation.or(own.resend_generation);
                    let state = if self
                        .unconfirmed
                        .contains(&(owner.to_owned(), own.id.clone()))
                    {
                        own.state
                    } else {
                        PendingState::Uncertain
                    };
                    *slot = PendingMessageView {
                        resend_generation: gen,
                        resend_in_flight: Some(true),
                        state,
                        ..own
                    };
                } else {
                    *slot = own;
                }
            } else {
                next.push(own);
            }
        }
        self.saved.insert(owner.to_owned(), raw);
        self.rows.insert(owner.to_owned(), next);
    }

    fn write(&mut self, owner: &str, messages: Vec<PendingMessageView>) {
        self.rows.insert(owner.to_owned(), messages.clone());
        let key = format!("{PREFIX}{owner}");
        if messages.is_empty() {
            self.storage.remove_item(&key);
            self.saved.insert(owner.to_owned(), None);
            return;
        }
        let serialized: Vec<PendingMessageView> = messages
            .into_iter()
            .map(|mut msg| {
                if self
                    .unconfirmed
                    .contains(&(owner.to_owned(), msg.id.clone()))
                    || msg.resend_in_flight == Some(true)
                {
                    msg.state = PendingState::Uncertain;
                    msg.resend_in_flight = Some(true);
                }
                msg
            })
            .collect();
        if let Ok(raw) = serde_json::to_string(&StoredPayload {
            version: 1,
            messages: serialized,
        }) {
            self.storage.set_item(&key, raw.clone());
            self.saved.insert(owner.to_owned(), Some(raw));
        }
    }

    pub fn accept(&mut self, owner: &str, message: PendingMessage, scope: Option<&str>) {
        self.refresh(owner);
        let _ = self.read(owner);
        if let Some(seen) = self.removed.get(owner).and_then(|m| m.get(&message.id)) {
            let blocked = match scope {
                None => !seen.is_empty(),
                Some(sc) => seen.contains(sc),
            };
            if blocked {
                return;
            }
        }
        self.refresh(owner);
        let proofs = self.scopes.entry(owner.to_owned()).or_default();
        match scope {
            None => {
                proofs.remove(&message.id);
            }
            Some(sc) => {
                proofs.insert(message.id.clone(), sc.to_owned());
            }
        }
        let previous = self.read(owner);
        let prev_row = previous.iter().find(|item| item.id == message.id);
        let resend_in_flight = prev_row.and_then(|item| item.resend_in_flight);
        let resend_generation = prev_row.and_then(|item| item.resend_generation);
        let held_by_request = prev_row.is_some_and(|item| item.held_by_request == Some(true))
            || requested_hold(&message);

        let mut state = if resend_in_flight == Some(true)
            || (scope.is_none()
                && matches!(message.state, PendingState::Queued | PendingState::Sending))
        {
            PendingState::Uncertain
        } else {
            message.state
        };
        if scope.is_none() && state == PendingState::Held && !held_by_request {
            state = PendingState::Uncertain;
        }

        let view = PendingMessageView {
            id: message.id.clone(),
            request_id: message.request_id,
            text: message.text,
            state,
            created_at: message.created_at,
            sending_at: message.sending_at,
            error: message.error,
            waiting: message.waiting,
            agent_only: message.agent_only,
            server_owned: scope.is_some(),
            resend_in_flight,
            resend_generation,
            held_by_request: if held_by_request { Some(true) } else { None },
        };

        let mut next = previous;
        if let Some(slot) = next.iter_mut().find(|item| item.id == message.id) {
            *slot = view;
        } else {
            next.push(view);
        }
        self.write(owner, next);
    }

    pub fn publish(
        &mut self,
        owner: &str,
        messages: Vec<PendingMessage>,
        removed: Vec<Removed>,
        scope: &str,
    ) {
        for message in messages {
            self.accept(owner, message, Some(scope));
        }
        self.refresh(owner);
        let deleted: HashSet<String> = {
            let proofs = self.scopes.get(owner);
            removed
                .iter()
                .filter(|item| {
                    proofs
                        .and_then(|p| p.get(&item.id))
                        .is_some_and(|s| s == scope)
                })
                .map(|item| item.id.clone())
                .collect()
        };
        let receipts = self.removed.entry(owner.to_owned()).or_default();
        for item in &removed {
            receipts
                .entry(item.id.clone())
                .or_default()
                .insert(scope.to_owned());
        }
        if !deleted.is_empty() {
            self.refresh(owner);
            if let Some(proofs) = self.scopes.get_mut(owner) {
                for id in &deleted {
                    proofs.remove(id);
                }
                if proofs.is_empty() {
                    self.scopes.remove(owner);
                }
            }
            let remaining = self
                .read(owner)
                .into_iter()
                .filter(|m| !deleted.contains(&m.id))
                .collect();
            self.write(owner, remaining);
        }
    }

    pub fn suspend(&mut self, owner: &str, scope: &str) {
        self.refresh(owner);
        let current = self.read(owner);
        let mut changed = false;
        let mut next = Vec::with_capacity(current.len());
        for mut message in current {
            let owned_by_scope = self
                .scopes
                .get(owner)
                .and_then(|p| p.get(&message.id))
                .is_some_and(|s| s == scope);
            if owned_by_scope {
                if let Some(proofs) = self.scopes.get_mut(owner) {
                    proofs.remove(&message.id);
                }
                changed = true;
                message.server_owned = false;
                message.state = if message.held_by_request == Some(true)
                    && message.state == PendingState::Held
                    && message.resend_in_flight != Some(true)
                {
                    PendingState::Held
                } else {
                    PendingState::Uncertain
                };
            }
            next.push(message);
        }
        if self.scopes.get(owner).is_some_and(HashMap::is_empty) {
            self.scopes.remove(owner);
        }
        if changed {
            self.write(owner, next);
        }
    }

    pub fn suspend_scope(&mut self, scope: &str) {
        let owners: Vec<String> = self.rows.keys().cloned().collect();
        for owner in owners {
            self.suspend(&owner, scope);
        }
    }

    pub fn begin(&mut self, owner: &str, id: &str) -> bool {
        if self.is_busy(owner, id) || !self.read(owner).iter().any(|m| m.id == id) {
            return false;
        }
        self.busy.insert((owner.to_owned(), id.to_owned()));
        let rows = self.read(owner);
        self.rows.insert(owner.to_owned(), rows);
        true
    }

    pub fn unconfirm(&mut self, owner: &str, id: &str) -> bool {
        let raw = self.storage.get_item(&format!("{PREFIX}{owner}"));
        let saved = Self::restored(raw.as_deref(), false);
        if saved
            .iter()
            .find(|m| m.id == id)
            .is_some_and(|m| m.resend_in_flight == Some(true))
            && !self
                .unconfirmed
                .contains(&(owner.to_owned(), id.to_owned()))
        {
            return false;
        }
        self.refresh(owner);
        self.unconfirmed.insert((owner.to_owned(), id.to_owned()));
        let rows = self.read(owner);
        self.write(owner, rows);
        true
    }
}
