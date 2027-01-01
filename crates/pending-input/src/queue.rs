//! Port of `PendingInputs`, `PendingInputError`, `PendingRecord`, and constants
//! from `server/pending-input.ts`.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use crate::identity::PendingIdentity;
use crate::protocol::{
    AgentStatus, Fault, HeldCopyReply, PendingMessage, PendingState, PendingWaiting,
    RemovalOutcome, Removed, TurnReceipt,
};
use crate::submit_outcome::submit_not_typed;
use crate::time::format_iso_utc_ms;

pub const PENDING_START_TIMEOUT_MS: i64 = 10_000;
pub const MAX_PENDING_PER_OWNER: usize = 32;
pub const MAX_PENDING_PER_PANE: usize = 1;
const MAX_PENDING_TOTAL: usize = 256;
const MAX_PENDING_DISPOSITIONS: usize = 1024;
const MAX_PENDING_CHARS: usize = 20_000;
const CLOSED_RETENTION_MS: i64 = 60_000;

fn behind_paste_fault() -> Fault {
    Fault::new(
        "pending_held",
        "An earlier message is in the terminal's input line; send this one after it is cleared or sent",
    )
}

fn default_lease_lost_fault() -> Fault {
    Fault::new(
        "pending_lease_lost",
        "The pane connection changed; send this message explicitly after reviewing it",
    )
}

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn js_trim_is_empty(s: &str) -> bool {
    s.trim_matches(is_js_whitespace).is_empty()
}

/// Port of `PendingInputError` in `server/pending-input.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInputError {
    pub code: String,
    pub message: String,
}

impl PendingInputError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PendingInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PendingInputError {}

/// Port of `PendingRecord<Owner, Lease>` in `server/pending-input.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRecord<Owner, Lease> {
    pub owner: Owner,
    pub pane_id: String,
    pub lease: Lease,
    pub identity: PendingIdentity,
    pub message: PendingMessage,
    pub in_flight: bool,
    /// Internal monotonic identity matching JS object reference identity.
    #[serde(skip)]
    pub(crate) seq: u64,
}

/// Port of `settle`'s `uncertain: boolean | "preserve-turn"` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UncertainMode {
    #[default]
    None,
    Uncertain,
    PreserveTurn,
}

/// Opaque handle returned by `await_turn` and passed to `turn_over`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TurnWait(u64);

/// Opaque handle identifying an in-flight `resend` operation across pane moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResendHandle(u64);

/// Result of starting a `resend` call (split-phase equivalent of JS `Promise<HeldCopyReply>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResendStart {
    /// Already resolved from a retained disposition or a settled resend receipt.
    Immediate(HeldCopyReply),
    /// Another call with the same `(pane_id, id, generation)` is already in flight.
    InFlight(ResendHandle),
    /// This call acquired the slot and should run its task, then call `complete_resend` or `fail_resend`.
    Started(ResendHandle),
    /// A previous call with the same `(pane_id, id, generation)` rejected with an error.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartPhase {
    Interruption,
    Working,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadSource {
    Event,
    Read,
    Snapshot,
}

#[derive(Debug, Clone)]
struct TurnGate {
    gate_id: u64,
    by: String,
    committed: bool,
    saw_working: bool,
    completed: bool,
    deadline: Option<i64>,
    restart: Option<RestartPhase>,
    joined: Option<i64>,
    lenient: bool,
    since: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct ActiveTurn {
    wait_id: u64,
    gate_id: u64,
}

struct RecordEntry<Owner, Lease> {
    record: PendingRecord<Owner, Lease>,
    moved_in_flight: bool,
    review_only: bool,
}

struct RemovedEntry<Owner> {
    owner: Owner,
    pane_id: String,
    outcome: RemovalOutcome,
    at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResendKey {
    pane_id: String,
    id: String,
    generation: u64,
}

#[derive(Debug, Clone)]
enum ResendState {
    InFlight,
    Settled(HeldCopyReply),
    Failed,
}

struct ResendEntry {
    seq: u64,
    id: String,
    pane_id: String,
    fingerprint: String,
    settled_at: Option<i64>,
    uncertain: bool,
    state: ResendState,
}

/// Resend entry overwritten in `resends` by `move_pane(from -> to)`.
/// Mirrors JS closure capture: no longer in `this.resends` (so `discard`, `move`,
/// and `begin_resend` do not see it), yet still executes its settlement callback
/// and resolves its handle when it finishes.
struct DetachedResend {
    id: String,
    pane_id: String,
    settled_at: Option<i64>,
    state: ResendState,
}

type ChangedCallback<Owner> =
    Box<dyn FnMut(&Owner, &str, Vec<PendingMessage>, Option<Vec<Removed>>)>;

/// Port of `PendingInputs<Owner, Lease>` in `server/pending-input.ts`.
pub struct PendingInputs<Owner, Lease> {
    records: IndexMap<String, RecordEntry<Owner, Lease>>,
    statuses: HashMap<String, AgentStatus>,
    events: HashMap<String, u64>,
    gates: IndexMap<String, TurnGate>,
    turns: HashMap<String, ActiveTurn>,
    read_at: HashMap<String, i64>,
    read_by: HashMap<String, ReadSource>,
    waits: HashMap<String, PendingWaiting>,
    closed: IndexMap<Owner, i64>,
    removed: IndexMap<String, RemovedEntry<Owner>>,
    resends: IndexMap<ResendKey, ResendEntry>,
    detached_resends: HashMap<u64, DetachedResend>,

    changed: ChangedCallback<Owner>,
    now: Box<dyn Fn() -> i64>,
    elapsed: Option<Box<dyn Fn() -> i64>>,
    start_timeout_ms: i64,
    new_id: Option<Box<dyn FnMut() -> String>>,
    per_pane: Box<dyn Fn(&Owner) -> bool>,

