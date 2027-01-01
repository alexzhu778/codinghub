//! Complete `PendingController` facade (`createPendingDelivery` in `server/core/pending.ts`).
//!
//! Coordinates `PendingInputs`, [`LeaseTable`], [`PiReceiptTracker`], [`CodexDeliveryTracker`],
//! [`ReceiptLedger`], [`FirstMessageTracker`], [`WaitTracker`], `PendingRequestBook`, and
//! `dispatch_pending_text` into a single cohesive state machine.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::rc::Rc;

use ovis_core_composer_input::{
    ClientId, ComposerPane, InputDraftError, PaneReadFormat, PaneReadSource, SightingId,
    pending_identity,
    pending_text, submit_framing,
};
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
use ovis_launch_process_utils::codex_consumed::ConsumedReplay;
use ovis_pane_state::types::AgentStatus as PaneAgentStatus;
use ovis_pending_queue::{
    ATTACH_HELD_MESSAGE, AgentStatus, CodexDataSendResult, CodexDeliveryTracker, CodexSteerOutcome,
    CodexSteerTarget, DEFAULT_PENDING_LIMIT, DispatchCallbacks, DispatchRequest, DraftRefusal,
    EntryState, FIRST_MESSAGE_OWNER, FapTurnInfo, Fault, OpenCodeSkillPlan,
    OpenCodeSkillTypeResult, PANE_GONE, PI_RESUME_LIMIT, PI_RESUME_MS, PendingAcpChild,
    PendingContextOptions, PendingIdentity, PendingInputs, PendingItem, PendingLease,
    PendingMessage, PendingOwner, PendingQueueConfig, PendingQueueError, PendingQueueHost,
    PendingRequestBook, PendingState, PendingWaiting, PiFailReason, PiReceiptTracker,
    PiRemovalNotice, PiTranscriptLookup, RemovalOutcome, Removed, SubmitReply, TurnReceipt,
    TurnWait, UncertainMode, agent_not_ready_fault, agent_runs, current_identity,
    dispatch_pending_text, first_message_unattended_fault, is_first_message_retry_code,
    launch_gone, launch_gone_fault, learn_identity, pending_context, pin_pi_session,
    runs_agent_program, submit_not_typed, target_changed, target_changed_fault, to_pending_status,
    typed_while_waiting_fault,
};
use ovis_pi_codex_readers::pi_delivery::PiDeliveryAnchor;
use ovis_prompt_detect::{pi_lists_template, pi_runs_command, shown_input_box};
use pending_input::time::format_iso_utc_ms;

use crate::first_message::{BindOutcome, FirstMessageAskId, FirstMessageTracker};
use crate::frames::{
    DeliveryMode, PendingActionFrame, PendingActionKind, PendingRemovalFrame, PendingServerFrame,
    SubmitFrame, SubmitValidationError, request_fingerprint, sha256_hex,
    validate_pending_action_frame, validate_submit_frame,
};
use crate::host::{
    ImmediateSubmitRequest, ImmediateSubmitResult, LeaseTable, PendingLeasesHost, SightingSnapshot,
};
use crate::receipts::{
    CommandPendingSummary, CommandReceipt, CompletedEntry, CompletedOutcome, ReceiptLedger,
    ResumePart, parse_iso_utc_ms, resume_key,
};
use crate::waits::{OmpWaitEntry, WaitTracker};

/// Maximum number of consumed Agy turn IDs remembered per pane (prevents unbounded growth).
const AGY_CONSUMED_TURNS_MAX: usize = 256;

/// Buffered update emitted by `PendingInputs::on_change` and flushed to the host.
#[derive(Debug, Clone)]
struct PendingUpdate {
    owner: PendingOwner,
    pane_id: String,
    messages: Vec<PendingMessage>,
    removed: Option<Vec<Removed>>,
}

/// First-message requester argument for [`PendingController::queue_first_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstMessageRequester<'a> {
    /// No requester connection (message is held from the start).
    None,
    /// Lookup by `connectionId` at enqueue time.
    ConnectionId(&'a str),
    /// Existing handle created earlier by [`PendingController::ask_first_message`].
    Ask(FirstMessageAskId),
}

/// Complete pending-message delivery controller (`createPendingDelivery` in `server/core/pending.ts`).
pub struct PendingController {
    pub config: PendingQueueConfig,
    pub pending: PendingInputs<PendingOwner, Option<PendingLease>>,
    pub leases: LeaseTable,
    pub pi_tracker: PiReceiptTracker,
    pub codex_tracker: CodexDeliveryTracker,
    pub receipts: ReceiptLedger,
    pub first_messages: FirstMessageTracker,
    pub waits: WaitTracker,
    pub request_books: HashMap<ClientId, PendingRequestBook<SubmitReply>>,
    pub draft_confirmations: HashMap<ClientId, HashMap<String, DraftRefusal>>,
    pub withdrawn: HashSet<String>,
    pub codex_turn_waits: HashMap<(String, u64), TurnWait>,
    agy_consumed_turns: HashMap<String, VecDeque<String>>,
    pending_drains: HashSet<String>,
    drain_again: HashSet<String>,
    clock_now: Rc<Cell<i64>>,
    clock_elapsed: Rc<Cell<i64>>,
    updates: Rc<RefCell<Vec<PendingUpdate>>>,
}

impl Default for PendingController {
    fn default() -> Self {
        Self::new(PendingQueueConfig::default())
    }
}

impl PendingController {
    /// Creates a new [`PendingController`] with the given [`PendingQueueConfig`].
    #[must_use]
    pub fn new(config: PendingQueueConfig) -> Self {
        let clock_now = Rc::new(Cell::new(0_i64));
        let clock_elapsed = Rc::new(Cell::new(0_i64));
        let updates: Rc<RefCell<Vec<PendingUpdate>>> = Rc::new(RefCell::new(Vec::new()));

        let updates_cb = Rc::clone(&updates);
        let now_cb = Rc::clone(&clock_now);
        let elapsed_cb = Rc::clone(&clock_elapsed);
        let pi_limit = config.pi_receipt_limit;
        let start_timeout = config.pending_start_timeout_ms;

        let pending = PendingInputs::new(
            move |owner: &PendingOwner,
                  pane_id: &str,
                  messages: Vec<PendingMessage>,
                  removed: Option<Vec<Removed>>| {
                updates_cb.borrow_mut().push(PendingUpdate {
                    owner: *owner,
                    pane_id: pane_id.to_owned(),
                    messages,
                    removed,
                });
            },
            move || now_cb.get(),
        )
        .with_start_timeout_ms(start_timeout)
        .with_per_pane(|owner| !owner.is_client())
        .with_elapsed(move || elapsed_cb.get());

        Self {
            config,
            pending,
            leases: LeaseTable::new(),
            pi_tracker: PiReceiptTracker::new(pi_limit),
            codex_tracker: CodexDeliveryTracker::new(),
            receipts: ReceiptLedger::new(),
            first_messages: FirstMessageTracker::new(),
            waits: WaitTracker::new(),
            request_books: HashMap::new(),
            draft_confirmations: HashMap::new(),
            withdrawn: HashSet::new(),
            codex_turn_waits: HashMap::new(),
            agy_consumed_turns: HashMap::new(),
            pending_drains: HashSet::new(),
            drain_again: HashSet::new(),
            clock_now,
            clock_elapsed,
            updates,
        }
    }

    /// Synchronizes the internal `PendingInputs` wall-clock and monotonic-clock cells with `host`.
    pub fn sync_clock<H: PendingLeasesHost>(&self, host: &H) {
        self.clock_now
            .set(i64::try_from(host.now_ms()).unwrap_or(i64::MAX));
        self.clock_elapsed
            .set(i64::try_from(host.elapsed_ms()).unwrap_or(i64::MAX));
    }

    /// Flushes all buffered `PendingInputs` change notifications to connected clients and updates
    /// the receipt ledger.
    pub fn flush_updates<H: PendingLeasesHost>(&mut self, host: &mut H) {
        loop {
            let batch: Vec<PendingUpdate> = {
                let mut guard = self.updates.borrow_mut();
                if guard.is_empty() {
                    break;
                }
                guard.drain(..).collect()
            };
            for upd in batch {
                let removed_frames = upd.removed.as_ref().map(|list| {
                    list.iter()
                        .map(|r| PendingRemovalFrame {
                            id: r.id.clone(),
                            outcome: r.outcome,
                            resumed: None,
                        })
                        .collect::<Vec<_>>()
                });
                match upd.owner {
                    PendingOwner::Client(client_id) => {
                        host.send_frame(
                            client_id,
                            PendingServerFrame::PendingMessages {
                                pane_id: upd.pane_id.clone(),
                                messages: upd.messages.clone(),
                                removed: removed_frames,
                                held: None,
                                held_ms: None,
                                held_until: None,
                                server_time: None,
                            },
                        );
                        self.receipts.keep_receipts(
                            host,
                            &mut self.pi_tracker,
                            client_id,
                            &upd.pane_id,
                            &upd.messages,
                            upd.removed.as_deref(),
                        );
                    }
                    PendingOwner::FirstMessage => {
                        if let Some(ref removed) = upd.removed {
                            self.receipts.record_first_receipts(&upd.pane_id, removed);
                        }
                        let clients = host.all_clients();
                        for client_id in clients {
                            if host.is_client_attached(client_id, &upd.pane_id)
                                && !host.is_observe_mode(client_id)
                            {
                                host.send_frame(
                                    client_id,
                                    PendingServerFrame::PendingMessages {
                                        pane_id: upd.pane_id.clone(),
                                        messages: upd.messages.clone(),
                                        removed: removed_frames.clone(),
                                        held: None,
                                        held_ms: None,
                                        held_until: None,
                                        server_time: None,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn fault_from_error<H: PendingLeasesHost>(host: &H, err: &PendingQueueError) -> Fault {
        let mapper = |herdr_err: &HerdrError| host.map_herdr_failure(herdr_err);
        if let PendingQueueError::Herdr(he) = err
            && let Some(view) = mapper(he)
        {
            return Fault::new(view.code, view.message);
        }
        err.to_fault(None)
    }

    /// Acquires and validates a pending lease for `(owner, pane_id)` (`pendingLease`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] when not attached or authorization fails.
    pub fn pending_lease<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
    ) -> Result<PendingLease, PendingQueueError> {
        self.sync_clock(host);
        self.leases.acquire(host, owner, pane_id)
    }

    /// Validates a previously acquired [`PendingLease`] (`authorizePending`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] when authority, connection, or sighting facts fail.
    pub fn authorize_pending<H: PendingLeasesHost>(
        &self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
        lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        self.leases.authorize(host, owner, pane_id, lease)
    }

    /// Records a Codex app-server turn wait for `pane_id` (`behindCodexTurn`).
    pub fn behind_codex_turn(&mut self, pane_id: &str, turn_token: u64) {
        let wait = self.pending.await_turn(pane_id);
        self.codex_turn_waits
            .insert((pane_id.to_owned(), turn_token), wait);
    }

    /// Completes a previously registered Codex app-server turn wait and drains the pane.
    pub fn on_codex_turn_over<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        turn_token: u64,
        told: bool,
    ) {
        self.sync_clock(host);
        if let Some(wait) = self
            .codex_turn_waits
            .remove(&(pane_id.to_owned(), turn_token))
        {
            self.pending.turn_over(pane_id, wait, told);
            self.flush_updates(host);
            self.drain_pending(host, pane_id);
        }
    }

    /// Publishes Pi typed receipts to attached non-observe owners (`publishPi`).
    pub fn publish_pi<H: PendingLeasesHost>(
        &self,
        host: &mut H,
        pane_id: &str,
        removed: Option<&[PiRemovalNotice]>,
    ) {
        let mut owners: HashSet<ClientId> = self
            .pi_tracker
            .typed
            .get(pane_id)
            .map(|items| items.iter().map(|i| i.owner).collect())
            .unwrap_or_default();
        if let Some(rem) = removed {
            for r in rem {
                owners.insert(r.owner);
            }
        }
        let mut sorted_owners: Vec<ClientId> = owners.into_iter().collect();
        sorted_owners.sort_unstable();
        for owner in sorted_owners {
            if !host.has_client(owner)
                || !host.is_client_attached(owner, pane_id)
                || host.is_observe_mode(owner)
            {
                continue;
            }
            let own_removed: Vec<PendingRemovalFrame> = removed
                .map(|rem| {
                    rem.iter()
                        .filter(|r| r.owner == owner)
                        .map(|r| PendingRemovalFrame {
                            id: r.id.clone(),
                            outcome: r.outcome,
                            resumed: None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            host.send_frame(
                owner,
                PendingServerFrame::PendingMessages {
                    pane_id: pane_id.to_owned(),
                    messages: self.pi_tracker.messages(pane_id, owner),
                    removed: if own_removed.is_empty() {
                        None
                    } else {
                        Some(own_removed)
                    },
                    held: None,
                    held_ms: None,
                    held_until: None,
                    server_time: None,
                },
            );
        }
    }

    /// Reconciles pending Pi typed receipts against Pi's JSONL transcript (`reconcilePiDeliveries`).
    pub fn reconcile_pi_deliveries<H: PendingLeasesHost>(&mut self, host: &mut H, pane_id: &str) {
        self.sync_clock(host);
        self.receipts.prune(host, &mut self.pi_tracker);
        if !self.pi_tracker.has_pending(pane_id) {
            return;
        }
        let mut adapter = ControllerHost::new(
            host,
            &self.leases,
            &mut self.codex_turn_waits,
            &self.clock_now,
            &self.clock_elapsed,
        );
        let before_pending = self
            .pi_tracker
            .typed
            .get(pane_id)
            .map(|v| {
                v.iter()
                    .filter(|i| {
                        i.message
                            .error
                            .as_ref()
                            .is_some_and(|e| e.code == "pi_transcript_pending")
                    })
                    .count()
            })
            .unwrap_or(0);
        let removed = self.pi_tracker.reconcile(&mut adapter, pane_id);
        let _ = adapter;
        let after_pending = self
            .pi_tracker
            .typed
            .get(pane_id)
            .map(|v| {
                v.iter()
                    .filter(|i| {
                        i.message
                            .error
                            .as_ref()
                            .is_some_and(|e| e.code == "pi_transcript_pending")
                    })
                    .count()
            })
            .unwrap_or(0);
        self.receipts.prune(host, &mut self.pi_tracker);
        if !removed.is_empty() {
            self.publish_pi(host, pane_id, Some(&removed));
        } else if after_pending != before_pending {
            self.publish_pi(host, pane_id, None);
        }
    }

    /// Reconciles uncertain Codex deliveries against Codex's rollout (`reconcileCodexDeliveries`).
    pub fn reconcile_codex_deliveries<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
    ) {
        self.sync_clock(host);
        let state_dir = self.config.state_dir.clone();
        let mut adapter = ControllerHost::new(
            host,
            &self.leases,
            &mut self.codex_turn_waits,
            &self.clock_now,
            &self.clock_elapsed,
        );
        let confirmed = self.codex_tracker.reconcile(
            &mut adapter,
            pane_id,
            state_dir.as_deref().map(Path::new),
        );
        let _ = adapter;
        for entry in confirmed {
            if let Some(ref item_id) = entry.item_id
                && let Some(rec) = self.pending.record(item_id).cloned()
            {
                let _ = self.pending.confirm_recorded(&rec, || true);
            }
        }
        self.flush_updates(host);
    }

    /// Reconciles uncertain Agy send-now deliveries against Agy's transcript user turns.
    ///
    /// When a `Send now` on a working Agy did not show a queued row, the row settles as
    /// `Uncertain` with `agy_send_now_queued`. Once a matching real user turn appears in Agy's
    /// transcript at/after the sending timestamp (with a 5s grace window), the stale bubble is
    /// consumed and removed so the frontend stops showing it.
    pub fn reconcile_agy_deliveries(
        &mut self,
        pane_id: &str,
        user_messages: &[(String, String, Option<u64>)],
        host: &mut dyn PendingLeasesHost,
    ) -> usize {
        let mut host = DynHost { inner: host };
        self.sync_clock(&host);

        let normalized_users: Vec<(String, String, Option<u64>)> = user_messages
            .iter()
            .filter_map(|(turn_id, text, ts_ms)| {
                let turn_id = turn_id.trim();
                if turn_id.is_empty() {
                    return None;
                }
                Some((
                    turn_id.to_owned(),
                    normalize_agy_message_text(text),
                    *ts_ms,
                ))
            })
            .collect();
        if normalized_users.is_empty() {
            return 0;
        }

        let mut owners: Vec<PendingOwner> = host
            .all_clients()
            .into_iter()
            .map(PendingOwner::Client)
            .collect();
        owners.push(FIRST_MESSAGE_OWNER);

        let mut candidates: Vec<PendingItem> = Vec::new();
        for owner in owners {
            for msg in self.pending.list(&owner, pane_id) {
                let Some(rec) = self.pending.get(&owner, pane_id, &msg.id) else {
                    continue;
                };
                if rec.pane_id != pane_id
                    || rec.in_flight
                    || rec.message.state != PendingState::Uncertain
                    || !rec
                        .message
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == "agy_send_now_queued")
                {
                    continue;
                }
                candidates.push(rec.clone());
            }
        }

        let mut ordered: Vec<(u64, String, PendingItem)> = Vec::new();
        for rec in candidates {
            let base = rec
                .message
                .sending_at
                .as_deref()
                .unwrap_or(&rec.message.created_at);
            let Some(base_ms) = parse_iso_utc_ms(base).and_then(|v| u64::try_from(v).ok()) else {
                continue;
            };
            ordered.push((base_ms, rec.message.id.clone(), rec));
        }
        ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let consumed = self.agy_consumed_turns.entry(pane_id.to_owned()).or_default();
        let mut confirmed = 0usize;
        for (base_ms, _id, rec) in ordered {
            let threshold = base_ms.saturating_sub(5_000);
            let text = normalize_agy_message_text(&rec.message.text);
            if text.is_empty() {
                continue;
            }
            let matched = normalized_users.iter().find(|(turn_id, user_text, ts_ms)| {
                *user_text == text
                    && ts_ms.is_some_and(|ts| ts >= threshold)
                    && !consumed.contains(turn_id)
            });
            let Some((turn_id, _, _)) = matched else {
                continue;
            };
            let turn_id = turn_id.clone();
            if self.pending.confirm_recorded(&rec, || true) {
                confirmed += 1;
                if !consumed.contains(&turn_id) {
                    consumed.push_back(turn_id);
                    while consumed.len() > AGY_CONSUMED_TURNS_MAX {
                        consumed.pop_front();
                    }
                }
            }
        }
        if confirmed > 0 {
            self.flush_updates(&mut host);
        }
        confirmed
    }

    /// Discards a settled (non-pending) Pi receipt owned by `owner` (`discardPiReceipt`).
    pub fn discard_pi_receipt<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
        id: &str,
    ) -> bool {
        if !self.pi_tracker.discard(owner, pane_id, id) {
            return false;
        }
        self.publish_pi(
            host,
            pane_id,
            Some(&[PiRemovalNotice {
                owner,
                id: id.to_owned(),
                outcome: RemovalOutcome::Discarded,
            }]),
        );
        true
    }

    /// Revokes authority for `owner` on `pane_id` (or all panes), holding its queued messages
    /// and any `first_message` requests it owns (`holdPending`).
    pub fn hold_pending<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        owner: ClientId,
        pane_id: Option<&str>,
    ) {
        self.sync_clock(host);
        self.leases.revoke_client(owner, pane_id);
        self.pending
            .hold(&PendingOwner::Client(owner), pane_id, None);
        self.flush_updates(host);
        self.hold_requested(host, owner, pane_id);
    }

    /// Holds all `first_message` items requested by `client` on `pane_id` (or all panes)
    /// (`holdRequested`).
    pub fn hold_requested<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        pane_id: Option<&str>,
    ) {
        let candidates = self.first_messages.on_hold_requested(client, pane_id);
        let mut panes_to_drain = Vec::new();
        for item_id in candidates {
            let Some(record) = self.pending.record(&item_id).cloned() else {
                self.first_messages.detach_requester(client, &item_id);
                continue;
            };
            if let Some(pid) = pane_id
                && record.pane_id != pid
            {
                continue;
            }
            self.first_messages.detach_requester(client, &item_id);
            self.pending
                .hold_item(&record, first_message_unattended_fault());
            self.flush_updates(host);
            panes_to_drain.push(record.pane_id);
        }
        for pid in panes_to_drain {
            self.drain_pending(host, &pid);
        }
    }

    /// Holds all pending messages on `pane_id`, fails active Pi receipts, invalidates Codex
    /// receipts, and cleans up `FIRST_MESSAGE_OWNER` / `endedPanes` when `fault.code == "pane_not_found"`
    /// (`holdPendingPane`).
    pub fn hold_pending_pane<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        fault: Fault,
    ) {
        self.sync_clock(host);
        self.first_messages.on_hold_pane(pane_id, &fault);
        self.leases.revoke_pane(pane_id);
        self.pending.hold_pane(pane_id, fault.clone());
        self.flush_updates(host);
        if self.pi_tracker.fail_all(pane_id, PiFailReason::Changed) {
            self.publish_pi(host, pane_id, None);
        }
        self.codex_tracker.invalidate(pane_id);
        if fault.code == PANE_GONE {
            let first_list = self.pending.list(&FIRST_MESSAGE_OWNER, pane_id);
            for msg in first_list {
                if let Some(item) = self
                    .pending
                    .get(&FIRST_MESSAGE_OWNER, pane_id, &msg.id)
                    .cloned()
                {
                    let _ = self.pending.discard(&item, false);
                }
            }
            self.flush_updates(host);
            self.waits.clear_pane_omp(pane_id);
            self.agy_consumed_turns.remove(pane_id);
            self.receipts.record_pane_ended(pane_id, host.now_ms());
        }
    }

    /// Moves all pending messages and receipts from `from` to `to` when herdr moves a pane
    /// (`movePendingPane`).
    pub fn move_pending_pane<H: PendingLeasesHost>(&mut self, host: &mut H, from: &str, to: &str) {
        if from == to {
            return;
        }
        self.sync_clock(host);
        let fault = Fault::new(
            "pane_moved",
            "The pane moved to another workspace; review this message and send it again",
        );
        self.hold_pending_pane(host, from, fault.clone());
        self.pending.move_pane(from, to, fault);
        self.flush_updates(host);
        self.waits.clear_pane_omp(from);
        if let Some(consumed) = self.agy_consumed_turns.remove(from) {
            let target = self.agy_consumed_turns.entry(to.to_owned()).or_default();
            for turn_id in consumed {
                if !target.contains(&turn_id) {
                    target.push_back(turn_id);
                }
            }
            while target.len() > AGY_CONSUMED_TURNS_MAX {
                target.pop_front();
            }
        }
        self.receipts.move_pane(from, to);
        if let Some(typed) = self.pi_tracker.typed.remove(from) {
            self.pi_tracker.consumed_entries.remove(from);
            self.pi_tracker
                .typed
                .entry(to.to_owned())
                .or_default()
                .extend(typed);
            self.publish_pi(host, to, None);
        } else {
            self.pi_tracker.consumed_entries.remove(from);
        }
    }

    /// Creates a `first_message` tracking handle before the workspace/tab creation completes
    /// (`askFirstMessage`).
    pub fn ask_first_message<H: PendingLeasesHost>(
        &mut self,
        host: &H,
        requester_connection_id: Option<&str>,
    ) -> FirstMessageAskId {
        let page = requester_connection_id.and_then(|req_id| {
            host.all_clients().into_iter().find(|&c| {
                host.is_present(c) && host.client_connection_id(c).as_deref() == Some(req_id)
            })
        });
        self.first_messages.ask(page)
    }

    /// Associates an `ask_id` with `pane_id` (`ask.at(paneId)`).
    pub fn ask_first_message_at(&mut self, ask_id: FirstMessageAskId, pane_id: &str) {
        self.first_messages.at(ask_id, pane_id);
    }

    /// Ends an `ask_id` without queuing (`ask.end()`).
    pub fn ask_first_message_end(&mut self, ask_id: FirstMessageAskId) {
        self.first_messages.end(ask_id);
    }

    /// Queues a create request's `first_message` (`queueFirstMessage`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if text validation fails, the pane ended (`pane_not_found`),
    /// or enqueue fails.
    pub fn queue_first_message<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        raw: &str,
        kind: &str,
        requester: FirstMessageRequester<'_>,
        launched_pid: Option<i64>,
    ) -> Result<PendingMessage, PendingQueueError> {
        self.sync_clock(host);
        let text = pending_text(raw)?;
        let ask_id = match requester {
            FirstMessageRequester::None => self.ask_first_message(host, None),
            FirstMessageRequester::ConnectionId(cid) => self.ask_first_message(host, Some(cid)),
            FirstMessageRequester::Ask(id) => id,
        };
        self.first_messages.at(ask_id, pane_id);

        let result = (|| -> Result<PendingMessage, PendingQueueError> {
            let page = self.first_messages.get_ask(ask_id).and_then(|a| a.page);
            if let Some(ref f) = self
                .first_messages
                .get_ask(ask_id)
                .and_then(|a| a.fault.clone())
                && f.code == PANE_GONE
            {
                return Err(PendingQueueError::from_fault(f.clone()));
            }

            let resolved = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                current_identity(&mut adapter, pane_id, launched_pid, Some(kind))?
            };

            let (process_pid, process_birth) = if let Some(lpid) = launched_pid {
                let birth = if resolved.identity.process_pid == Some(lpid) {
                    resolved.identity.process_birth
                } else {
                    host.process_started_at(lpid)
                };
                (Some(lpid), birth)
            } else if let Some(pid) = resolved.identity.process_pid
                && Some(pid) != resolved.shell_pid
                && resolved
                    .processes
                    .as_ref()
                    .and_then(|p| {
                        u64::try_from(pid).ok().and_then(|pid_u64| {
                            p.foreground_processes.iter().find(|e| e.pid == pid_u64)
                        })
                    })
                    .is_some_and(|e| runs_agent_program(e, Some(kind)))
            {
                (Some(pid), resolved.identity.process_birth)
            } else {
                (None, None)
            };

            let (session, claude_session) = if resolved.identity.agent.as_deref() == Some(kind) {
                (
                    resolved.identity.session.clone(),
                    resolved.identity.claude_session.clone(),
                )
            } else {
                (None, None)
            };

            let mut target = PendingIdentity::new(
                Some(kind.to_owned()),
                resolved.pane.terminal_id.clone(),
                session,
            );
            target.process_pid = process_pid;
            target.process_birth = process_birth;
            target.claude_session = claude_session;

            let no_pi_session = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                pin_pi_session(&mut adapter, pane_id, &mut target)
            };

            // Re-check pane gone after awaits.
            if let Some(ref f) = self
                .first_messages
                .get_ask(ask_id)
                .and_then(|a| a.fault.clone())
                && f.code == PANE_GONE
            {
                return Err(PendingQueueError::from_fault(f.clone()));
            }

            let ask_state = self.first_messages.get_ask(ask_id).cloned();
            let ask_left = ask_state.as_ref().is_some_and(|a| a.left);
            let ask_fault = ask_state.and_then(|a| a.fault);
            let attended = page.is_some_and(|p| host.is_present(p)) && !ask_left;
            let initial_fault = if attended {
                ask_fault.or(no_pi_session)
            } else {
                Some(first_message_unattended_fault())
            };

            let req_id = self.first_messages.next_request_id();
            self.sync_clock(host);
            let mut item = self
                .pending
                .enqueue(
                    FIRST_MESSAGE_OWNER,
                    pane_id,
                    req_id,
                    text,
                    None,
                    target,
                    false,
                    false,
                    initial_fault,
                )?
                .clone();
            let item_id = item.message.id.clone();
            self.first_messages.launch_bound.insert(item_id.clone());

            if kind == "omp" && !self.waits.omp_tracker.starts.contains_key(pane_id) {
                let until = host.now_ms().saturating_add(self.config.omp_startup_ms);
                self.waits
                    .omp_tracker
                    .note_start(pane_id, host.typed_into(pane_id), until);
            }

            let learned_name = learn_identity(
                &mut item.identity,
                &resolved.identity,
                resolved.shell_pid,
                resolved.processes.as_ref(),
                Some(host.platform()),
            );
            if let Some(name) = learned_name {
                self.first_messages
                    .launched_names
                    .insert(item_id.clone(), name);
            }
            // Write back learned identity into PendingInputs if needed via record mutation?
            // Note: PendingInputs stores PendingRecord internally; we keep `item.identity` synced
            // when we inspect via `learn_launched` or `bind_launched` — let's check if PendingInputs
            // exposes mutable identity. Since PendingInputs::record returns `&PendingRecord`, we
            // also mirror any learned identity updates in `self.learned_identities`? Wait: let's
            // check `pending_input` queue API first or sync it cleanly!
            // Actually `PendingRecord.identity` is cloned on `item`, so let's flush updates first.
            self.flush_updates(host);

            // Re-check `attended` after `flush_updates` (a send to `page` may have closed/left it!).
            let ask_left_after = self.first_messages.get_ask(ask_id).is_some_and(|a| a.left);
            if attended
                && let Some(p) = page
                && host.is_present(p)
                && !ask_left_after
            {
                self.first_messages.register_requester(&item_id, p);
            } else if attended {
                self.pending
                    .hold_item(&item, first_message_unattended_fault());
                self.flush_updates(host);
            }

            let final_msg = self
                .pending
                .get(&FIRST_MESSAGE_OWNER, pane_id, &item_id)
                .map(|r| r.message.clone())
                .unwrap_or(item.message);
            Ok(final_msg)
        })();

        self.first_messages.end(ask_id);
        if result.is_ok() {
            self.drain_pending(host, pane_id);
        }
        result
    }

    fn launch_bound_in(&self, pane_id: &str) -> Vec<PendingItem> {
        let target_code = target_changed_fault().code;
        let launch_code = launch_gone_fault().code;
        self.pending
            .list(&FIRST_MESSAGE_OWNER, pane_id)
            .into_iter()
            .filter_map(|msg| self.pending.get(&FIRST_MESSAGE_OWNER, pane_id, &msg.id))
            .filter(|item| {
                self.first_messages.launch_bound.contains(&item.message.id)
                    && (item.message.state == PendingState::Queued
                        || (item.message.state == PendingState::Held
                            && item
                                .message
                                .error
                                .as_ref()
                                .is_none_or(|e| e.code != target_code && e.code != launch_code)))
            })
            .cloned()
            .collect()
    }

    fn hold_for<H: PendingLeasesHost>(&mut self, host: &mut H, item: &PendingItem, fault: Fault) {
        if item.message.state == PendingState::Held {
            self.pending.rehold(item, fault);
        } else {
            self.pending.hold_item(item, fault);
        }
        self.flush_updates(host);
    }

    fn learn_launched<H: PendingLeasesHost>(&mut self, host: &mut H, pane_id: &str) {
        let items = self.launch_bound_in(pane_id);
        for item in items {
            let resolved = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                current_identity(&mut adapter, pane_id, item.identity.process_pid, None)
            };
            let Ok(resolved) = resolved else {
                continue;
            };
            let launched_name = self
                .first_messages
                .launched_names
                .get(&item.message.id)
                .map(String::as_str);
            if launch_gone(
                &item.identity,
                &resolved.identity,
                resolved.shell_pid,
                resolved.processes.as_ref(),
                launched_name,
                Some(host.platform()),
            ) {
                self.hold_for(host, &item, launch_gone_fault());
            } else if resolved.identity.process_birth.is_none()
                && item.identity.process_birth.is_some()
                && resolved.identity.process_pid == item.identity.process_pid
            {
                continue;
            } else if target_changed(&item.identity, &resolved.identity, Some(host.platform())) {
                self.hold_for(host, &item, target_changed_fault());
            } else {
                let mut id_copy = item.identity.clone();
                if let Some(name) = learn_identity(
                    &mut id_copy,
                    &resolved.identity,
                    resolved.shell_pid,
                    resolved.processes.as_ref(),
                    Some(host.platform()),
                ) {
                    self.first_messages
                        .launched_names
                        .insert(item.message.id.clone(), name);
                }
            }
        }
    }

    fn bind_launched<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        item: &mut PendingItem,
    ) -> Result<BindOutcome, PendingQueueError> {
        if !self.first_messages.launch_bound.contains(&item.message.id) {
            return Ok(BindOutcome::Bound);
        }
        let resolved = {
            let mut adapter = ControllerHost::new(
                host,
                &self.leases,
                &mut self.codex_turn_waits,
                &self.clock_now,
                &self.clock_elapsed,
            );
            current_identity(&mut adapter, &item.pane_id, item.identity.process_pid, None)?
        };
        let launched_name = self
            .first_messages
            .launched_names
            .get(&item.message.id)
            .map(String::as_str);
        if launch_gone(
            &item.identity,
            &resolved.identity,
            resolved.shell_pid,
            resolved.processes.as_ref(),
            launched_name,
            Some(host.platform()),
        ) {
            return Ok(BindOutcome::Ended);
        }
        if resolved.identity.terminal_id == item.identity.terminal_id
            && resolved.identity.agent.is_none()
        {
            return Ok(BindOutcome::Wait);
        }
        if let Some(name) = learn_identity(
            &mut item.identity,
            &resolved.identity,
            resolved.shell_pid,
            resolved.processes.as_ref(),
            Some(host.platform()),
        ) {
            self.first_messages
                .launched_names
                .insert(item.message.id.clone(), name);
        }
        Ok(BindOutcome::Bound)
    }