    next_record_seq: u64,
    next_gate_id: u64,
    next_turn_wait_id: u64,
    next_resend_seq: u64,
    next_default_id: u64,
}

impl<Owner, Lease> PendingInputs<Owner, Lease>
where
    Owner: Clone + Eq + Hash,
    Lease: Clone,
{
    /// Creates a new `PendingInputs` queue with externally supplied change callback and clock.
    pub fn new(
        changed: impl FnMut(&Owner, &str, Vec<PendingMessage>, Option<Vec<Removed>>) + 'static,
        now: impl Fn() -> i64 + 'static,
    ) -> Self {
        Self {
            records: IndexMap::new(),
            statuses: HashMap::new(),
            events: HashMap::new(),
            gates: IndexMap::new(),
            turns: HashMap::new(),
            read_at: HashMap::new(),
            read_by: HashMap::new(),
            waits: HashMap::new(),
            closed: IndexMap::new(),
            removed: IndexMap::new(),
            resends: IndexMap::new(),
            detached_resends: HashMap::new(),
            changed: Box::new(changed),
            now: Box::new(now),
            elapsed: None,
            start_timeout_ms: PENDING_START_TIMEOUT_MS,
            new_id: None,
            per_pane: Box::new(|_| false),
            next_record_seq: 0,
            next_gate_id: 0,
            next_turn_wait_id: 0,
            next_resend_seq: 0,
            next_default_id: 0,
        }
    }

    pub fn with_start_timeout_ms(mut self, start_timeout_ms: i64) -> Self {
        self.start_timeout_ms = start_timeout_ms;
        self
    }

    pub fn with_new_id(mut self, new_id: impl FnMut() -> String + 'static) -> Self {
        self.new_id = Some(Box::new(new_id));
        self
    }

    pub fn with_per_pane(mut self, per_pane: impl Fn(&Owner) -> bool + 'static) -> Self {
        self.per_pane = Box::new(per_pane);
        self
    }

    pub fn with_elapsed(mut self, elapsed: impl Fn() -> i64 + 'static) -> Self {
        self.elapsed = Some(Box::new(elapsed));
        self
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn elapsed_ms(&self) -> i64 {
        match &self.elapsed {
            Some(f) => f(),
            None => (self.now)(),
        }
    }

    fn alloc_id(&mut self) -> String {
        if let Some(f) = &mut self.new_id {
            f()
        } else {
            self.next_default_id += 1;
            format!("pending-auto-{}", self.next_default_id)
        }
    }

    fn alloc_record_seq(&mut self) -> u64 {
        self.next_record_seq += 1;
        self.next_record_seq
    }

    fn alloc_gate_id(&mut self) -> u64 {
        self.next_gate_id += 1;
        self.next_gate_id
    }

    fn alloc_turn_wait_id(&mut self) -> u64 {
        self.next_turn_wait_id += 1;
        self.next_turn_wait_id
    }

    fn alloc_resend_seq(&mut self) -> u64 {
        self.next_resend_seq += 1;
        self.next_resend_seq
    }

    fn matches_record(&self, item: &PendingRecord<Owner, Lease>) -> bool {
        self.records
            .get(&item.message.id)
            .is_some_and(|entry| entry.record.seq == item.seq)
    }

    fn blocks_queue(entry: &RecordEntry<Owner, Lease>) -> bool {
        entry.record.message.state == PendingState::Uncertain && !entry.review_only
    }

    /// Starts a held-copy resend (split-phase equivalent of TS `resend()`).
    pub fn begin_resend(
        &mut self,
        pane_id: &str,
        id: &str,
        fingerprint: &str,
        generation: u64,
    ) -> Result<ResendStart, PendingInputError> {
        let key = ResendKey {
            pane_id: pane_id.to_owned(),
            id: id.to_owned(),
            generation,
        };
        self.expire_resends();

        let outcome = self.removed.get(id);
        if outcome.is_some_and(|o| o.pane_id == pane_id && o.outcome == RemovalOutcome::Discarded) {
            return Ok(ResendStart::Immediate(HeldCopyReply::err(
                "pending_discarded",
                Some("This pending message was withdrawn".to_owned()),
            )));
        }

        if let Some(previous) = self.resends.get(&key) {
            if previous.fingerprint != fingerprint {
                return Err(PendingInputError::new(
                    "invalid_submit_id",
                    "This resend id already belongs to another message",
                ));
            }
        }

        if outcome.is_some_and(|o| o.pane_id == pane_id && o.outcome == RemovalOutcome::Consumed) {
            return Ok(ResendStart::Immediate(HeldCopyReply::ok()));
        }

        let is_dismissed =
            outcome.is_some_and(|o| o.pane_id == pane_id && o.outcome == RemovalOutcome::Dismissed);
        let is_record_uncertain = self.records.get(id).is_some_and(|entry| {
            entry.record.pane_id == pane_id && entry.record.message.state == PendingState::Uncertain
        });
        let is_resend_uncertain = self
            .resends
            .values()
            .any(|entry| entry.id == id && entry.pane_id == pane_id && entry.uncertain);

        if is_dismissed || is_record_uncertain || is_resend_uncertain {
            return Ok(ResendStart::Immediate(HeldCopyReply::err(
                "pending_uncertain",
                Some("Check the terminal before sending this message again".to_owned()),
            )));
        }

        if outcome.is_some_and(|o| o.pane_id == pane_id) {
            return Ok(ResendStart::Immediate(HeldCopyReply::ok()));
        }

        if let Some(previous) = self.resends.get(&key) {
            return Ok(match &previous.state {
                ResendState::InFlight => ResendStart::InFlight(ResendHandle(previous.seq)),
                ResendState::Settled(reply) => ResendStart::Immediate(reply.clone()),
                ResendState::Failed => ResendStart::Failed,
            });
        }

        if self.resends.len() >= MAX_PENDING_TOTAL {
            return Err(PendingInputError::new(
                "pending_limit",
                "Too many held-copy sends are still retained; try again later",
            ));
        }

        let seq = self.alloc_resend_seq();
        self.resends.insert(
            key,
            ResendEntry {
                seq,
                id: id.to_owned(),
                pane_id: pane_id.to_owned(),
                fingerprint: fingerprint.to_owned(),
                settled_at: None,
                uncertain: false,
                state: ResendState::InFlight,
            },
        );
        Ok(ResendStart::Started(ResendHandle(seq)))
    }

    /// Completes an in-flight resend started via `begin_resend`.
    pub fn complete_resend(
        &mut self,
        handle: &ResendHandle,
        reply: HeldCopyReply,
        ambiguous: impl FnOnce(&str) -> bool,
    ) -> HeldCopyReply {
        let settled_at = self.elapsed_ms();
        let is_uncertain = !reply.ok && ambiguous(reply.code.as_deref().unwrap_or(""));

        let mut target: Option<(String, String)> = None;
        for entry in self.resends.values_mut() {
            if entry.seq == handle.0 {
                entry.uncertain = is_uncertain;
                entry.settled_at = Some(settled_at);
                entry.state = ResendState::Settled(reply.clone());
                target = Some((entry.id.clone(), entry.pane_id.clone()));
                break;
            }
        }
        if target.is_none() {
            if let Some(entry) = self.detached_resends.get_mut(&handle.0) {
                entry.settled_at = Some(settled_at);
                entry.state = ResendState::Settled(reply.clone());
                target = Some((entry.id.clone(), entry.pane_id.clone()));
            }
        }

        if let Some((id, pane_id)) = target {
            let item_matches = self
                .records
                .get(&id)
                .map(|entry| (entry.record.pane_id == pane_id, entry.review_only));
            if let Some((same_pane, review_only)) = item_matches {
                if reply.ok && same_pane {
                    self.finish_by_id(&id, RemovalOutcome::Sent, None);
                } else if is_uncertain && same_pane && !review_only {
                    let error = Fault::new(
                        reply
                            .code
                            .clone()
                            .unwrap_or_else(|| "pending_uncertain".to_owned()),
                        reply.message.clone().unwrap_or_else(|| {
                            "Check the terminal before sending this message again".to_owned()
                        }),
                    );
                    let owner = if let Some(entry) = self.records.get_mut(&id) {
                        entry.record.message.state = PendingState::Uncertain;
                        entry.record.message.error = Some(error.clone());
                        Some(entry.record.owner.clone())
                    } else {
                        None
                    };
                    if self.gates.get(&pane_id).is_some_and(|gate| gate.completed) {
                        self.gates.shift_remove(&pane_id);
                    }
                    self.hold_pane(&pane_id, error);
                    if let Some(owner) = owner {
                        self.publish(&owner, &pane_id, None);
                    }
                }
            }
        }

        reply
    }

    /// Marks an in-flight resend as failed (equivalent to the task promise rejecting in JS).
    pub fn fail_resend(&mut self, handle: &ResendHandle) {
        let settled_at = self.elapsed_ms();
        for entry in self.resends.values_mut() {
            if entry.seq == handle.0 {
                entry.settled_at = Some(settled_at);
                entry.state = ResendState::Failed;
                return;
            }
        }
        if let Some(entry) = self.detached_resends.get_mut(&handle.0) {
            entry.settled_at = Some(settled_at);
            entry.state = ResendState::Failed;
        }
    }

    /// Reads the settled reply for a `ResendHandle`, if completed.
    pub fn resend_reply(&self, handle: &ResendHandle) -> Option<HeldCopyReply> {
        if let Some(entry) = self.resends.values().find(|entry| entry.seq == handle.0) {
            return match &entry.state {
                ResendState::Settled(reply) => Some(reply.clone()),
                _ => None,
            };
        }
        self.detached_resends
            .get(&handle.0)
            .and_then(|entry| match &entry.state {
                ResendState::Settled(reply) => Some(reply.clone()),
                _ => None,
            })
    }

    /// Convenience synchronous wrapper around `begin_resend` + `complete_resend`
    /// with default ambiguity check `!submit_not_typed(code)`.
    pub fn resend_sync(
        &mut self,
        pane_id: &str,
        id: &str,
        fingerprint: &str,
        generation: u64,
        task: impl FnOnce() -> HeldCopyReply,
    ) -> Result<HeldCopyReply, PendingInputError> {
        self.resend_sync_with_ambiguous(pane_id, id, fingerprint, generation, task, |code| {
            !submit_not_typed(code)
        })
    }

    /// Convenience synchronous wrapper with a custom ambiguity predicate.
    pub fn resend_sync_with_ambiguous(
        &mut self,
        pane_id: &str,
        id: &str,
        fingerprint: &str,
        generation: u64,
        task: impl FnOnce() -> HeldCopyReply,
        ambiguous: impl FnOnce(&str) -> bool,
    ) -> Result<HeldCopyReply, PendingInputError> {
        match self.begin_resend(pane_id, id, fingerprint, generation)? {
            ResendStart::Immediate(reply) => Ok(reply),
            ResendStart::Started(handle) => {
                let reply = task();
                Ok(self.complete_resend(&handle, reply, ambiguous))
            }
            ResendStart::InFlight(handle) => Ok(self
                .resend_reply(&handle)
                .unwrap_or_else(|| HeldCopyReply::err("pending_busy", None))),
            ResendStart::Failed => Err(PendingInputError::new(
                "resend_failed",
                "Held-copy resend failed",
            )),
        }
    }

    fn expire_resends(&mut self) {
        let elapsed = self.elapsed_ms();
        let expired_keys: Vec<ResendKey> = self
            .resends
            .iter()
            .filter_map(|(key, entry)| {
                let settled_at = entry.settled_at?;
                if !(entry.uncertain && self.records.contains_key(&entry.id))
                    && elapsed - settled_at >= CLOSED_RETENTION_MS
                {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in expired_keys {
            self.resends.shift_remove(&key);
        }
        self.detached_resends.retain(|_, entry| {
            entry
                .settled_at
                .is_none_or(|at| elapsed - at < CLOSED_RETENTION_MS)
        });
    }

    pub fn list(&self, owner: &Owner, pane_id: &str) -> Vec<PendingMessage> {
        let waiting = self.waits.get(pane_id).copied();
        self.records
            .values()
            .filter(|entry| &entry.record.owner == owner && entry.record.pane_id == pane_id)
            .map(|entry| {
                let mut msg = entry.record.message.clone();
                if let Some(w) = waiting {
                    if msg.state == PendingState::Queued {
                        msg.waiting = Some(w);
                    }
                }
                msg
            })
            .collect()
    }

    pub fn waiting_for(&mut self, pane_id: &str, waiting: Option<PendingWaiting>) {
        if self.waits.get(pane_id).copied() == waiting {
            return;
        }
        match waiting {
            None => {
                self.waits.remove(pane_id);
            }
            Some(w) => {
                self.waits.insert(pane_id.to_owned(), w);
            }
        }
        let owners: IndexSet<Owner> = self
            .records
            .values()
            .filter(|entry| {
                entry.record.pane_id == pane_id
                    && entry.record.message.state == PendingState::Queued
            })
            .map(|entry| entry.record.owner.clone())
            .collect();
        for owner in owners {
            self.publish(&owner, pane_id, None);
        }
    }

    pub fn sending_waits_for(
        &mut self,
        item: &PendingRecord<Owner, Lease>,
        waiting: Option<PendingWaiting>,
    ) {
        if !self.matches_record(item) {
            return;
        }
        let (owner, pane_id) = match self.records.get_mut(&item.message.id) {
            Some(entry) => {
                if entry.record.message.waiting == waiting {
                    return;
                }
                entry.record.message.waiting = waiting;
                (entry.record.owner.clone(), entry.record.pane_id.clone())
            }
            None => return,
        };
        self.publish(&owner, &pane_id, None);
    }

    pub fn hold_queued(&mut self, pane_id: &str, fault: Fault) {
        let mut owners = IndexSet::new();
        for entry in self.records.values_mut() {
            if entry.record.pane_id != pane_id
                || entry.record.in_flight
                || entry.record.message.state != PendingState::Queued
            {
                continue;
            }
            entry.record.message.state = PendingState::Held;
            entry.record.message.error = Some(fault.clone());
            owners.insert(entry.record.owner.clone());
        }
        for owner in owners {
            self.publish(&owner, pane_id, None);
        }
    }

    fn publish(&mut self, owner: &Owner, pane_id: &str, removed: Option<Vec<Removed>>) {
        let messages = self.list(owner, pane_id);
        (self.changed)(owner, pane_id, messages, removed);
    }

    fn finish_by_id(&mut self, id: &str, outcome: RemovalOutcome, turn: Option<TurnReceipt>) {
        let Some(entry) = self.records.shift_remove(id) else {
            return;
        };
        let owner = entry.record.owner;
        let pane_id = entry.record.pane_id;
        let msg_id = entry.record.message.id;
        let at = self.elapsed_ms();
        self.removed.insert(
            msg_id.clone(),
            RemovedEntry {
                owner: owner.clone(),
                pane_id: pane_id.clone(),
                outcome,
                at,
            },
        );
        let (turn_id, receipt) = match turn {
            Some(t) => (Some(t.turn_id), Some(t.receipt)),
            None => (None, None),
        };
        self.publish(
            &owner,
            &pane_id,
            Some(vec![Removed {
                id: msg_id,
                outcome,
                turn_id,
                receipt,
            }]),
        );
    }

    pub fn outcome(&self, owner: &Owner, pane_id: &str, id: &str) -> Option<RemovalOutcome> {
        let receipt = self.removed.get(id)?;
        if &receipt.owner == owner && receipt.pane_id == pane_id {
            Some(receipt.outcome)
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &mut self,
        owner: Owner,
        pane_id: impl Into<String>,
        request_id: i64,
        text: impl Into<String>,
        lease: Lease,
        identity: PendingIdentity,
        held: bool,
        agent_only: bool,
        fault: Option<Fault>,
    ) -> Result<PendingRecord<Owner, Lease>, PendingInputError> {
        let pane_id = pane_id.into();
        let text = text.into();

        if let Some(previous) = self.records.values().find(|entry| {
            entry.record.owner == owner && entry.record.message.request_id == request_id
        }) {
            if previous.record.pane_id != pane_id || previous.record.message.text != text {
                return Err(PendingInputError::new(
                    "invalid_submit_id",
                    "This submit id already belongs to another message",
                ));
            }
            return Ok(previous.record.clone());
        }

        if js_trim_is_empty(&text) || text.encode_utf16().count() > MAX_PENDING_CHARS {
            return Err(PendingInputError::new(
                "invalid_submit_text",
                "A pending message must contain text and be at most 20000 characters",
            ));
        }

        let per_pane = (self.per_pane)(&owner);
        let own = self
            .records
            .values()
            .filter(|entry| {
                entry.record.owner == owner && (!per_pane || entry.record.pane_id == pane_id)
            })
            .count();
        let cap = if per_pane {
            MAX_PENDING_PER_PANE
        } else {
            MAX_PENDING_PER_OWNER
        };
        if self.records.len() >= MAX_PENDING_TOTAL || own >= cap {
            return Err(PendingInputError::new(
                "pending_limit",
                "The pending-message list is full; send or discard a message first",
            ));
        }

        let elapsed = self.elapsed_ms();
        let mut to_evict = Vec::new();
        let mut remaining_total = self.records.len() + self.removed.len();
        for (id, receipt) in &self.removed {
            if remaining_total < MAX_PENDING_DISPOSITIONS {
                break;
            }
            if elapsed - receipt.at >= CLOSED_RETENTION_MS {
                to_evict.push(id.clone());
                remaining_total -= 1;
            }
        }
        for id in to_evict {
            self.removed.shift_remove(&id);
        }

        if self.records.len() + self.removed.len() >= MAX_PENDING_DISPOSITIONS {
            return Err(PendingInputError::new(
                "pending_limit",
                "Too many recent pending-message outcomes are retained; try again later",
            ));
        }

        if self
            .records
            .values()
            .any(|entry| entry.record.pane_id == pane_id && Self::blocks_queue(entry))
        {
            return Err(PendingInputError::new(
                "pending_uncertain",
                "Check the terminal before sending more pending messages",
            ));
        }

        let fault = if self.closed.contains_key(&owner) {
            fault.or_else(|| {
                Some(Fault::new(
                    "input_not_ready",
                    "The sending connection closed; review the saved message before sending it",
                ))
            })
        } else {
            fault
        };

        let id = self.alloc_id();
        let seq = self.alloc_record_seq();
        let created_at = format_iso_utc_ms(self.now_ms());
        let state = if held || fault.is_some() {
            PendingState::Held
        } else {
            PendingState::Queued
        };
        let record = PendingRecord {
            owner: owner.clone(),
            pane_id: pane_id.clone(),
            lease,
            identity,
            in_flight: false,
            message: PendingMessage {
                id: id.clone(),
                request_id,
                text,
                state,
                created_at,
                sending_at: None,
                error: fault,
                waiting: None,
                agent_only: if agent_only { Some(true) } else { None },
            },
            seq,
        };
        self.records.insert(
            id,
            RecordEntry {
                record: record.clone(),
                moved_in_flight: false,
                review_only: false,
            },
        );
        self.publish(&owner, &pane_id, None);
        Ok(record)
    }

    pub fn get(
        &self,
        owner: &Owner,
        pane_id: &str,
        id: &str,
    ) -> Option<&PendingRecord<Owner, Lease>> {
        let entry = self.records.get(id)?;
        if &entry.record.owner == owner && entry.record.pane_id == pane_id {
            Some(&entry.record)
        } else {
            None
        }
    }

    /// Reads the live record by ID (useful in Rust since returned `PendingRecord` copies are snapshots).
    pub fn record(&self, id: &str) -> Option<&PendingRecord<Owner, Lease>> {
        self.records.get(id).map(|entry| &entry.record)
    }

    pub fn retains(&self, owner: &Owner, id: &str) -> bool {
        self.records
            .get(id)
            .is_some_and(|entry| &entry.record.owner == owner)
    }

    pub fn agent_only(&self, pane_id: &str, id: &str) -> bool {
        self.records.get(id).is_some_and(|entry| {
            entry.record.pane_id == pane_id && entry.record.message.agent_only == Some(true)
        })
    }

    pub fn holds(&self, pane_id: &str) -> bool {
        self.records
            .values()
            .any(|entry| entry.record.pane_id == pane_id)
    }

    pub fn next(&self, pane_id: &str) -> Option<&PendingRecord<Owner, Lease>> {
        let ready = self
            .statuses
            .get(pane_id)
            .is_some_and(AgentStatus::is_ready);
        if !ready
            || self.gates.contains_key(pane_id)
            || self.turns.contains_key(pane_id)
            || self.records.values().any(|entry| {
                entry.record.pane_id == pane_id
                    && (entry.record.in_flight || Self::blocks_queue(entry))
            })
        {
            return None;
        }
        self.records
            .values()
            .find(|entry| {
                entry.record.pane_id == pane_id
                    && entry.record.message.state == PendingState::Queued
            })
            .map(|entry| &entry.record)
    }

    pub fn claim(&mut self, item: &PendingRecord<Owner, Lease>, automatic: bool) -> bool {
        if !self.matches_record(item) {
            return false;
        }
        let (pane_id, state, in_flight) = match self.records.get(&item.message.id) {
            Some(entry) => (
                entry.record.pane_id.clone(),
                entry.record.message.state,
                entry.record.in_flight,
            ),
            None => return false,
        };
        if in_flight
            || state == PendingState::Uncertain
            || self
                .records
                .values()
                .any(|other| other.record.pane_id == pane_id && other.record.in_flight)
        {
            return false;
        }
        if automatic {
            if self
                .next(&pane_id)
                .is_none_or(|next_rec| next_rec.seq != item.seq)
            {
                return false;
            }
        } else if !matches!(state, PendingState::Queued | PendingState::Held) {
            return false;
        }

        let sending_at = format_iso_utc_ms(self.now_ms());
        let owner = match self.records.get_mut(&item.message.id) {
            Some(entry) => {
                entry.record.message.state = PendingState::Sending;
                entry.record.message.error = None;
                entry.record.in_flight = true;
                entry.record.message.sending_at = Some(sending_at);
                entry.record.owner.clone()
            }
            None => return false,
        };

        if !self.gates.get(&pane_id).is_some_and(|g| g.committed) {
            let gate_id = self.alloc_gate_id();
            self.gates.insert(
                pane_id.clone(),
                TurnGate {
                    gate_id,
                    by: item.message.id.clone(),
                    committed: false,
                    saw_working: false,
                    completed: false,
                    deadline: None,
                    restart: None,
                    joined: None,
                    lenient: false,
                    since: None,
                },
            );
        }
        self.publish(&owner, &pane_id, None);
        true
    }

    pub fn committing(
        &mut self,
        item: &PendingRecord<Owner, Lease>,
        steering_working_turn: bool,
        restarting_working_turn: bool,
        read_mark: Option<u64>,
    ) {
        if !self.matches_record(item) {
            return;
        }
        let pane_id = match self.records.get(&item.message.id) {
            Some(entry) if entry.record.in_flight => entry.record.pane_id.clone(),
            _ => return,
        };

        let by = item.message.id.clone();
        let now = self.now_ms();
        let current_mark = self.mark(&pane_id);
        let earlier = self.gates.get(&pane_id).cloned();

        let joins_restart = steering_working_turn
            && earlier
                .as_ref()
                .is_some_and(|g| g.restart == Some(RestartPhase::Working))
            && read_mark == Some(current_mark);

        let restarting = earlier.filter(|g| {
            g.committed && !g.completed && g.by != by && g.restart.is_some() && !joins_restart
        });

        let gate_id = self.alloc_gate_id();
        let gate = if restarting_working_turn {
            TurnGate {
                gate_id,
                by,
                committed: true,
                saw_working: false,
                completed: false,
                deadline: Some(now + self.start_timeout_ms),
                restart: Some(RestartPhase::Interruption),
                joined: None,
                lenient: false,
                since: Some(now),
            }
        } else if let Some(mut r) = restarting {
            r.gate_id = gate_id;
            r.by = by;
            r.since = Some(now);
            r.deadline = Some(now + self.start_timeout_ms);
            if !steering_working_turn && r.restart == Some(RestartPhase::Interruption) {
                r.restart = Some(RestartPhase::Working);
            }
            r
        } else if steering_working_turn {
            TurnGate {
                gate_id,
                by,
                committed: true,
                saw_working: true,
                completed: false,
                deadline: None,
                restart: None,
                joined: Some(now + self.start_timeout_ms),
                lenient: false,
                since: Some(now),
            }
        } else {
            TurnGate {
                gate_id,
                by,
                committed: true,
                saw_working: false,
                completed: false,
                deadline: Some(now + self.start_timeout_ms),
                restart: None,
                joined: None,
                lenient: false,
                since: Some(now),
            }
        };

        self.gates.insert(pane_id, gate);
    }

    pub fn typed_at_once(&mut self, pane_id: &str, steering_working_turn: bool) {
        if self.gates.get(pane_id).is_some_and(|g| g.committed) {
            return;
        }
        let now = self.now_ms();
        let gate_id = self.alloc_gate_id();
        let gate = if steering_working_turn {
            TurnGate {
                gate_id,
                by: String::new(),
                committed: true,
                saw_working: true,
                completed: false,
                deadline: None,
                restart: None,
                joined: Some(now + self.start_timeout_ms),
                lenient: false,
                since: Some(now),
            }
        } else {
            TurnGate {
                gate_id,
                by: String::new(),
                committed: true,
                saw_working: false,
                completed: false,
                deadline: Some(now + self.start_timeout_ms),
                restart: None,
                joined: None,
                lenient: false,
                since: Some(now),
            }
        };
        self.gates.insert(pane_id.to_owned(), gate);
    }

    pub fn await_turn(&mut self, pane_id: &str) -> TurnWait {
        let gate_id = if let Some(existing) = self.gates.get(pane_id).filter(|g| g.committed) {
            existing.gate_id
        } else {
            let gid = self.alloc_gate_id();
            let saw_working = self.statuses.get(pane_id) == Some(&AgentStatus::Working);
            let now = self.now_ms();
            self.gates.insert(
                pane_id.to_owned(),
                TurnGate {
                    gate_id: gid,
                    by: String::new(),
                    committed: true,
                    saw_working,
                    completed: false,
                    deadline: None,
                    restart: None,
                    joined: None,
                    lenient: false,
                    since: Some(now),
                },
            );
            gid
        };
        let wait_id = self.alloc_turn_wait_id();
        self.turns
            .insert(pane_id.to_owned(), ActiveTurn { wait_id, gate_id });
        TurnWait(wait_id)
    }

    pub fn turn_over(&mut self, pane_id: &str, wait: TurnWait, told: bool) {
        let Some(turn) = self.turns.get(pane_id).copied() else {
            return;
        };
        if turn.wait_id != wait.0 {
            return;
        }
        self.turns.remove(pane_id);
        let matches_gate = self
            .gates
            .get(pane_id)
            .is_some_and(|g| g.gate_id == turn.gate_id);
        if !matches_gate {
            return;
        }
        if told {
            self.finished(pane_id);
        } else {
            let now = self.now_ms();
            if let Some(gate) = self.gates.get_mut(pane_id) {
                if !gate.saw_working {
                    gate.deadline = Some(now + self.start_timeout_ms);
                }
            }
        }
    }

    fn finished(&mut self, pane_id: &str) {
        if let Some(gate) = self.gates.get_mut(pane_id) {
            gate.completed = true;
        }
        if !self
            .records
            .values()
            .any(|entry| entry.record.pane_id == pane_id && entry.record.in_flight)
        {
            self.gates.shift_remove(pane_id);
        }
    }

    pub fn settle(
        &mut self,
        item: &PendingRecord<Owner, Lease>,
        fault: Option<Fault>,
        uncertain: UncertainMode,
        mut retry_when_ready: bool,
        turn: Option<TurnReceipt>,
    ) {
        if !self.matches_record(item) {
            return;
        }
        let (owner, pane_id, moved) = match self.records.get_mut(&item.message.id) {
            Some(entry) if entry.record.in_flight => {
                entry.record.in_flight = false;
                let moved = entry.moved_in_flight;
                entry.moved_in_flight = false;
                (
                    entry.record.owner.clone(),
                    entry.record.pane_id.clone(),
                    moved,
                )
            }
            _ => return,
        };

        if moved {
            retry_when_ready = false;
        }

        let Some(fault) = fault else {
            self.finish_by_id(&item.message.id, RemovalOutcome::Sent, turn);
            let remove_gate = self.gates.get(&pane_id).is_some_and(|gate| {
                gate.completed || (gate.by == item.message.id && !gate.committed)
            });
            if remove_gate {
                self.gates.shift_remove(&pane_id);
            }
            return;
        };

        let is_uncertain = uncertain != UncertainMode::None;
        if let Some(entry) = self.records.get_mut(&item.message.id) {
            entry.record.message.state = if is_uncertain {
                PendingState::Uncertain
            } else if retry_when_ready {
                PendingState::Queued
            } else {
                PendingState::Held
            };
            if !is_uncertain {
                entry.record.message.sending_at = None;
            }
            if retry_when_ready && !is_uncertain {
                entry.record.message.error = None;
            } else {
                entry.record.message.error = Some(fault.clone());
            }
            if uncertain == UncertainMode::PreserveTurn && !moved {
                entry.review_only = true;
            }
        }

        if uncertain == UncertainMode::PreserveTurn && !moved {
            if self.gates.get(&pane_id).is_some_and(|gate| gate.completed) {
                self.gates.shift_remove(&pane_id);
            }
        } else {
            let remove_gate = self.gates.get(&pane_id).is_some_and(|gate| {
                (gate.by == item.message.id && (!is_uncertain || !gate.committed)) || gate.completed
            });
            if remove_gate {
                self.gates.shift_remove(&pane_id);
            }
            if is_uncertain {
                let pane_fault = if fault.code == "pasted_not_sent" {
                    behind_paste_fault()
                } else {
                    fault
                };
                self.hold_pane(&pane_id, pane_fault);
            }
        }
        self.publish(&owner, &pane_id, None);
    }

    pub fn confirm_recorded(
        &mut self,
        item: &PendingRecord<Owner, Lease>,
        remember: impl FnOnce() -> bool,
    ) -> bool {
        if !self.matches_record(item) {
            return false;
        }
        let eligible = self.records.get(&item.message.id).is_some_and(|entry| {
            !entry.record.in_flight && entry.record.message.state == PendingState::Uncertain
        });
        if !eligible || !remember() {
            return false;
        }
        self.finish_by_id(&item.message.id, RemovalOutcome::Consumed, None);
        true
    }

    pub fn discard(&mut self, item: &PendingRecord<Owner, Lease>, withdrawal_only: bool) -> bool {
        if !self.matches_record(item) {
            return false;
        }
        let state = match self.records.get(&item.message.id) {
            Some(entry) if !entry.record.in_flight => entry.record.message.state,
            _ => return false,
        };
        if withdrawal_only && !matches!(state, PendingState::Queued | PendingState::Held) {
            return false;
        }
        if self
            .resends
            .values()
            .any(|entry| entry.id == item.message.id && entry.settled_at.is_none())
        {
            return false;
        }
        let outcome = if state == PendingState::Uncertain {
            RemovalOutcome::Dismissed
        } else {
            RemovalOutcome::Discarded
        };
        self.finish_by_id(&item.message.id, outcome, None);
        true
    }

    pub fn mark(&self, pane_id: &str) -> u64 {
        self.events.get(pane_id).copied().unwrap_or(0)
    }

    pub fn current(&self, pane_id: &str) -> Option<&AgentStatus> {
        self.statuses.get(pane_id)
    }

    pub fn status(&mut self, pane_id: &str, status: AgentStatus) {
        let next_mark = self.mark(pane_id) + 1;
        let now = self.now_ms();
        self.events.insert(pane_id.to_owned(), next_mark);
        self.read_at.insert(pane_id.to_owned(), now);
        self.read_by.insert(pane_id.to_owned(), ReadSource::Event);
        self.apply(pane_id, status, now);
    }

    pub fn baseline(&mut self, pane_id: &str, status: AgentStatus, asked_at: i64) {
        let since = self.gates.get(pane_id).and_then(|g| g.since);
        let fresh = match self.read_at.get(pane_id).copied() {
            None => true,
            Some(read) => {
                asked_at > read
                    || (asked_at == read && self.read_by.get(pane_id) != Some(&ReadSource::Read))
            }
        };
        if !fresh {
            return;
        }
        if since.is_none_or(|s| asked_at > s) {
            self.read_status(pane_id, status, asked_at);
        } else {
            self.statuses.insert(pane_id.to_owned(), status);
        }
        self.read_at.insert(pane_id.to_owned(), asked_at);
        self.read_by
            .insert(pane_id.to_owned(), ReadSource::Snapshot);
        let next_mark = self.mark(pane_id) + 1;
        self.events.insert(pane_id.to_owned(), next_mark);
    }

    pub fn observe(&mut self, pane_id: &str, status: AgentStatus, mark: u64) {
        if self.mark(pane_id) != mark {
            return;
        }
        self.read_by.insert(pane_id.to_owned(), ReadSource::Read);
        let now = self.now_ms();
        self.read_status(pane_id, status, now);
    }

    fn read_status(&mut self, pane_id: &str, status: AgentStatus, at: i64) {
        self.read_at.insert(pane_id.to_owned(), at);
        self.apply(pane_id, status, at);
    }

    pub fn waiting(&self, pane_id: &str) -> bool {
        self.gates.get(pane_id).is_some_and(|g| g.committed)
            || self.turns.contains_key(pane_id)
            || self.records.values().any(|entry| {
                entry.record.pane_id == pane_id
                    && (entry.record.in_flight
                        || entry.record.message.state == PendingState::Queued
                        || Self::blocks_queue(entry))
            })
    }

    pub fn forget(&mut self, pane_id: &str) {
        self.statuses.remove(pane_id);
        self.events.remove(pane_id);
        self.gates.shift_remove(pane_id);
        self.turns.remove(pane_id);
        self.waits.remove(pane_id);
        self.read_at.remove(pane_id);
        self.read_by.remove(pane_id);
    }

    fn apply(&mut self, pane_id: &str, status: AgentStatus, at: i64) {
        let is_working = status == AgentStatus::Working;
        let is_unknown = status == AgentStatus::Unknown;
        let is_ready = status.is_ready();
        self.statuses.insert(pane_id.to_owned(), status);

        let now = self.now_ms();
        let start_timeout_ms = self.start_timeout_ms;
        let mut should_finish = false;

        if let Some(gate) = self.gates.get_mut(pane_id) {
            if !gate.committed {
                return;
            }
            if gate.restart == Some(RestartPhase::Interruption) {
                if is_ready {
                    gate.restart = Some(RestartPhase::Working);
                }
                return;
            }
            if gate.restart == Some(RestartPhase::Working) {
                if !is_working {
                    return;
                }
                gate.restart = None;
            }
            if is_working {
                gate.saw_working = true;
                gate.deadline = None;
                gate.lenient = false;
            } else if is_unknown && gate.saw_working && gate.deadline.is_none() {
                gate.deadline = Some(now + start_timeout_ms);
            }
            if is_ready && gate.saw_working {
                if gate.joined.is_some_and(|joined| at < joined) {
                    gate.joined = None;
                    gate.saw_working = false;
                    gate.deadline = Some(now + start_timeout_ms);
                    gate.lenient = true;
                    return;
                }
                should_finish = true;
            }
        }

        if should_finish {
            self.finished(pane_id);
        }
    }

    pub fn hold(&mut self, owner: &Owner, pane_id: Option<&str>, fault: Option<Fault>) {
        let fault = fault.unwrap_or_else(default_lease_lost_fault);
        let mut panes = IndexSet::new();
        for entry in self.records.values_mut() {
            if &entry.record.owner != owner
                || pane_id.is_some_and(|pid| entry.record.pane_id != pid)
            {
                continue;
            }
            if entry.record.message.state == PendingState::Queued || entry.record.in_flight {
                entry.record.message.state = if entry.record.in_flight {
                    PendingState::Uncertain
                } else {
                    PendingState::Held
                };
                entry.record.message.error = Some(fault.clone());
                panes.insert(entry.record.pane_id.clone());
            }
        }
        for pane in panes {
            self.publish(owner, &pane, None);
        }
    }

    pub fn hold_item(&mut self, item: &PendingRecord<Owner, Lease>, fault: Fault) {
        if !self.matches_record(item) {
            return;
        }
        let (owner, pane_id) = match self.records.get_mut(&item.message.id) {
            Some(entry)
                if !entry.record.in_flight
                    && entry.record.message.state == PendingState::Queued =>
            {
                entry.record.message.state = PendingState::Held;
                entry.record.message.error = Some(fault);
                (entry.record.owner.clone(), entry.record.pane_id.clone())
            }
            _ => return,
        };
        self.publish(&owner, &pane_id, None);
    }

    pub fn rehold(&mut self, item: &PendingRecord<Owner, Lease>, fault: Fault) {
        if !self.matches_record(item) {
            return;
        }
        let (owner, pane_id) = match self.records.get_mut(&item.message.id) {
            Some(entry)
                if !entry.record.in_flight
                    && entry.record.message.state == PendingState::Held
                    && entry
                        .record
                        .message
                        .error
                        .as_ref()
                        .is_none_or(|e| e.code != fault.code) =>
            {
                entry.record.message.error = Some(fault);
                (entry.record.owner.clone(), entry.record.pane_id.clone())
            }
            _ => return,
        };
        self.publish(&owner, &pane_id, None);
    }

    pub fn hold_pane(&mut self, pane_id: &str, fault: Fault) {
        let owners: IndexSet<Owner> = self
            .records
            .values()
            .filter(|entry| entry.record.pane_id == pane_id)
            .map(|entry| entry.record.owner.clone())
            .collect();
        for owner in owners {
            self.hold(&owner, Some(pane_id), Some(fault.clone()));
        }
    }

    pub fn move_pane(&mut self, from: &str, to: &str, fault: Fault) {
        if from == to {
            return;
        }
        self.hold_pane(from, fault);
        let mut owners = IndexSet::new();
        for entry in self.records.values_mut() {
            if entry.record.pane_id == from {
                entry.record.pane_id = to.to_owned();
                owners.insert(entry.record.owner.clone());
                if entry.record.in_flight {
                    entry.moved_in_flight = true;
                }
            }
        }
        for receipt in self.removed.values_mut() {
            if receipt.pane_id == from {
                receipt.pane_id = to.to_owned();
            }
        }
        let moving_keys: Vec<ResendKey> = self
            .resends
            .iter()
            .filter_map(|(key, entry)| {
                if entry.pane_id == from {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        for key in moving_keys {
            if let Some(mut entry) = self.resends.shift_remove(&key) {
                entry.pane_id = to.to_owned();
                let new_key = ResendKey {
                    pane_id: to.to_owned(),
                    id: key.id,
                    generation: key.generation,
                };
                if let Some(overwritten) = self.resends.insert(new_key, entry) {
                    self.detached_resends.insert(
                        overwritten.seq,
                        DetachedResend {
                            id: overwritten.id,
                            pane_id: overwritten.pane_id,
                            settled_at: overwritten.settled_at,
                            state: overwritten.state,
                        },
                    );
                }
            }
        }
        self.forget(from);
        for owner in owners {
            self.publish(&owner, from, None);
            self.publish(&owner, to, None);
        }
    }

    pub fn close(&mut self, owner: Owner) {
        let held: IndexSet<String> = self
            .records
            .values()
            .filter(|entry| {
                entry.record.owner == owner
                    && entry.record.message.state == PendingState::Held
                    && !entry.record.in_flight
            })
            .map(|entry| entry.record.pane_id.clone())
            .collect();
        self.hold(&owner, None, None);
        for pane in held {
            self.publish(&owner, &pane, None);
        }
        let at = self.elapsed_ms();
        self.closed.insert(owner, at);
    }

    pub fn expire(&mut self) -> Vec<String> {
        self.expire_resends();
        let mut released = Vec::new();
        let now = self.now_ms();

        let expired_gates: Vec<(String, bool)> = self
            .gates
            .iter()
            .filter_map(|(pane_id, gate)| {
                let deadline = gate.deadline?;
                if now >= deadline
                    && !self.turns.contains_key(pane_id)
                    && !self
                        .records
                        .values()
                        .any(|entry| entry.record.pane_id == *pane_id && entry.record.in_flight)
                {
                    Some((pane_id.clone(), gate.lenient))
                } else {
                    None
                }
            })
            .collect();

        for (pane_id, lenient) in expired_gates {
            let reviewing = self.records.values().any(|entry| {
                entry.record.pane_id == pane_id
                    && entry.review_only
                    && entry.record.message.state == PendingState::Uncertain
            });
            if lenient && !reviewing {
                released.push(pane_id.clone());
            } else {
                self.hold_pane(
                    &pane_id,
                    Fault::new(
                        "pending_turn_unconfirmed",
                        "The next turn did not start in time; review and send the remaining messages explicitly",
                    ),
                );
            }
            self.gates.shift_remove(&pane_id);
        }

        let elapsed = self.elapsed_ms();
        let expired_owners: Vec<Owner> = self
            .closed
            .iter()
            .filter_map(|(owner, &closed_at)| {
                if elapsed - closed_at >= CLOSED_RETENTION_MS {
                    Some(owner.clone())
                } else {
                    None
                }
            })
            .collect();

        for owner in expired_owners {
            let owner_records: Vec<(String, PendingState)> = self
                .records
                .iter()
                .filter_map(|(id, entry)| {
                    if entry.record.owner == owner && !entry.record.in_flight {
                        Some((id.clone(), entry.record.message.state))
                    } else {
                        None
                    }
                })
                .collect();
            for (id, state) in owner_records {
                if state == PendingState::Uncertain {
                    self.finish_by_id(&id, RemovalOutcome::Dismissed, None);
                } else {
                    self.records.shift_remove(&id);
                }
            }
            if !self
                .records
                .values()
                .any(|entry| entry.record.owner == owner)
            {
                self.closed.shift_remove(&owner);
            }
        }

        released
    }
}