    /// Checks whether a pane's queued message must wait for `omp` startup (`awaitsOmp`).
    fn awaits_omp<H: PendingLeasesHost>(&mut self, host: &mut H, item: &PendingItem) -> bool {
        let pane_id = &item.pane_id;
        if self.waits.has_omp_wait(pane_id) {
            return true;
        }
        if item.identity.agent.as_deref() != Some("omp") {
            return false;
        }
        let now_ms = host.now_ms();
        let typed_into = host.typed_into(pane_id);
        let until_res = (|| -> Result<Option<u64>, PendingQueueError> {
            let panes = host.client_snapshot()?;
            let pane = panes.into_iter().find(|p| p.pane_id == *pane_id);
            match pane {
                Some(ref p) if pending_identity(p).agent.as_deref() == Some("omp") => {
                    host.omp_starting_until(pane_id, p)
                }
                _ => Ok(None),
            }
        })();

        match until_res {
            Err(_) => {
                let since = *self
                    .waits
                    .omp_unknown
                    .entry(pane_id.clone())
                    .or_insert(now_ms);
                if now_ms.saturating_sub(since) >= self.config.omp_startup_ms {
                    self.waits.omp_unknown.remove(pane_id);
                    return false;
                }
                if !self.waits.omp_tracker.starts.contains_key(pane_id) {
                    self.waits.omp_tracker.note_start(
                        pane_id,
                        typed_into,
                        since.saturating_add(self.config.omp_startup_ms),
                    );
                }
                self.start_omp_wait(host, pane_id, None);
                true
            }
            Ok(None) => {
                self.waits.omp_unknown.remove(pane_id);
                if self
                    .waits
                    .omp_tracker
                    .typed_while_omp_started(now_ms, typed_into, pane_id)
                {
                    self.pending
                        .hold_queued(pane_id, typed_while_waiting_fault());
                    self.flush_updates(host);
                    return true;
                }
                self.waits.omp_tracker.forget(pane_id);
                false
            }
            Ok(Some(until)) => {
                self.waits.omp_unknown.remove(pane_id);
                if self
                    .waits
                    .omp_tracker
                    .typed_while_omp_started(now_ms, typed_into, pane_id)
                {
                    self.pending
                        .hold_queued(pane_id, typed_while_waiting_fault());
                    self.flush_updates(host);
                    return true;
                }
                self.start_omp_wait(host, pane_id, Some(until));
                true
            }
        }
    }

    /// Registers an OMP startup wait for `pane_id` (`waitForOmp`).
    pub fn start_omp_wait<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        until: Option<u64>,
    ) {
        if self.waits.omp_waits.contains_key(pane_id) {
            return;
        }
        self.waits
            .omp_waits
            .insert(pane_id.to_owned(), OmpWaitEntry { until });
        if let Some(deadline) = until {
            self.waits
                .omp_tracker
                .note_start(pane_id, host.typed_into(pane_id), deadline);
            self.pending
                .waiting_for(pane_id, Some(PendingWaiting::OmpStarting));
            self.flush_updates(host);
        }
    }

    /// Performs one poll iteration of an active OMP startup wait on `pane_id`.
    ///
    /// Returns `true` if the wait is still active, or `false` if it finished (and drained).
    pub fn step_omp_wait<H: PendingLeasesHost>(&mut self, host: &mut H, pane_id: &str) -> bool {
        let Some(entry) = self.waits.omp_waits.get(pane_id).copied() else {
            return false;
        };
        host.sleep_ms(self.config.omp_report_poll_ms);
        self.sync_clock(host);

        let typed_meanwhile = |waits: &WaitTracker,
                               pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
                               typed_into: u64|
         -> bool {
            if !waits.omp_tracker.typed_since_start(typed_into, pane_id) {
                return false;
            }
            pending.hold_queued(pane_id, typed_while_waiting_fault());
            true
        };

        let mut done = false;
        if self.pending.next(pane_id).is_none() {
            self.waits.omp_unknown.remove(pane_id);
            if !self
                .waits
                .omp_tracker
                .typed_since_start(host.typed_into(pane_id), pane_id)
            {
                self.waits.omp_tracker.forget(pane_id);
            }
            done = true;
        } else if typed_meanwhile(&self.waits, &mut self.pending, host.typed_into(pane_id))
            || entry.until.is_none()
        {
            done = true;
        } else if let Some(until) = entry.until {
            if host.now_ms() >= until {
                host.warn_log(&format!(
                    "[omp] {pane_id}: herdr's omp integration reported no session while omp started; sending anyway"
                ));
                done = true;
            } else {
                match host.pane_get(pane_id) {
                    Ok(pane) => {
                        if pending_identity(&pane).agent.as_deref() != Some("omp")
                            || pane
                                .agent_session
                                .as_ref()
                                .is_some_and(|s| s.source == "herdr:omp")
                        {
                            done = true;
                        }
                    }
                    Err(err) => {
                        let fault = Self::fault_from_error(host, &PendingQueueError::Herdr(err));
                        if fault.code == PANE_GONE || fault.code == "pane_not_found" {
                            done = true;
                        }
                    }
                }
            }
        }

        if done {
            self.waits.omp_waits.remove(pane_id);
            let _ = typed_meanwhile(&self.waits, &mut self.pending, host.typed_into(pane_id));
            self.pending.waiting_for(pane_id, None);
            self.flush_updates(host);
            if self.pending_drains.contains(pane_id) {
                self.drain_again.insert(pane_id.to_owned());
            } else {
                self.drain_pending(host, pane_id);
            }
            return false;
        }
        true
    }

    /// Performs one poll iteration of an active Claude dialog close wait on `pane_id`.
    ///
    /// Returns `true` if the wait is still active, or `false` if it finished.
    pub fn step_claude_dialog_wait<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
    ) -> bool {
        let Some(wait) = self.waits.claude_dialog_waits.get(pane_id).cloned() else {
            return false;
        };
        if host.now_ms() >= wait.deadline {
            self.waits.claude_dialog_waits.remove(pane_id);
            return false;
        }
        host.sleep_ms(self.config.claude_dialog_poll_ms);
        self.sync_clock(host);

        let is_still_waiting = |this: &Self| -> bool {
            let Some(w) = this.waits.claude_dialog_waits.get(pane_id) else {
                return false;
            };
            this.pending
                .get(&w.owner, pane_id, &w.item_id)
                .is_some_and(|r| r.message.state == PendingState::Queued)
                && this.pending.mark(pane_id) == w.mark
                && this.pending.current(pane_id) == Some(&AgentStatus::Blocked)
        };

        if !is_still_waiting(self) {
            self.waits.claude_dialog_waits.remove(pane_id);
            return false;
        }
        let closed = host.claude_dialog_closed(pane_id).unwrap_or(false);
        if !closed {
            return true;
        }
        if !is_still_waiting(self) {
            self.waits.claude_dialog_waits.remove(pane_id);
            return false;
        }
        let Some(w) = self.waits.claude_dialog_waits.remove(pane_id) else {
            return false;
        };
        self.pending.observe(pane_id, w.before, w.mark);
        self.flush_updates(host);
        if self.pending_drains.contains(pane_id) {
            self.drain_again.insert(pane_id.to_owned());
        } else {
            self.drain_pending(host, pane_id);
        }
        false
    }

    fn taken_with_pane(&mut self, item: &PendingItem, since: u64) {
        if !item.owner.is_client()
            && self
                .receipts
                .ended_panes
                .get(&item.pane_id)
                .is_some_and(|&ended| ended >= since)
            && self.pending.discard(item, false)
        {
            self.receipts.first_receipts.remove(&item.pane_id);
        }
    }

    /// Dispatches a claimed [`PendingItem`] and settles its state (`dispatchPending`).
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_pending<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        item: &PendingItem,
        automatic: bool,
        arrived_at: u64,
        interrupt_working_codex: bool,
        by: Option<ClientId>,
    ) -> SubmitReply {
        self.sync_clock(host);
        let reply = match by {
            None => SubmitReply::err(
                "input_not_ready",
                "No connection has the pane attached to type the message",
            ),
            Some(client_id) => {
                let lease_res = match item.lease.clone() {
                    Some(l) => Ok(l),
                    None => self.leases.acquire(host, client_id, &item.pane_id),
                };
                match lease_res {
                    Err(err) => {
                        let f = Self::fault_from_error(host, &err);
                        SubmitReply::err(f.code, f.message)
                    }
                    Ok(lease) => {
                        let rkey = resume_key(
                            host.client_device_id(client_id).as_deref(),
                            host.client_receipt_resume_id(client_id, &item.pane_id)
                                .as_deref(),
                        );
                        let mut req = DispatchRequest {
                            owner: client_id,
                            resume_key: rkey,
                            pane_id: item.pane_id.clone(),
                            text: item.message.text.clone(),
                            lease,
                            identity: item.identity.clone(),
                            automatic,
                            arrived_at,
                            interrupt_working_codex,
                            request_id: item.message.request_id,
                            agent_only: item.message.agent_only == Some(true),
                            queued: false,
                            native_item_id: Some(item.message.id.clone()),
                        };
                        let mut callbacks = ControllerDispatchCallbacks {
                            item: item.clone(),
                            withdrawn: &self.withdrawn,
                            omp_wait_scheduled: None,
                            claude_wait_scheduled: None,
                            uncertain_flag: false,
                        };
                        let mut adapter = ControllerHost::new(
                            host,
                            &self.leases,
                            &mut self.codex_turn_waits,
                            &self.clock_now,
                            &self.clock_elapsed,
                        );
                        let rep = dispatch_pending_text(
                            &mut adapter,
                            &mut self.pending,
                            &mut self.pi_tracker,
                            &mut self.codex_tracker,
                            &mut self.waits.omp_tracker,
                            &self.config,
                            &mut req,
                            &mut callbacks,
                        );
                        let _ = adapter;
                        let omp_wait_scheduled = callbacks.omp_wait_scheduled.take();
                        let claude_wait_scheduled = callbacks.claude_wait_scheduled.take();
                        let _ = callbacks;
                        self.flush_updates(host);
                        if let Some((pid, until)) = omp_wait_scheduled {
                            self.start_omp_wait(host, &pid, Some(until));
                        }
                        if let Some((pid, before, mark)) = claude_wait_scheduled {
                            self.waits.register_claude_dialog_wait(
                                &pid,
                                item.owner,
                                item.message.id.clone(),
                                before,
                                mark,
                                host.now_ms(),
                            );
                        }
                        rep
                    }
                }
            }
        };

        let code = reply.code.as_deref().unwrap_or("");
        let requester = self.first_messages.requester_of(&item.message.id);
        let unattended =
            automatic && !item.owner.is_client() && requester.is_none_or(|r| !host.is_present(r));
        let retryable = (matches!(code, "pending_wait" | "agent_blocked") && !reply.unannounced)
            || (!item.owner.is_client() && is_first_message_retry_code(code));
        let retry = automatic && retryable && !unattended;

        // Check live state of `item` in `PendingInputs` (e.g. `hold()` may have marked it Uncertain!).
        let live_item = self
            .pending
            .get(&item.owner, &item.pane_id, &item.message.id)
            .cloned()
            .unwrap_or_else(|| item.clone());
        let left = if retry
            && item.owner.is_client()
            && live_item.message.state == PendingState::Uncertain
        {
            live_item.message.error.clone()
        } else {
            None
        };

        let fault = if reply.ok {
            None
        } else if let Some(ref l) = left {
            Some(l.clone())
        } else if unattended && retryable {
            Some(first_message_unattended_fault())
        } else {
            Some(Fault::new(
                reply.code.clone().unwrap_or_default(),
                reply.message.clone().unwrap_or_default(),
            ))
        };

        let sent_at = live_item
            .message
            .sending_at
            .as_deref()
            .and_then(parse_iso_utc_ms)
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(arrived_at);
        let sender = item.owner.as_client().or(requester);
        let fap: Option<FapTurnInfo> = if reply.ok
            && automatic
            && let Some(ref agent) = item.identity.agent
        {
            let device = sender
                .and_then(|c| host.client_device_id(c))
                .unwrap_or_else(|| "window".to_owned());
            host.chat_sent_through_fap(&item.pane_id, agent, &item.message.text, &device, sent_at)
        } else {
            None
        };
        let turn_receipt = fap.map(|f| TurnReceipt {
            turn_id: f.turn_id,
            receipt: f.receipt,
        });

        let uncertain_mode = if reply.keep_turn_gate {
            UncertainMode::PreserveTurn
        } else if matches!(code, "submit_changed" | "pasted_not_sent") {
            UncertainMode::Uncertain
        } else {
            UncertainMode::None
        };

        self.sync_clock(host);
        self.pending.settle(
            &live_item,
            fault.clone(),
            uncertain_mode,
            retry && left.is_none(),
            turn_receipt,
        );
        if automatic
            && reply.unannounced
            && let Some(ref f) = fault
        {
            self.pending.hold_pane(&item.pane_id, f.clone());
        }
        self.flush_updates(host);
        self.reconcile_codex_deliveries(host, &item.pane_id);

        let mut result = reply;
        result.keep_turn_gate = false;
        result
    }

    /// Drains the next ready queued message on `pane_id` (`drainPending`).
    pub fn drain_pending<H: PendingLeasesHost>(&mut self, host: &mut H, pane_id: &str) {
        self.sync_clock(host);
        let initial_learning = !self.launch_bound_in(pane_id).is_empty();
        if self.pending.next(pane_id).is_none() && !initial_learning {
            return;
        }
        if self.pending_drains.contains(pane_id) {
            if initial_learning {
                self.drain_again.insert(pane_id.to_owned());
            }
            return;
        }
        self.pending_drains.insert(pane_id.to_owned());

        loop {
            let learning = !self.launch_bound_in(pane_id).is_empty();
            if self.pending.next(pane_id).is_none() && !learning {
                break;
            }
            let arrived_at = host.now_ms();
            let mut dispatched = false;

            if learning {
                self.learn_launched(host, pane_id);
            }
            if let Some(mut item) = self.pending.next(pane_id).cloned() {
                let by = match item.owner {
                    PendingOwner::Client(cid) => Some(cid),
                    PendingOwner::FirstMessage => {
                        let req = self.first_messages.requester_of(&item.message.id);
                        req.filter(|r| self.leases.typists(host, pane_id).contains(r))
                    }
                };
                if let Some(client_id) = by {
                    match self.bind_launched(host, &mut item) {
                        Ok(BindOutcome::Wait) => {}
                        Ok(BindOutcome::Ended) => {
                            self.hold_for(host, &item, launch_gone_fault());
                            self.drain_again.insert(pane_id.to_owned());
                        }
                        Ok(BindOutcome::Bound) => {
                            if !self.awaits_omp(host, &item)
                                && !host.card_waiting(pane_id)
                                && self.pending.claim(&item, true)
                            {
                                self.flush_updates(host);
                                dispatched = true;
                                let _ = self.dispatch_pending(
                                    host,
                                    &item,
                                    true,
                                    arrived_at,
                                    false,
                                    Some(client_id),
                                );
                                self.taken_with_pane(&item, arrived_at);
                                self.flush_updates(host);
                            }
                        }
                        Err(err) => {
                            let f = Self::fault_from_error(host, &err);
                            host.warn_log(&format!("pending message: {}", f.code));
                        }
                    }
                }
            }

            let again = self.drain_again.remove(pane_id);
            if !dispatched && !again {
                break;
            }
        }

        self.pending_drains.remove(pane_id);
    }

    /// Handles a client attaching to `pane_id` (`attached`).
    pub fn attached<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        pane_id: &str,
    ) {
        self.sync_clock(host);
        self.receipts.prune(host, &mut self.pi_tracker);
        let _ = self
            .receipts
            .resume_pi(host, &mut self.pi_tracker, client, pane_id, None);
        let mut messages = self.pending.list(&FIRST_MESSAGE_OWNER, pane_id);
        messages.extend(self.pi_tracker.messages(pane_id, client));
        let removed: Vec<PendingRemovalFrame> = self
            .receipts
            .first_receipts
            .get(pane_id)
            .map(|list| {
                list.iter()
                    .map(|r| PendingRemovalFrame {
                        id: r.id.clone(),
                        outcome: r.outcome,
                        resumed: None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if (!messages.is_empty() || !removed.is_empty()) && !host.is_observe_mode(client) {
            host.send_frame(
                client,
                PendingServerFrame::PendingMessages {
                    pane_id: pane_id.to_owned(),
                    messages,
                    removed: if removed.is_empty() {
                        None
                    } else {
                        Some(removed)
                    },
                    held: None,
                    held_ms: None,
                    held_until: None,
                    server_time: None,
                },
            );
        }
        self.drain_pending(host, pane_id);
        if self.pi_tracker.typed.contains_key(pane_id) {
            self.reconcile_pi_deliveries(host, pane_id);
        }
        self.reconcile_codex_deliveries(host, pane_id);
    }

    /// Handles a client connection closing (`closeConnection`).
    pub fn close_connection<H: PendingLeasesHost>(&mut self, host: &mut H, client: ClientId) {
        self.sync_clock(host);
        let resumable = host.authorize_socket(client).is_ok();
        if !resumable {
            self.receipts.drop_held_for_client(client);
        }
        self.pending.close(PendingOwner::Client(client));
        self.flush_updates(host);
        self.hold_requested(host, client, None);
        self.first_messages.remove_client(client);
        self.leases.revoke_client(client, None);
        self.request_books.remove(&client);
        self.draft_confirmations.remove(&client);

        let pane_ids: Vec<String> = self.pi_tracker.typed.keys().cloned().collect();
        for pane_id in pane_ids {
            if let Some(items) = self.pi_tracker.typed.remove(&pane_id) {
                let mut retained = Vec::with_capacity(items.len());
                for item in items {
                    let drop_item =
                        item.owner == client && (!resumable || item.resume_key.is_none());
                    if drop_item {
                        if item.holds_slot {
                            self.pi_tracker.capacity.remove(&item.owner, 1);
                        }
                    } else {
                        retained.push(item);
                    }
                }
                let still_pending = retained.iter().any(|i| {
                    i.message
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == "pi_transcript_pending")
                });
                if !retained.is_empty() {
                    self.pi_tracker.typed.insert(pane_id.clone(), retained);
                }
                if !still_pending {
                    self.pi_tracker.consumed_entries.remove(&pane_id);
                }
            }

            let successors = host.all_clients();
            for successor in successors {
                if successor != client
                    && host.is_present(successor)
                    && host.is_client_attached(successor, &pane_id)
                    && self.receipts.resume_pi(
                        host,
                        &mut self.pi_tracker,
                        successor,
                        &pane_id,
                        Some(client),
                    )
                {
                    self.publish_pi(host, &pane_id, None);
                    self.reconcile_pi_deliveries(host, &pane_id);
                }
            }
        }
        self.receipts.prune(host, &mut self.pi_tracker);
    }

    /// Replays a known terminal outcome for `(owner, pane_id, id)` (`replayPendingOutcome`).
    pub fn replay_pending_outcome<H: PendingLeasesHost>(
        &self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
        id: &str,
    ) -> bool {
        let outcome = self
            .pending
            .outcome(&PendingOwner::Client(owner), pane_id, id)
            .or_else(|| self.pending.outcome(&FIRST_MESSAGE_OWNER, pane_id, id));
        let Some(outcome) = outcome else {
            return false;
        };
        host.send_frame(
            owner,
            PendingServerFrame::PendingMessages {
                pane_id: pane_id.to_owned(),
                messages: self.pending.list(&PendingOwner::Client(owner), pane_id),
                removed: Some(vec![PendingRemovalFrame {
                    id: id.to_owned(),
                    outcome,
                    resumed: None,
                }]),
                held: None,
                held_ms: None,
                held_until: None,
                server_time: None,
            },
        );
        true
    }

    /// Handles an incoming `submit` frame (`pendingFrames.submit`).
    #[allow(clippy::too_many_lines)]
    pub fn handle_submit<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        frame: &SubmitFrame,
    ) {
        self.sync_clock(host);
        let mut claim: Option<(String, String)> = None;
        let mut uncertain = false;
        let mut typed_agent: Option<String> = None;

        #[allow(clippy::too_many_arguments)]
        let emit_result = |host: &mut H,
                           receipts: &mut ReceiptLedger,
                           claim: &Option<(String, String)>,
                           uncertain: bool,
                           typed_agent: &Option<String>,
                           ok: bool,
                           code: Option<String>,
                           msg_text: Option<String>,
                           accepted: Option<PendingMessage>,
                           draft: Option<String>,
                           box_content: Option<String>,
                           typed_now: bool,
                           sending_at: Option<String>| {
            let fault = if !ok
                && uncertain
                && let Some(ref c) = code
            {
                Some(Fault::new(c.clone(), msg_text.clone().unwrap_or_default()))
            } else {
                None
            };
            if (ok || fault.is_some())
                && let Some((ref key, ref hash)) = *claim
            {
                let pending_summary = accepted.as_ref().map(|a| CommandPendingSummary {
                    id: a.id.clone(),
                    created_at: a.created_at.clone(),
                    request_id: a.request_id,
                    agent_only: a.agent_only,
                    state: if frame.delivery.as_deref() == Some("hold") {
                        PendingState::Held
                    } else {
                        PendingState::Queued
                    },
                });
                receipts.insert_command(
                    key.clone(),
                    CommandReceipt {
                        hash: hash.clone(),
                        at_elapsed: host.elapsed_ms(),
                        fault,
                        pending: pending_summary,
                    },
                );
            }
            let fap = if ok
                && accepted.is_none()
                && let (Some(sa), Some(agent)) = (sending_at.as_deref(), typed_agent.as_deref())
                && let Some(ts) = parse_iso_utc_ms(sa).and_then(|v| u64::try_from(v).ok())
            {
                let device = host
                    .client_device_id(client)
                    .unwrap_or_else(|| "window".to_owned());
                host.chat_sent_through_fap(&frame.pane_id, agent, &frame.text, &device, ts)
            } else {
                None
            };
            let (turn_id, receipt) = match fap {
                Some(f) => (Some(f.turn_id), Some(f.receipt)),
                None => (None, None),
            };
            let clean_draft = draft.filter(|d| !d.is_empty());
            let clean_box = if clean_draft.is_none() {
                box_content
            } else {
                None
            };
            host.send_frame(
                client,
                PendingServerFrame::SubmitResult {
                    id: frame.id,
                    pane_id: frame.pane_id.clone(),
                    ok,
                    pending: accepted,
                    typed_now: if typed_now { Some(true) } else { None },
                    replayed: None,
                    code,
                    message: msg_text,
                    sending_at: if ok { sending_at } else { None },
                    draft: clean_draft,
                    box_content: clean_box,
                    turn_id,
                    receipt,
                },
            );
        };

        let mode = match validate_submit_frame(frame) {
            Ok(m) => m,
            Err(SubmitValidationError::InvalidSubmit(msg)) => {
                host.send_frame(
                    client,
                    PendingServerFrame::Error {
                        code: "invalid_submit".to_owned(),
                        message: msg,
                    },
                );
                return;
            }
            Err(SubmitValidationError::InvalidDelivery(msg)) => {
                emit_result(
                    host,
                    &mut self.receipts,
                    &claim,
                    uncertain,
                    &typed_agent,
                    false,
                    Some("invalid_delivery".to_owned()),
                    Some(msg),
                    None,
                    None,
                    None,
                    false,
                    None,
                );
                return;
            }
        };

        let waits = mode.waits();
        let agent_only = frame.agent_only == Some(true)
            || frame
                .resend_id
                .as_deref()
                .is_some_and(|rid| self.pending.agent_only(&frame.pane_id, rid));

        if host.is_observe_mode(client) {
            emit_result(
                host,
                &mut self.receipts,
                &claim,
                uncertain,
                &typed_agent,
                false,
                Some("read_only".to_owned()),
                Some("this connection is in observe mode".to_owned()),
                None,
                None,
                None,
                false,
                None,
            );
            return;
        }
        if host.attachment_held(&frame.pane_id) {
            emit_result(
                host,
                &mut self.receipts,
                &claim,
                uncertain,
                &typed_agent,
                false,
                Some("attach_held".to_owned()),
                Some(ATTACH_HELD_MESSAGE.to_owned()),
                None,
                None,
                None,
                false,
                None,
            );
            return;
        }

        let framed = if waits {
            (frame.text.clone(), frame.payload.clone())
        } else {
            match submit_framing(&frame.text, &frame.payload, frame.typed == Some(true)) {
                Ok(f) => (f.text, f.payload),
                Err(err) => {
                    let f = Self::fault_from_error(host, &PendingQueueError::Composer(err));
                    emit_result(
                        host,
                        &mut self.receipts,
                        &claim,
                        uncertain,
                        &typed_agent,
                        false,
                        Some(f.code),
                        Some(f.message),
                        None,
                        None,
                        None,
                        false,
                        None,
                    );
                    return;
                }
            }
        };

        let arrived_at = host.now_ms();

        // Scoped command_key deduplication
        let body_res: Result<(), PendingQueueError> = (|| {
            let scoped_command = frame.command_key.is_some()
                && (host.client_device_id(client).is_some()
                    || host.client_is_bridge(client)
                    || host.client_managed_receipts(client));
            let scope = if scoped_command {
                let browser = host.client_command_browser(client);
                let override_id =
                    browser.or_else(|| host.client_receipt_resume_id(client, &frame.pane_id));
                resume_key(
                    host.client_device_id(client).as_deref(),
                    override_id.as_deref(),
                )
            } else {
                None
            };
            if scoped_command && scope.is_none() && !host.is_client_attached(client, &frame.pane_id)
            {
                return Err(PendingQueueError::herdr(
                    "input_not_ready",
                    "The pane is not attached yet; nothing was typed",
                ));
            }
            if let Some(ref scope_key) = scope
                && let Some(ref cmd_key) = frame.command_key
            {
                host.authorize_socket(client)?;
                let key = serde_json::json!([scope_key, frame.pane_id, cmd_key]).to_string();
                let hash = sha256_hex(&frame.text);
                if let Some(receipt) = self.receipts.commands.get(&key).cloned() {
                    if host.elapsed_ms().saturating_sub(receipt.at_elapsed) < PI_RESUME_MS {
                        if receipt.hash != hash {
                            return Err(PendingQueueError::herdr(
                                "invalid_submit_id",
                                "This command key belongs to another draft",
                            ));
                        }
                        if let Some(ref f) = receipt.fault {
                            emit_result(
                                host,
                                &mut self.receipts,
                                &claim,
                                uncertain,
                                &typed_agent,
                                false,
                                Some(f.code.clone()),
                                Some(f.message.clone()),
                                None,
                                None,
                                None,
                                false,
                                None,
                            );
                            return Ok(());
                        }
                        let replayed_pending = receipt.pending.as_ref().and_then(|copy| {
                            let disposition = self
                                .receipts
                                .completed
                                .iter()
                                .find(|e| {
                                    e.id == copy.id
                                        && e.key == *scope_key
                                        && e.pane_id == frame.pane_id
                                })
                                .map(|e| e.outcome);
                            let settled = matches!(
                                disposition,
                                Some(CompletedOutcome::Sent | CompletedOutcome::Discarded)
                            );
                            if settled {
                                return None;
                            }
                            let held = copy.state == PendingState::Held
                                && (disposition == Some(CompletedOutcome::Held)
                                    || self
                                        .pending
                                        .get(
                                            &PendingOwner::Client(client),
                                            &frame.pane_id,
                                            &copy.id,
                                        )
                                        .is_some_and(|r| r.message.state == PendingState::Held));
                            let clean_text = pending_text(&frame.text).unwrap_or_default();
                            Some(PendingMessage {
                                id: copy.id.clone(),
                                request_id: copy.request_id,
                                text: clean_text,
                                state: if held {
                                    PendingState::Held
                                } else {
                                    PendingState::Queued
                                },
                                created_at: copy.created_at.clone(),
                                sending_at: None,
                                error: None,
                                waiting: None,
                                agent_only: copy.agent_only,
                            })
                        });
                        host.send_frame(
                            client,
                            PendingServerFrame::SubmitResult {
                                id: frame.id,
                                pane_id: frame.pane_id.clone(),
                                ok: true,
                                pending: replayed_pending,
                                typed_now: None,
                                replayed: Some(true),
                                code: None,
                                message: None,
                                sending_at: None,
                                draft: None,
                                box_content: None,
                                turn_id: None,
                                receipt: None,
                            },
                        );
                        return Ok(());
                    }
                    self.receipts.commands.shift_remove(&key);
                }
                if self.receipts.submitting.contains(&key) {
                    return Err(PendingQueueError::herdr(
                        "pending_busy",
                        "This draft is already being submitted",
                    ));
                }
                if self.receipts.submitting.len() >= PI_RESUME_LIMIT {
                    return Err(PendingQueueError::herdr(
                        "pending_limit",
                        "Too many drafts are being submitted",
                    ));
                }
                self.receipts.submitting.insert(key.clone());
                claim = Some((key, hash));
            }

            let child = if frame.typed == Some(true) {
                None
            } else {
                host.acp_for_pane(&frame.pane_id)
            };
            if child.is_some() && (frame.clear_draft.is_some() || frame.send_anyway == Some(true)) {
                return Err(PendingQueueError::herdr(
                    "pending_target_changed",
                    "The terminal draft no longer belongs to this session",
                ));
            }

            // Branch 1: `waits || (child && !resend_id)`
            if waits || (child.is_some() && frame.resend_id.is_none()) {
                let fingerprint = request_fingerprint(frame, agent_only);
                let previous = {
                    let book = self.request_books.entry(client).or_insert_with(|| {
                        PendingRequestBook::with_options(|_| false, DEFAULT_PENDING_LIMIT)
                    });
                    match book.get(frame.id, &fingerprint) {
                        Ok(Some(EntryState::Resolved(rep))) => Some(rep.clone()),
                        Ok(Some(EntryState::Pending | EntryState::Rejected(_))) => None,
                        Ok(None) => None,
                        Err(e) => {
                            return Err(PendingQueueError::herdr(
                                match e.code {
                                    ovis_pending_queue::PendingInputErrorCode::InvalidSubmitId => {
                                        "invalid_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::RetiredSubmitId => {
                                        "retired_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::PendingLimit => {
                                        "pending_limit"
                                    }
                                },
                                e.message,
                            ));
                        }
                    }
                };

                let was_previous = previous.is_some();
                let answer = if let Some(prev) = previous {
                    prev
                } else {
                    let lease = self.leases.acquire(host, client, &frame.pane_id)?;
                    // Begin entry in request book.
                    {
                        let book = self.request_books.entry(client).or_default();
                        if let Err(e) = book.begin(frame.id, fingerprint.clone()) {
                            return Err(PendingQueueError::herdr(
                                match e.code {
                                    ovis_pending_queue::PendingInputErrorCode::InvalidSubmitId => {
                                        "invalid_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::RetiredSubmitId => {
                                        "retired_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::PendingLimit => {
                                        "pending_limit"
                                    }
                                },
                                e.message,
                            ));
                        }
                    }

                    let reply = self.run_queued_submit(
                        host,
                        client,
                        frame,
                        mode,
                        agent_only,
                        arrived_at,
                        lease,
                        child.as_ref(),
                        &mut uncertain,
                        &mut typed_agent,
                    );
                    if let Some(book) = self.request_books.get_mut(&client) {
                        let _ = book.resolve_ok(frame.id, reply.clone());
                    }
                    reply
                };

                let accepted = answer.pending.as_ref().and_then(|p| {
                    self.pending
                        .get(&PendingOwner::Client(client), &frame.pane_id, &p.id)
                        .map(|r| r.message.clone())
                });
                if let Some(ref p) = answer.pending
                    && accepted.is_none()
                {
                    self.replay_pending_outcome(host, client, &frame.pane_id, &p.id);
                }
                if let Some(ref refusal) = answer.refusal
                    && (refusal.draft.as_ref().is_some_and(|d| !d.is_empty())
                        || refusal.box_content.is_some())
                {
                    self.draft_confirmations
                        .entry(client)
                        .or_default()
                        .insert(frame.pane_id.clone(), refusal.clone());
                }
                let typed_now = !was_previous && answer.ok && answer.pending.is_none();
                let shown_box = answer
                    .refusal
                    .as_ref()
                    .and_then(|r| r.box_content.as_deref())
                    .map(shown_input_box);
                emit_result(
                    host,
                    &mut self.receipts,
                    &claim,
                    uncertain,
                    &typed_agent,
                    answer.ok,
                    answer.code,
                    answer.message,
                    accepted,
                    answer.refusal.and_then(|r| r.draft),
                    shown_box,
                    typed_now,
                    if typed_now { answer.sending_at } else { None },
                );
                self.drain_pending(host, &frame.pane_id);
                return Ok(());
            }

            // Branch 2: Immediate or Resend
            let queuable = frame.typed != Some(true)
                && frame.resend_id.is_none()
                && frame.clear_draft.is_none()
                && frame.send_anyway != Some(true);
            let fingerprint = request_fingerprint(frame, agent_only);

            // Branch 2a: `resend_id` is present
            if let Some(ref resend_id) = frame.resend_id {
                host.authorize_socket(client)?;
                let pane = frame.pane_id.clone();
                let key = resume_key(
                    host.client_device_id(client).as_deref(),
                    host.client_receipt_resume_id(client, &pane).as_deref(),
                );
                let hash = sha256_hex(&framed.0);
                let mut typed_now = false;
                let mut sending_at: Option<String> = None;

                let answer = self.run_resend_submit(
                    host,
                    client,
                    frame,
                    &framed,
                    resend_id,
                    &pane,
                    key.as_deref(),
                    &hash,
                    agent_only,
                    arrived_at,
                    child.as_ref(),
                    &mut typed_now,
                    &mut sending_at,
                    &mut uncertain,
                    &mut typed_agent,
                );

                emit_result(
                    host,
                    &mut self.receipts,
                    &claim,
                    uncertain,
                    &typed_agent,
                    answer.ok,
                    answer.code,
                    answer.message,
                    None,
                    None,
                    None,
                    answer.ok && typed_now,
                    if typed_now { sending_at } else { None },
                );
                return Ok(());
            }

            // Branch 2b: Regular immediate submit (possibly queued behind OMP start wait)
            let arrived_lease = if queuable {
                self.leases.acquire(host, client, &frame.pane_id).ok()
            } else {
                None
            };
            let way = if queuable && arrived_lease.is_none() {
                let conn_id = host.client_connection_id(client);
                let ask_id = self.ask_first_message(host, conn_id.as_deref());
                self.first_messages.at(ask_id, &frame.pane_id);
                Some(ask_id)
            } else {
                None
            };

            let mut sending_at: Option<String> = None;
            let mut behind: Option<PendingMessage> = None;
            let mut recorded: Option<SubmitReply> = None;

            let dispatch_res: Result<(), PendingQueueError> = (|| {
                if queuable
                    && self
                        .request_books
                        .get(&client)
                        .is_some_and(|b| b.has(frame.id))
                {
                    let book = self.request_books.entry(client).or_default();
                    match book.get(frame.id, &fingerprint) {
                        Ok(Some(EntryState::Resolved(rep))) => {
                            recorded = Some(rep.clone());
                            return Ok(());
                        }
                        Ok(_) => return Ok(()),
                        Err(e) => {
                            return Err(PendingQueueError::herdr(
                                match e.code {
                                    ovis_pending_queue::PendingInputErrorCode::InvalidSubmitId => {
                                        "invalid_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::RetiredSubmitId => {
                                        "retired_submit_id"
                                    }
                                    ovis_pending_queue::PendingInputErrorCode::PendingLimit => {
                                        "pending_limit"
                                    }
                                },
                                e.message,
                            ));
                        }
                    }
                }
                if host.attachment_held(&frame.pane_id) {
                    return Err(PendingQueueError::herdr("attach_held", ATTACH_HELD_MESSAGE));
                }

                let now_ms = host.now_ms();
                let typed_into = host.typed_into(&frame.pane_id);
                let omp_waiting_now =
                    self.waits.has_omp_wait(&frame.pane_id) && self.pending.waiting(&frame.pane_id);
                let omp_typed_now = self.waits.omp_tracker.typed_while_omp_started(
                    now_ms,
                    typed_into,
                    &frame.pane_id,
                );
                if queuable && (omp_waiting_now || omp_typed_now) {
                    if way
                        .and_then(|id| self.first_messages.get_ask(id))
                        .is_some_and(|a| a.left)
                    {
                        return Err(PendingQueueError::herdr(
                            "pending_lease_lost",
                            "This message's page left the pane while it waited its turn; nothing was typed",
                        ));
                    }
                    let lease = match arrived_lease {
                        Some(l) => l,
                        None => self.leases.acquire(host, client, &frame.pane_id)?,
                    };
                    let mut ctx = {
                        let mut adapter = ControllerHost::new(
                            host,
                            &self.leases,
                            &mut self.codex_turn_waits,
                            &self.clock_now,
                            &self.clock_elapsed,
                        );
                        pending_context(
                            &mut adapter,
                            client,
                            &frame.pane_id,
                            &lease,
                            None,
                            PendingContextOptions::default(),
                        )?
                    };
                    if host.now_ms().saturating_sub(arrived_at) > self.config.submit_deadline_ms {
                        return Err(PendingQueueError::herdr(
                            "submit_timeout",
                            "This message waited too long; nothing was typed",
                        ));
                    }
                    let no_pi_session = {
                        let mut adapter = ControllerHost::new(
                            host,
                            &self.leases,
                            &mut self.codex_turn_waits,
                            &self.clock_now,
                            &self.clock_elapsed,
                        );
                        pin_pi_session(&mut adapter, &frame.pane_id, &mut ctx.identity)
                    };
                    let clean_text = pending_text(&frame.text)?;
                    self.sync_clock(host);
                    let item_msg = self
                        .pending
                        .enqueue(
                            PendingOwner::Client(client),
                            &frame.pane_id,
                            frame.id,
                            clean_text,
                            Some(lease),
                            ctx.identity,
                            false,
                            agent_only,
                            no_pi_session,
                        )?
                        .message
                        .clone();
                    let book = self.request_books.entry(client).or_default();
                    let _ = book.begin(frame.id, fingerprint.clone());
                    let mut rep = SubmitReply::ok();
                    rep.pending = Some(item_msg.clone());
                    let _ = book.resolve_ok(frame.id, rep);
                    behind = Some(item_msg);
                    if self.waits.omp_tracker.typed_while_omp_started(
                        host.now_ms(),
                        host.typed_into(&frame.pane_id),
                        &frame.pane_id,
                    ) {
                        self.pending
                            .hold_queued(&frame.pane_id, typed_while_waiting_fault());
                    }
                    self.flush_updates(host);
                    return Ok(());
                }

                if frame.typed == Some(true)
                    && self.waits.omp_tracker.starts.contains_key(&frame.pane_id)
                {
                    let count = self
                        .waits
                        .omp_tracker
                        .lines_typed
                        .entry(frame.pane_id.clone())
                        .or_insert(0);
                    *count += 1;
                }

                self.dispatch_immediate_core(
                    host,
                    client,
                    frame,
                    &framed,
                    agent_only,
                    arrived_at,
                    child.as_ref(),
                    &mut sending_at,
                    &mut uncertain,
                    &mut typed_agent,
                )
            })();

            if let Some(ask_id) = way {
                self.first_messages.end(ask_id);
            }
            dispatch_res?;

            if let Some(answer) = recorded {
                let accepted = answer.pending.as_ref().and_then(|p| {
                    self.pending
                        .get(&PendingOwner::Client(client), &frame.pane_id, &p.id)
                        .map(|r| r.message.clone())
                });
                if let Some(ref p) = answer.pending
                    && accepted.is_none()
                {
                    self.replay_pending_outcome(host, client, &frame.pane_id, &p.id);
                }
                emit_result(
                    host,
                    &mut self.receipts,
                    &claim,
                    uncertain,
                    &typed_agent,
                    answer.ok,
                    answer.code,
                    answer.message,
                    accepted,
                    None,
                    None,
                    false,
                    None,
                );
                return Ok(());
            }

            if (frame.clear_draft.is_some() || frame.send_anyway == Some(true))
                && let Some(confs) = self.draft_confirmations.get_mut(&client)
            {
                confs.remove(&frame.pane_id);
            }
            emit_result(
                host,
                &mut self.receipts,
                &claim,
                uncertain,
                &typed_agent,
                true,
                None,
                None,
                behind.clone(),
                None,
                None,
                false,
                sending_at,
            );
            if behind.is_some() {
                self.drain_pending(host, &frame.pane_id);
            }
            Ok(())
        })();

        if let Err(err) = body_res {
            if (frame.clear_draft.is_some() || frame.send_anyway == Some(true))
                && let Some(confs) = self.draft_confirmations.get_mut(&client)
            {
                confs.remove(&frame.pane_id);
            }
            let (draft_opt, box_opt) = if let Some(draft_err) = err.as_input_draft() {
                if let Some(ref id) = draft_err.identity
                    && (draft_err.draft.as_ref().is_some_and(|d| !d.is_empty())
                        || draft_err.box_content.is_some())
                {
                    self.draft_confirmations.entry(client).or_default().insert(
                        frame.pane_id.clone(),
                        DraftRefusal {
                            draft: draft_err.draft.clone(),
                            box_content: draft_err.box_content.clone(),
                            identity: id.clone(),
                        },
                    );
                }
                let shown = draft_err
                    .identity
                    .as_ref()
                    .and(draft_err.box_content.as_deref())
                    .map(shown_input_box);
                (draft_err.draft.clone(), shown)
            } else {
                (None, None)
            };
            let f = Self::fault_from_error(host, &err);
            emit_result(
                host,
                &mut self.receipts,
                &claim,
                uncertain,
                &typed_agent,
                false,
                Some(f.code),
                Some(f.message),
                None,
                draft_opt,
                box_opt,
                false,
                None,
            );
        }

        if let Some((ref key, _)) = claim {
            self.receipts.submitting.remove(key);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_queued_submit<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        frame: &SubmitFrame,
        mode: DeliveryMode,
        agent_only: bool,
        arrived_at: u64,
        lease: PendingLease,
        child: Option<&PendingAcpChild>,
        uncertain: &mut bool,
        typed_agent: &mut Option<String>,
    ) -> SubmitReply {
        let res: Result<SubmitReply, PendingQueueError> = (|| {
            if let Some(expected_child) = child
                && host.acp_for_pane(&frame.pane_id).as_ref() != Some(expected_child)
            {
                return Err(PendingQueueError::from_fault(target_changed_fault()));
            }
            let text = pending_text(&frame.text)?;
            let mark = self.pending.mark(&frame.pane_id);
            let accept_waiting_card = host.agents_reported_capability()
                || mode == DeliveryMode::Hold
                || host.card_waiting(&frame.pane_id);

            let mut context = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                pending_context(
                    &mut adapter,
                    client,
                    &frame.pane_id,
                    &lease,
                    None,
                    PendingContextOptions {
                        pasted: false,
                        agent_only: false,
                        accept_waiting_card,
                    },
                )?
            };
            if let Some(expected_child) = child {
                let expected_session =
                    format!("acp:{}:{}", expected_child.id, expected_child.session);
                if context.identity.session.as_deref() != Some(expected_session.as_str()) {
                    return Err(PendingQueueError::from_fault(target_changed_fault()));
                }
            }
            let no_pi_session = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                pin_pi_session(&mut adapter, &frame.pane_id, &mut context.identity)
            };
            if host.now_ms().saturating_sub(arrived_at) > self.config.submit_deadline_ms {
                return Err(PendingQueueError::herdr(
                    "submit_timeout",
                    "This pending message waited too long; nothing was typed",
                ));
            }
            if agent_only && !context.agent_in_front {
                return Err(PendingQueueError::from_fault(agent_not_ready_fault()));
            }
            let held = host.queue_held(&frame.pane_id, false);
            let card_blocked = context.card_blocked || host.card_waiting(&frame.pane_id);
            let mut waited = false;

            if !context.working && !held && !card_blocked {
                if context.identity.agent.is_none() {
                    return Err(PendingQueueError::from_fault(agent_not_ready_fault()));
                }
                let omp_typed = self.waits.omp_tracker.typed_while_omp_started(
                    host.now_ms(),
                    host.typed_into(&frame.pane_id),
                    &frame.pane_id,
                );
                if no_pi_session.is_none()
                    && mode != DeliveryMode::Hold
                    && !self.pending.waiting(&frame.pane_id)
                    && !omp_typed
                {
                    let sending_at = format_iso_utc_ms(i64::try_from(host.now_ms()).unwrap_or(0));
                    let rkey = resume_key(
                        host.client_device_id(client).as_deref(),
                        host.client_receipt_resume_id(client, &frame.pane_id)
                            .as_deref(),
                    );
                    let mut req = DispatchRequest {
                        owner: client,
                        resume_key: rkey,
                        pane_id: frame.pane_id.clone(),
                        text: text.clone(),
                        lease: lease.clone(),
                        identity: context.identity.clone(),
                        automatic: false,
                        arrived_at,
                        interrupt_working_codex: false,
                        request_id: frame.id,
                        agent_only,
                        queued: true,
                        native_item_id: None,
                    };
                    let mut cbs = TypedAtOnceCallbacks {
                        pane_id: frame.pane_id.clone(),
                        uncertain: false,
                    };
                    let mut adapter = ControllerHost::new(
                        host,
                        &self.leases,
                        &mut self.codex_turn_waits,
                        &self.clock_now,
                        &self.clock_elapsed,
                    );
                    let mut typed = dispatch_pending_text(
                        &mut adapter,
                        &mut self.pending,
                        &mut self.pi_tracker,
                        &mut self.codex_tracker,
                        &mut self.waits.omp_tracker,
                        &self.config,
                        &mut req,
                        &mut cbs,
                    );
                    let _ = adapter;
                    if cbs.uncertain {
                        *uncertain = true;
                    }
                    self.flush_updates(host);
                    if typed.ok {
                        *typed_agent = context.identity.agent.clone();
                        typed.sending_at = Some(sending_at);
                        return Ok(typed);
                    }
                    if typed.code.as_deref() != Some("pending_wait") {
                        return Ok(typed);
                    }
                    waited = true;
                }
            }

            if !waited {
                let status = if held && !context.working {
                    AgentStatus::Working
                } else {
                    to_pending_status(context.pane.agent_status.clone())
                };
                self.pending.observe(&frame.pane_id, status, mark);
            }
            let hold_row = mode == DeliveryMode::Hold || (card_blocked && !context.working);
            self.sync_clock(host);
            let item = self
                .pending
                .enqueue(
                    PendingOwner::Client(client),
                    &frame.pane_id,
                    frame.id,
                    text,
                    Some(lease.clone()),
                    context.identity,
                    hold_row,
                    agent_only,
                    no_pi_session,
                )?
                .clone();

            if self
                .leases
                .authorize(host, client, &frame.pane_id, &lease)
                .is_err()
            {
                self.pending
                    .hold(&PendingOwner::Client(client), Some(&frame.pane_id), None);
            }
            if self.waits.omp_tracker.typed_while_omp_started(
                host.now_ms(),
                host.typed_into(&frame.pane_id),
                &frame.pane_id,
            ) {
                self.pending
                    .hold_queued(&frame.pane_id, typed_while_waiting_fault());
            }
            self.flush_updates(host);

            let final_msg = self
                .pending
                .get(
                    &PendingOwner::Client(client),
                    &frame.pane_id,
                    &item.message.id,
                )
                .map(|r| r.message.clone())
                .unwrap_or(item.message);
            let mut rep = SubmitReply::ok();
            rep.pending = Some(final_msg);
            Ok(rep)
        })();

        match res {
            Ok(r) => r,
            Err(err) => {
                let f = Self::fault_from_error(host, &err);
                SubmitReply::err(f.code, f.message)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_immediate_core<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        frame: &SubmitFrame,
        framed: &(String, String),
        agent_only: bool,
        arrived_at: u64,
        child: Option<&PendingAcpChild>,
        sending_at: &mut Option<String>,
        uncertain: &mut bool,
        typed_agent: &mut Option<String>,
    ) -> Result<(), PendingQueueError> {
        host.authorize_socket(client)?;
        if let Some(expected_child) = child {
            let lease = self.leases.acquire(host, client, &frame.pane_id)?;
            if host.acp_for_pane(&frame.pane_id).as_ref() != Some(expected_child) {
                return Err(PendingQueueError::from_fault(target_changed_fault()));
            }
            let context = {
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                pending_context(
                    &mut adapter,
                    client,
                    &frame.pane_id,
                    &lease,
                    None,
                    PendingContextOptions::default(),
                )?
            };
            let mut req = DispatchRequest {
                owner: client,
                resume_key: None,
                pane_id: frame.pane_id.clone(),
                text: framed.0.clone(),
                lease,
                identity: context.identity,
                automatic: false,
                arrived_at,
                interrupt_working_codex: false,
                request_id: 0,
                agent_only: false,
                queued: false,
                native_item_id: None,
            };
            let mut noop = ovis_pending_queue::NoopDispatchCallbacks;
            let mut adapter = ControllerHost::new(
                host,
                &self.leases,
                &mut self.codex_turn_waits,
                &self.clock_now,
                &self.clock_elapsed,
            );
            let answer = dispatch_pending_text(
                &mut adapter,
                &mut self.pending,
                &mut self.pi_tracker,
                &mut self.codex_tracker,
                &mut self.waits.omp_tracker,
                &self.config,
                &mut req,
                &mut noop,
            );
            let _ = adapter;
            if !answer.ok {
                return Err(PendingQueueError::herdr(
                    answer.code.unwrap_or_else(|| "submit_changed".to_owned()),
                    answer
                        .message
                        .unwrap_or_else(|| "Delivery could not be confirmed".to_owned()),
                ));
            }
            return Ok(());
        }

        let current = if frame.typed == Some(true) {
            None
        } else {
            let mut adapter = ControllerHost::new(
                host,
                &self.leases,
                &mut self.codex_turn_waits,
                &self.clock_now,
                &self.clock_elapsed,
            );
            Some(current_identity(&mut adapter, &frame.pane_id, None, None)?)
        };

        if agent_only
            && current
                .as_ref()
                .is_none_or(|c| !agent_runs(&c.identity, c.recognized))
        {
            return Err(PendingQueueError::from_fault(agent_not_ready_fault()));
        }

        let pi_identity = current.as_ref().and_then(|c| {
            let cmds = host.pi_commands(&frame.pane_id);
            if c.identity.agent.as_deref() == Some("pi")
                && pi_runs_command(&framed.0, cmds.as_deref().unwrap_or(&[]))
            {
                None
            } else {
                Some(c.identity.clone())
            }
        });

        let mut reservation = match pi_identity.as_ref() {
            Some(id) => self.pi_tracker.reserve(client, id)?,
            None => None,
        };

        let outcome = (|| -> Result<(), PendingQueueError> {
            let receipt_text = pi_identity
                .as_ref()
                .and_then(|id| PiReceiptTracker::receipt_text(id, &framed.0));
            let pi_anchor = match pi_identity.as_ref() {
                Some(id) => {
                    let mut adapter = ControllerHost::new(
                        host,
                        &self.leases,
                        &mut self.codex_turn_waits,
                        &self.clock_now,
                        &self.clock_elapsed,
                    );
                    PiReceiptTracker::prepare_receipt(&mut adapter, &frame.pane_id, id)
                        .unwrap_or(None)
                }
                None => None,
            };
            *sending_at = Some(format_iso_utc_ms(i64::try_from(host.now_ms()).unwrap_or(0)));
            *typed_agent = current.as_ref().and_then(|c| c.pane.agent.clone());

            let confirmation = self
                .draft_confirmations
                .get(&client)
                .and_then(|m| m.get(&frame.pane_id))
                .cloned();
            let mut after_write = || {
                *uncertain = true;
            };
            let imm = host.submit_immediate(
                ImmediateSubmitRequest {
                    client_id: client,
                    pane_id: &frame.pane_id,
                    text: &framed.0,
                    payload: &framed.1,
                    arrived_at,
                    typed: frame.typed == Some(true),
                    clear_draft: frame.clear_draft.as_deref(),
                    draft_confirmation: confirmation.as_ref(),
                    send_anyway: frame.send_anyway == Some(true),
                    agent_only,
                    is_resend: frame.resend_id.is_some(),
                },
                &mut after_write,
            )?;
            if imm.after_write_failure {
                *uncertain = true;
            }
            if let Some(turn_token) = imm.codex_turn_token {
                self.behind_codex_turn(&frame.pane_id, turn_token);
            }
            if let (Some(id), Some(rt)) = (pi_identity.as_ref(), receipt_text.as_deref()) {
                let cmds = host.pi_commands(&frame.pane_id);
                let is_template =
                    current.is_some() && pi_lists_template(&framed.0, cmds.as_deref());
                let rkey = resume_key(
                    host.client_device_id(client).as_deref(),
                    host.client_receipt_resume_id(client, &frame.pane_id)
                        .as_deref(),
                );
                let mut adapter = ControllerHost::new(
                    host,
                    &self.leases,
                    &mut self.codex_turn_waits,
                    &self.clock_now,
                    &self.clock_elapsed,
                );
                let _ = self.pi_tracker.record_typed(
                    &mut adapter,
                    client,
                    rkey,
                    &frame.pane_id,
                    frame.id,
                    rt,
                    id,
                    pi_anchor,
                    reservation.as_mut(),
                    is_template,
                );
                let _ = adapter;
                self.publish_pi(host, &frame.pane_id, None);
                self.reconcile_pi_deliveries(host, &frame.pane_id);
            }
            Ok(())
        })();

        self.pi_tracker.release(reservation.as_mut());
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn run_resend_submit<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        frame: &SubmitFrame,
        framed: &(String, String),
        id: &str,
        pane: &str,
        key: Option<&str>,
        hash: &str,
        agent_only: bool,
        arrived_at: u64,
        child: Option<&PendingAcpChild>,
        typed_now: &mut bool,
        sending_at: &mut Option<String>,
        uncertain: &mut bool,
        typed_agent: &mut Option<String>,
    ) -> SubmitReply {
        if let Some(ref state_dir) = self.config.state_dir {
            match CodexDeliveryTracker::check_consumed_replay(
                Path::new(state_dir),
                id,
                pane,
                &framed.0,
            ) {
                Ok(ConsumedReplay::Same) => return SubmitReply::ok(),
                Ok(ConsumedReplay::Different) => {
                    return SubmitReply::err(
                        "invalid_submit_id",
                        "This resend id already belongs to another message",
                    );
                }
                Ok(ConsumedReplay::Unknown) => {}
                Err(_) => {
                    return SubmitReply::err(
                        "pending_uncertain",
                        "The saved delivery record could not be read. Check the terminal before sending again.",
                    );
                }
            }
        }

        if self
            .receipts
            .completed
            .iter()
            .any(|e| e.id == id && e.outcome == CompletedOutcome::Sending)
        {
            return SubmitReply::err("pending_busy", "This message is already being sent");
        }
        if self.receipts.completed.iter().any(|e| {
            e.id == id
                && matches!(
                    e.outcome,
                    CompletedOutcome::Sent | CompletedOutcome::Consumed
                )
                && e.pane_id == pane
                && e.hash.as_deref().is_none_or(|h| h == hash)
        }) {
            return SubmitReply::ok();
        }
        if self
            .receipts
            .completed
            .iter()
            .any(|e| e.id == id && e.outcome == CompletedOutcome::Uncertain && e.pane_id == pane)
        {
            return SubmitReply::err(
                "pending_uncertain",
                "Check the terminal before sending this message again",
            );
        }

        let held_pos = key.and_then(|k| {
            self.receipts.completed.iter().position(|e| {
                e.id == id && e.outcome == CompletedOutcome::Held && e.pane_id == pane && e.key == k
            })
        });
        let held = held_pos.map(|pos| self.receipts.completed.remove(pos));
        let claim_key = held
            .as_ref()
            .map(|h| h.key.clone())
            .or_else(|| key.map(str::to_owned))
            .unwrap_or_default();
        let claim_at = host.elapsed_ms();
        self.receipts.completed.push(CompletedEntry {
            pane_id: pane.to_owned(),
            key: claim_key.clone(),
            id: id.to_owned(),
            outcome: CompletedOutcome::Sending,
            at_elapsed: claim_at,
            hash: None,
            gone: false,
        });

        let generation = u64::try_from(frame.resend_generation.unwrap_or(0)).unwrap_or(0);
        self.sync_clock(host);

        let resend_start = match self.pending.begin_resend(pane, id, hash, generation) {
            Ok(start) => start,
            Err(err) => {
                let claim_entry = self.remove_sending_claim(id, claim_at);
                if let Some(h) = held {
                    self.restore_held_receipt(h, claim_entry);
                }
                return SubmitReply::err(err.code, err.message);
            }
        };

        let sent = match resend_start {
            ovis_pending_queue::ResendStart::Immediate(reply) => {
                if reply.ok {
                    SubmitReply::ok()
                } else {
                    SubmitReply::err(
                        reply.code.unwrap_or_default(),
                        reply.message.unwrap_or_default(),
                    )
                }
            }
            ovis_pending_queue::ResendStart::InFlight(_) => {
                SubmitReply::err("pending_busy", "This message is already being sent")
            }
            ovis_pending_queue::ResendStart::Failed => SubmitReply::err(
                "pending_uncertain",
                "Check the terminal before sending this message again",
            ),
            ovis_pending_queue::ResendStart::Started(handle) => {
                let dispatch_reply = match self.dispatch_immediate_core(
                    host,
                    client,
                    frame,
                    framed,
                    agent_only,
                    arrived_at,
                    child,
                    sending_at,
                    uncertain,
                    typed_agent,
                ) {
                    Ok(()) => {
                        *typed_now = true;
                        ovis_pending_queue::HeldCopyReply::ok()
                    }
                    Err(err) => {
                        let f = Self::fault_from_error(host, &err);
                        ovis_pending_queue::HeldCopyReply::err(f.code, Some(f.message))
                    }
                };
                self.sync_clock(host);
                let final_reply = self
                    .pending
                    .complete_resend(&handle, dispatch_reply, |code| !submit_not_typed(code));
                if final_reply.ok {
                    SubmitReply::ok()
                } else {
                    SubmitReply::err(
                        final_reply.code.unwrap_or_default(),
                        final_reply.message.unwrap_or_default(),
                    )
                }
            }
        };

        let claim_entry = self.remove_sending_claim(id, claim_at);
        let now_pane = claim_entry
            .as_ref()
            .map(|c| c.pane_id.clone())
            .unwrap_or_else(|| pane.to_owned());

        if sent.ok && (*typed_now || held.is_some()) {
            if !self
                .receipts
                .completed
                .iter()
                .any(|e| e.id == id && e.outcome == CompletedOutcome::Sent && e.pane_id == now_pane)
            {
                self.receipts.completed.push(CompletedEntry {
                    pane_id: now_pane.clone(),
                    key: claim_key,
                    id: id.to_owned(),
                    outcome: CompletedOutcome::Sent,
                    at_elapsed: host.elapsed_ms(),
                    hash: Some(hash.to_owned()),
                    gone: false,
                });
            }
            if let Some(ref h) = held {
                ReceiptLedger::push_resumed(
                    host,
                    client,
                    &now_pane,
                    &h.key,
                    &ResumePart::Removed(vec![PendingRemovalFrame {
                        id: id.to_owned(),
                        outcome: RemovalOutcome::Sent,
                        resumed: Some(true),
                    }]),
                );
            }
        } else if !sent.ok && submit_not_typed(sent.code.as_deref().unwrap_or("")) {
            if let Some(h) = held {
                self.restore_held_receipt(h, claim_entry);
            }
        } else if !sent.ok
            && !self.receipts.completed.iter().any(|e| {
                e.id == id && e.outcome == CompletedOutcome::Uncertain && e.pane_id == now_pane
            })
        {
            self.receipts.completed.push(CompletedEntry {
                pane_id: now_pane,
                key: claim_key,
                id: id.to_owned(),
                outcome: CompletedOutcome::Uncertain,
                at_elapsed: host.elapsed_ms(),
                hash: None,
                gone: false,
            });
        }
        self.receipts.prune(host, &mut self.pi_tracker);
        sent
    }

    fn remove_sending_claim(&mut self, id: &str, claim_at: u64) -> Option<CompletedEntry> {
        let pos = self.receipts.completed.iter().position(|e| {
            e.id == id && e.outcome == CompletedOutcome::Sending && e.at_elapsed == claim_at
        })?;
        Some(self.receipts.completed.remove(pos))
    }

    fn restore_held_receipt(
        &mut self,
        mut held: CompletedEntry,
        claim_entry: Option<CompletedEntry>,
    ) {
        if claim_entry.as_ref().is_some_and(|c| c.gone) {
            return;
        }
        if self
            .receipts
            .completed
            .iter()
            .any(|e| e.id == held.id && e.outcome == CompletedOutcome::Held)
        {
            return;
        }
        if let Some(c) = claim_entry {
            held.pane_id = c.pane_id;
        }
        let back = self
            .receipts
            .completed
            .iter()
            .position(|e| e.at_elapsed > held.at_elapsed);
        match back {
            Some(pos) => self.receipts.completed.insert(pos, held),
            None => self.receipts.completed.push(held),
        }
    }

    /// Handles an incoming `pending-action` frame (`pendingFrames["pending-action"]`).
    #[allow(clippy::too_many_lines)]
    pub fn handle_pending_action<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        client: ClientId,
        frame: &PendingActionFrame,
    ) {
        self.sync_clock(host);
        let launch_code = launch_gone_fault().code;
        let target_code = target_changed_fault().code;

        let emit_result = |host: &mut H, mut reply: SubmitReply| {
            if reply.code.as_deref() == Some(launch_code.as_str())
                && frame.launch_ended != Some(true)
            {
                reply.code = Some(target_code.clone());
            }
            host.send_frame(
                client,
                PendingServerFrame::PendingResult {
                    id: frame.id,
                    pane_id: frame.pane_id.clone(),
                    pending_id: frame.pending_id.clone(),
                    ok: reply.ok,
                    code: reply.code,
                    message: reply.message,
                    sending_at: reply.sending_at,
                },
            );
        };

        let kind = match validate_pending_action_frame(frame) {
            Ok(k) => k,
            Err((code, msg)) => {
                emit_result(host, SubmitReply::err(code, msg));
                return;
            }
        };

        let arrived_at = host.now_ms();
        let res: Result<SubmitReply, PendingQueueError> = (|| {
            host.authorize_socket(client)?;
            let lease = if kind == PendingActionKind::Steer {
                Some(self.leases.acquire(host, client, &frame.pane_id)?)
            } else {
                None
            };

            let mut marked_id: Option<String> = None;
            if kind == PendingActionKind::Discard {
                let sending = self
                    .pending
                    .get(
                        &PendingOwner::Client(client),
                        &frame.pane_id,
                        &frame.pending_id,
                    )
                    .or_else(|| {
                        if host.is_client_attached(client, &frame.pane_id) {
                            self.pending.get(
                                &FIRST_MESSAGE_OWNER,
                                &frame.pane_id,
                                &frame.pending_id,
                            )
                        } else {
                            None
                        }
                    });
                if let Some(rec) = sending
                    && rec.in_flight
                {
                    marked_id = Some(rec.message.id.clone());
                    self.withdrawn.insert(rec.message.id.clone());
                }
            }

            (|| -> Result<SubmitReply, PendingQueueError> {
                if let Some(ref mid) = marked_id {
                    self.withdrawn.remove(mid);
                }
                host.authorize_socket(client)?;
                if !host.is_present(client) {
                    return Err(PendingQueueError::herdr(
                        "disconnected",
                        "This connection closed",
                    ));
                }

                // Check Pi typed receipt first.
                let has_pi_receipt = host.is_client_attached(client, &frame.pane_id)
                    && self
                        .pi_tracker
                        .typed
                        .get(&frame.pane_id)
                        .is_some_and(|list| {
                            list.iter()
                                .any(|c| c.owner == client && c.message.id == frame.pending_id)
                        });
                if has_pi_receipt {
                    if frame.withdrawal_only == Some(true) {
                        return Ok(SubmitReply::err(
                            "pending_uncertain",
                            "This receipt cannot prove withdrawal",
                        ));
                    }
                    if kind == PendingActionKind::Steer {
                        return Ok(SubmitReply::err(
                            "pending_sent",
                            "This message was already sent to Pi",
                        ));
                    }
                    return Ok(
                        if self.discard_pi_receipt(host, client, &frame.pane_id, &frame.pending_id)
                        {
                            SubmitReply::ok()
                        } else {
                            SubmitReply::err(
                                "pending_busy",
                                "Pi transcript confirmation is still pending",
                            )
                        },
                    );
                }

                let item = self
                    .pending
                    .get(
                        &PendingOwner::Client(client),
                        &frame.pane_id,
                        &frame.pending_id,
                    )
                    .or_else(|| {
                        if host.is_client_attached(client, &frame.pane_id) {
                            self.pending.get(
                                &FIRST_MESSAGE_OWNER,
                                &frame.pane_id,
                                &frame.pending_id,
                            )
                        } else {
                            None
                        }
                    })
                    .cloned();

                let Some(mut item) = item else {
                    return Ok(
                        if self.replay_pending_outcome(
                            host,
                            client,
                            &frame.pane_id,
                            &frame.pending_id,
                        ) {
                            SubmitReply::ok()
                        } else {
                            SubmitReply::err(
                                "pending_not_found",
                                "This pending message does not belong to this connection",
                            )
                        },
                    );
                };

                if kind == PendingActionKind::Discard {
                    let ok = self
                        .pending
                        .discard(&item, frame.withdrawal_only == Some(true));
                    self.flush_updates(host);
                    return Ok(if ok {
                        SubmitReply::ok()
                    } else if item.message.state == PendingState::Uncertain {
                        SubmitReply::err(
                            "pending_uncertain",
                            "Check the terminal before changing this message",
                        )
                    } else {
                        SubmitReply::err("pending_busy", "This message is already being sent")
                    });
                }

                if item.message.state == PendingState::Uncertain {
                    return Ok(SubmitReply::err(
                        "pending_uncertain",
                        "Check the terminal before sending this message again",
                    ));
                }

                let mut dispatched = false;
                let text_hash = sha256_hex(&item.message.text);
                self.sync_clock(host);
                let generation = u64::try_from(frame.resend_generation.unwrap_or(0)).unwrap_or(0);
                let start = match self.pending.begin_resend(
                    &item.pane_id,
                    &item.message.id,
                    &text_hash,
                    generation,
                ) {
                    Ok(s) => s,
                    Err(e) => return Ok(SubmitReply::err(e.code, e.message)),
                };

                let reply = match start {
                    ovis_pending_queue::ResendStart::Immediate(r) => {
                        if r.ok {
                            SubmitReply::ok()
                        } else {
                            SubmitReply::err(
                                r.code.unwrap_or_default(),
                                r.message.unwrap_or_default(),
                            )
                        }
                    }
                    ovis_pending_queue::ResendStart::InFlight(_) => {
                        SubmitReply::err("pending_busy", "This message is already being sent")
                    }
                    ovis_pending_queue::ResendStart::Failed => SubmitReply::err(
                        "pending_uncertain",
                        "Check the terminal before sending this message again",
                    ),
                    ovis_pending_queue::ResendStart::Started(handle) => {
                        let inner_reply = (|| -> Result<SubmitReply, PendingQueueError> {
                            match self.bind_launched(host, &mut item)? {
                                BindOutcome::Wait => {
                                    return Ok(SubmitReply::err(
                                        "input_not_ready",
                                        "The agent started for this message is not up yet",
                                    ));
                                }
                                BindOutcome::Ended => {
                                    let f = launch_gone_fault();
                                    return Ok(SubmitReply::err(f.code, f.message));
                                }
                                BindOutcome::Bound => {}
                            }
                            let no_pi = {
                                let mut adapter = ControllerHost::new(
                                    host,
                                    &self.leases,
                                    &mut self.codex_turn_waits,
                                    &self.clock_now,
                                    &self.clock_elapsed,
                                );
                                pin_pi_session(&mut adapter, &item.pane_id, &mut item.identity)
                            };
                            if let Some(f) = no_pi {
                                return Ok(SubmitReply::err(f.code, f.message));
                            }
                            let Some(ref steer_lease) = lease else {
                                return Ok(SubmitReply::err(
                                    "input_not_ready",
                                    "No lease for steer",
                                ));
                            };
                            {
                                let mut adapter = ControllerHost::new(
                                    host,
                                    &self.leases,
                                    &mut self.codex_turn_waits,
                                    &self.clock_now,
                                    &self.clock_elapsed,
                                );
                                let _ = pending_context(
                                    &mut adapter,
                                    client,
                                    &item.pane_id,
                                    steer_lease,
                                    Some(&mut item.identity),
                                    PendingContextOptions::default(),
                                )?;
                            }
                            if !self.pending.claim(&item, false) {
                                return Ok(SubmitReply::err(
                                    "pending_busy",
                                    "This message is already being sent",
                                ));
                            }
                            self.flush_updates(host);
                            if item.owner.is_client() {
                                item.lease = Some(steer_lease.clone());
                            }
                            dispatched = true;
                            Ok(self.dispatch_pending(
                                host,
                                &item,
                                false,
                                arrived_at,
                                true,
                                Some(client),
                            ))
                        })();

                        let rep = match inner_reply {
                            Ok(r) => r,
                            Err(err) => {
                                let f = Self::fault_from_error(host, &err);
                                SubmitReply::err(f.code, f.message)
                            }
                        };
                        let held_copy_rep = if rep.ok {
                            ovis_pending_queue::HeldCopyReply::ok()
                        } else {
                            ovis_pending_queue::HeldCopyReply::err(
                                rep.code.clone().unwrap_or_default(),
                                Some(rep.message.clone().unwrap_or_default()),
                            )
                        };
                        self.sync_clock(host);
                        let completed = self
                            .pending
                            .complete_resend(&handle, held_copy_rep, |c| c == "submit_changed");
                        if completed.ok {
                            SubmitReply::ok()
                        } else {
                            SubmitReply::err(
                                completed.code.unwrap_or_default(),
                                completed.message.unwrap_or_default(),
                            )
                        }
                    }
                };

                if !dispatched
                    && self
                        .pending
                        .get(
                            &PendingOwner::Client(client),
                            &item.pane_id,
                            &item.message.id,
                        )
                        .is_some()
                    && self.pending.claim(&item, false)
                {
                    let settle_fault = if reply.ok {
                        None
                    } else {
                        Some(Fault::new(
                            reply.code.clone().unwrap_or_default(),
                            reply.message.clone().unwrap_or_default(),
                        ))
                    };
                    let u_mode = if reply.code.as_deref() == Some("submit_changed") {
                        UncertainMode::Uncertain
                    } else {
                        UncertainMode::None
                    };
                    self.pending
                        .settle(&item, settle_fault, u_mode, false, None);
                    self.flush_updates(host);
                }

                if !dispatched
                    && !item.owner.is_client()
                    && matches!(
                        reply.code.as_deref(),
                        Some(c) if c == target_code || c == launch_code
                    )
                {
                    self.pending.rehold(
                        &item,
                        Fault::new(
                            reply.code.clone().unwrap_or_default(),
                            reply.message.clone().unwrap_or_default(),
                        ),
                    );
                    self.flush_updates(host);
                }

                self.taken_with_pane(&item, arrived_at);
                self.flush_updates(host);

                if reply.code.as_deref() == Some("pending_discarded")
                    && self.withdrawn.contains(&item.message.id)
                    && self.pending.discard(&item, false)
                {
                    self.flush_updates(host);
                    return Ok(SubmitReply::ok());
                }
                Ok(reply)
            })()
        })();

        match res {
            Ok(answer) => {
                emit_result(host, answer);
                self.drain_pending(host, &frame.pane_id);
            }
            Err(err) => {
                let f = Self::fault_from_error(host, &err);
                emit_result(host, SubmitReply::err(f.code, f.message));
            }
        }
    }
}

/// Callbacks bridging `dispatch_pending_text` back into `PendingInputs` and wait scheduling.
struct ControllerDispatchCallbacks<'a> {
    item: PendingItem,
    withdrawn: &'a HashSet<String>,
    omp_wait_scheduled: Option<(String, u64)>,
    claude_wait_scheduled: Option<(String, AgentStatus, u64)>,
    uncertain_flag: bool,
}

impl DispatchCallbacks for ControllerDispatchCallbacks<'_> {
    fn is_withdrawn(&self) -> bool {
        self.withdrawn.contains(&self.item.message.id)
    }

    fn on_committing(
        &mut self,
        pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
        working: bool,
        restarting: bool,
        read_mark: Option<u64>,
    ) {
        pending.committing(&self.item, working, restarting, read_mark);
    }

    fn on_waiting(
        &mut self,
        pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
        waiting: Option<PendingWaiting>,
    ) {
        pending.sending_waits_for(&self.item, waiting);
    }

    fn on_uncertain(&mut self) {
        self.uncertain_flag = true;
    }

    fn on_wait_for_omp(&mut self, pane_id: &str, until: u64) {
        self.omp_wait_scheduled = Some((pane_id.to_owned(), until));
    }

    fn on_wait_for_claude_dialog(&mut self, pane_id: &str, before: AgentStatus, mark: u64) {
        self.claude_wait_scheduled = Some((pane_id.to_owned(), before, mark));
    }
}

/// Callbacks for the typed-at-once fast path inside `run_queued_submit`.
struct TypedAtOnceCallbacks {
    pane_id: String,
    uncertain: bool,
}

impl DispatchCallbacks for TypedAtOnceCallbacks {
    fn on_committing(
        &mut self,
        pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
        working: bool,
        _restarting: bool,
        _read_mark: Option<u64>,
    ) {
        pending.typed_at_once(&self.pane_id, working);
    }

    fn on_uncertain(&mut self) {
        self.uncertain = true;
    }
}

/// Thin adapter exposing `&mut H` + `&LeaseTable` as a [`PendingQueueHost`].
/// Sized adapter forwarding a `&mut dyn PendingLeasesHost` into generic helpers that require
/// `Sized` (e.g. [`PendingController::flush_updates`]).
struct DynHost<'a> {
    inner: &'a mut dyn PendingLeasesHost,
}

impl PendingQueueHost for DynHost<'_> {
    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    fn elapsed_ms(&self) -> u64 {
        self.inner.elapsed_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.inner.sleep_ms(ms);
    }

    fn platform(&self) -> &str {
        self.inner.platform()
    }

    fn next_uuid(&mut self) -> String {
        self.inner.next_uuid()
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        self.inner.client_snapshot()
    }

    fn pane_process_info(
        &mut self,
        pane_id: &str,
    ) -> Result<Option<PaneProcessInfo>, HerdrError> {
        self.inner.pane_process_info(pane_id)
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        source: PaneReadSource,
        format: PaneReadFormat,
        lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        self.inner.pane_read(pane_id, source, format, lines)
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.inner.pane_send_text(pane_id, text, guard)
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.inner.pane_send_keys(pane_id, keys, guard)
    }

    fn process_started_at(&mut self, pid: i64) -> Option<i64> {
        self.inner.process_started_at(pid)
    }

    fn authorize_pending(
        &mut self,
        owner: ClientId,
        pane_id: &str,
        lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        self.inner.authorize_pending(owner, pane_id, lease)
    }
}

impl PendingLeasesHost for DynHost<'_> {
    fn all_clients(&self) -> Vec<ClientId> {
        self.inner.all_clients()
    }

    fn has_client(&self, client_id: ClientId) -> bool {
        self.inner.has_client(client_id)
    }

    fn is_closing(&self, client_id: ClientId) -> bool {
        self.inner.is_closing(client_id)
    }

    fn is_present(&self, client_id: ClientId) -> bool {
        self.inner.is_present(client_id)
    }

    fn is_observe_mode(&self, client_id: ClientId) -> bool {
        self.inner.is_observe_mode(client_id)
    }

    fn client_connection_id(&self, client_id: ClientId) -> Option<String> {
        self.inner.client_connection_id(client_id)
    }

    fn client_device_id(&self, client_id: ClientId) -> Option<String> {
        self.inner.client_device_id(client_id)
    }

    fn client_is_bridge(&self, client_id: ClientId) -> bool {
        self.inner.client_is_bridge(client_id)
    }

    fn client_managed_receipts(&self, client_id: ClientId) -> bool {
        self.inner.client_managed_receipts(client_id)
    }

    fn client_command_browser(&self, client_id: ClientId) -> Option<String> {
        self.inner.client_command_browser(client_id)
    }

    fn is_client_attached(&self, client_id: ClientId, pane_id: &str) -> bool {
        self.inner.is_client_attached(client_id, pane_id)
    }

    fn client_receipt_resume_id(&self, client_id: ClientId, pane_id: &str) -> Option<String> {
        self.inner.client_receipt_resume_id(client_id, pane_id)
    }

    fn attachment_held(&self, pane_id: &str) -> bool {
        self.inner.attachment_held(pane_id)
    }

    fn sight(&mut self, client_id: ClientId, pane_id: &str) -> SightingSnapshot {
        self.inner.sight(client_id, pane_id)
    }

    fn sighting_facts(&mut self, sighting_id: SightingId) -> ovis_core_terminals::SightingFacts {
        self.inner.sighting_facts(sighting_id)
    }

    fn authorize_socket(&mut self, client_id: ClientId) -> Result<(), PendingQueueError> {
        self.inner.authorize_socket(client_id)
    }

    fn send_frame(&mut self, client_id: ClientId, frame: PendingServerFrame) {
        self.inner.send_frame(client_id, frame);
    }

    fn submit_immediate(
        &mut self,
        req: ImmediateSubmitRequest<'_>,
        on_after_write_failure: &mut dyn FnMut(),
    ) -> Result<ImmediateSubmitResult, PendingQueueError> {
        self.inner.submit_immediate(req, on_after_write_failure)
    }

    fn claude_dialog_closed(&mut self, pane_id: &str) -> Result<bool, PendingQueueError> {
        self.inner.claude_dialog_closed(pane_id)
    }

    fn map_herdr_failure(&self, err: &HerdrError) -> Option<ovis_herdr_client::FailureViewOutput> {
        self.inner.map_herdr_failure(err)
    }

    fn warn_log(&mut self, message: &str) {
        self.inner.warn_log(message);
    }
}

fn normalize_agy_message_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct ControllerHost<'a, H: PendingLeasesHost> {
    host: &'a mut H,
    leases: &'a LeaseTable,
    codex_turn_waits: &'a mut HashMap<(String, u64), TurnWait>,
    clock_now: &'a Rc<Cell<i64>>,
    clock_elapsed: &'a Rc<Cell<i64>>,
}

impl<'a, H: PendingLeasesHost> ControllerHost<'a, H> {
    fn new(
        host: &'a mut H,
        leases: &'a LeaseTable,
        codex_turn_waits: &'a mut HashMap<(String, u64), TurnWait>,
        clock_now: &'a Rc<Cell<i64>>,
        clock_elapsed: &'a Rc<Cell<i64>>,
    ) -> Self {
        Self {
            host,
            leases,
            codex_turn_waits,
            clock_now,
            clock_elapsed,
        }
    }

    fn sync(&self) {
        self.clock_now
            .set(i64::try_from(self.host.now_ms()).unwrap_or(i64::MAX));
        self.clock_elapsed
            .set(i64::try_from(self.host.elapsed_ms()).unwrap_or(i64::MAX));
    }
}

impl<H: PendingLeasesHost> PendingQueueHost for ControllerHost<'_, H> {
    fn now_ms(&self) -> u64 {
        self.host.now_ms()
    }

    fn elapsed_ms(&self) -> u64 {
        self.host.elapsed_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.host.sleep_ms(ms);
        self.sync();
    }

    fn platform(&self) -> &str {
        self.host.platform()
    }

    fn next_uuid(&mut self) -> String {
        self.host.next_uuid()
    }

    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError> {
        self.host.client_snapshot()
    }

    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.host.pane_get(pane_id)
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        self.host.pane_process_info(pane_id)
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        source: PaneReadSource,
        format: PaneReadFormat,
        lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        self.host.pane_read(pane_id, source, format, lines)
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.host.pane_send_text(pane_id, text, guard)
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.host.pane_send_keys(pane_id, keys, guard)
    }

    fn process_started_at(&mut self, pid: i64) -> Option<i64> {
        self.host.process_started_at(pid)
    }

    fn authorize_pending(
        &mut self,
        owner: ClientId,
        pane_id: &str,
        lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        self.leases.authorize(self.host, owner, pane_id, lease)?;
        self.host.authorize_pending(owner, pane_id, lease)
    }

    fn acp_for_pane(&self, pane_id: &str) -> Option<PendingAcpChild> {
        self.host.acp_for_pane(pane_id)
    }

    fn acp_submit(&mut self, pane_id: &str, text: &str) -> Result<(), HerdrError> {
        self.host.acp_submit(pane_id, text)
    }

    fn claude_foreground_session(
        &mut self,
        foreground: &[PaneProcessInfoProcess],
    ) -> Option<String> {
        self.host.claude_foreground_session(foreground)
    }

    fn claude_held_candidate(&self, pane_id: &str) -> Option<String> {
        self.host.claude_held_candidate(pane_id)
    }

    fn claude_held_is_grey(
        &mut self,
        pane_id: &str,
        prompt: &ovis_dialogs_core::shared::ParsedPrompt,
    ) -> bool {
        self.host.claude_held_is_grey(pane_id, prompt)
    }

    fn free_claude_box(
        &mut self,
        pane_id: &str,
        working: bool,
        deadline_ms: u64,
        queued: bool,
    ) -> Result<(), PendingQueueError> {
        self.host
            .free_claude_box(pane_id, working, deadline_ms, queued)
    }

    fn free_agent_input(
        &mut self,
        pane_id: &str,
        agent: Option<&str>,
        identity: &PendingIdentity,
    ) -> Result<(), PendingQueueError> {
        self.host.free_agent_input(pane_id, agent, identity)
    }

    fn queue_held(&mut self, pane_id: &str, fresh: bool) -> bool {
        self.host.queue_held(pane_id, fresh)
    }

    fn card_waiting(&self, pane_id: &str) -> bool {
        self.host.card_waiting(pane_id)
    }

    fn last_typed_ms(&self, pane_id: &str) -> u64 {
        self.host.last_typed_ms(pane_id)
    }

    fn typed_into(&self, pane_id: &str) -> u64 {
        self.host.typed_into(pane_id)
    }

    fn agents_reported_capability(&self) -> bool {
        self.host.agents_reported_capability()
    }

    fn pi_commands(&self, pane_id: &str) -> Option<Vec<ovis_outcome::SlashCommand>> {
        self.host.pi_commands(pane_id)
    }

    fn omp_starting_until(
        &mut self,
        pane_id: &str,
        pane: &ComposerPane,
    ) -> Result<Option<u64>, PendingQueueError> {
        self.host.omp_starting_until(pane_id, pane)
    }

    fn until_omp_reported(
        &mut self,
        pane_id: &str,
        pane: &ComposerPane,
        on_waiting: &mut dyn FnMut(),
        check: &mut dyn FnMut() -> Result<(), PendingQueueError>,
    ) -> Result<ComposerPane, PendingQueueError> {
        self.host
            .until_omp_reported(pane_id, pane, on_waiting, check)
    }

    fn pi_transcript_path(
        &mut self,
        pane_id: &str,
        confirm_extension_session: bool,
    ) -> Option<PiTranscriptLookup> {
        self.host
            .pi_transcript_path(pane_id, confirm_extension_session)
    }

    fn capture_pi_delivery_anchor(
        &mut self,
        path: &str,
        unwritten: bool,
        expected_id: Option<&str>,
    ) -> Option<PiDeliveryAnchor> {
        self.host
            .capture_pi_delivery_anchor(path, unwritten, expected_id)
    }

    fn codex_open_rollout(&mut self, pane_id: &str, cwd: Option<&str>) -> Option<String> {
        self.host.codex_open_rollout(pane_id, cwd)
    }

    fn served_codex_thread_id(&self, pane_id: &str) -> Option<String> {
        self.host.served_codex_thread_id(pane_id)
    }

    fn send_codex_text_as_data(
        &mut self,
        pane: &ComposerPane,
        text: &str,
        client_id: &str,
        before_send: &mut dyn FnMut() -> Result<bool, PendingQueueError>,
    ) -> Result<CodexDataSendResult, PendingQueueError> {
        self.host
            .send_codex_text_as_data(pane, text, client_id, before_send)
    }

    fn codex_steer_target(&self, pane_id: &str, argv: &[String]) -> Option<CodexSteerTarget> {
        self.host.codex_steer_target(pane_id, argv)
    }

    fn codex_steer_send(
        &mut self,
        pane_id: &str,
        target: &CodexSteerTarget,
        text: &str,
        client_id: &str,
        check_pane: &mut dyn FnMut() -> Result<(), PendingQueueError>,
        writing: &mut dyn FnMut() -> Result<(), PendingQueueError>,
    ) -> Result<CodexSteerOutcome, PendingQueueError> {
        self.host
            .codex_steer_send(pane_id, target, text, client_id, check_pane, writing)
    }

    fn opencode_skills_to_type(
        &mut self,
        pane: &ComposerPane,
        command: Option<ovis_outcome::CommandSend>,
        text: &str,
        screen: &str,
    ) -> OpenCodeSkillPlan {
        self.host
            .opencode_skills_to_type(pane, command, text, screen)
    }

    fn opencode_type_with_skills(
        &mut self,
        pane_id: &str,
        text: &str,
        skills: &[String],
        typing: &mut dyn FnMut() -> bool,
        on_wrote: &mut dyn FnMut(),
        revalidate: &mut dyn FnMut() -> Result<(), PendingQueueError>,
        before_key: &mut dyn FnMut(&str) -> Result<(), PendingQueueError>,
    ) -> Result<OpenCodeSkillTypeResult, PendingQueueError> {
        self.host.opencode_type_with_skills(
            pane_id, text, skills, typing, on_wrote, revalidate, before_key,
        )
    }

    fn start_opencode_watch(
        &mut self,
        pane: &ComposerPane,
        command: Option<&ovis_outcome::CommandSend>,
    ) -> Option<u64> {
        self.host.start_opencode_watch(pane, command)
    }

    fn commit_opencode_watch(
        &mut self,
        watch_id: u64,
        command: &ovis_outcome::CommandSend,
        prompt: &[ovis_grok_omp_acp_readers::opencode_skill_attach::PromptPiece],
        attached: &[String],
    ) {
        self.host
            .commit_opencode_watch(watch_id, command, prompt, attached);
    }

    fn cancel_opencode_watch(&mut self, watch_id: u64) {
        self.host.cancel_opencode_watch(watch_id);
    }

    fn note_submitted(
        &mut self,
        pane_id: &str,
        text: &str,
        command: Option<&ovis_outcome::CommandSend>,
        at: u64,
    ) {
        self.host.note_submitted(pane_id, text, command, at);
    }

    fn chat_sent_through_fap(
        &mut self,
        pane_id: &str,
        agent: &str,
        text: &str,
        device_id: &str,
        at: u64,
    ) -> Option<FapTurnInfo> {
        self.host
            .chat_sent_through_fap(pane_id, agent, text, device_id, at)
    }

    fn register_codex_turn_wait(&mut self, pane_id: &str, turn_token: u64, wait: TurnWait) {
        self.codex_turn_waits
            .insert((pane_id.to_owned(), turn_token), wait);
    }
}

/// Suppress unused-import warnings on `InputDraftError` / `PaneAgentStatus` if needed.
#[allow(dead_code)]
fn _type_anchors(_: Option<InputDraftError>, _: Option<PaneAgentStatus>) {}
