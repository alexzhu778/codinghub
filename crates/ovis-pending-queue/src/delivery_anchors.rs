//! Pi & Codex delivery anchor tracking, receipt reconciliation, and consumed replay
//! (`prepareCodexReceipt`, `reconcileCodexDeliveries`, `preparePiReceipt`, `recordPiTyped`,
//! `reconcilePiDeliveries`, `discardPiReceipt`, `codexConsumedReplay` from `server/core/pending.ts`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use ovis_core_composer_input::{ClientId, close_mention, model_switch_text, pending_text};
use ovis_launch_process_utils::codex_consumed::{
    ConsumedReplay, codex_consumed_replay, remember_codex_consumed,
};
use ovis_pi_codex_readers::codex_delivery::{
    CodexDeliveries, CodexDeliveryAnchor, capture_codex_delivery,
};
use ovis_pi_codex_readers::pi_delivery::{
    PiDeliveryAnchor, PiDeliveryCandidate, PiDeliveryMatcher, PiReceiptCapacity,
    PiReceiptReservation, pi_record_text,
};
use ovis_pi_omp_stores::pi::pi_unwritten_header_id;
use pending_input::time::format_iso_utc_ms;
use pending_input::{
    Fault, PendingIdentity, PendingMessage, PendingState, RemovalOutcome, same_pending_identity,
};

use crate::birth_guard::current_identity;
use crate::error::PendingQueueError;
use crate::host::{PendingQueueHost, PiTranscriptLookup};

/// Retention window for Pi presentation receipts and completed outcomes (`PI_RESUME_MS`: 10 min).
pub const PI_RESUME_MS: u64 = 10 * 60 * 1000;

/// Maximum retained Pi presentation receipts / completed entries (`PI_RESUME_LIMIT`: 1024).
pub const PI_RESUME_LIMIT: usize = 1024;

/// A typed Pi receipt waiting for durable JSONL transcript confirmation (`PiTypedReceipt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiTypedReceipt {
    pub owner: ClientId,
    pub resume_key: Option<String>,
    pub message: PendingMessage,
    pub match_text: String,
    pub template: bool,
    pub identity: PendingIdentity,
    pub anchor: Option<PiDeliveryAnchor>,
    pub holds_slot: bool,
}

/// Completed Pi receipt entry for browser resume replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiCompletedEntry {
    pub pane_id: String,
    pub key: String,
    pub id: String,
    pub at: u64,
}

/// Removal event emitted when Pi receipts are consumed or discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiRemovalNotice {
    pub owner: ClientId,
    pub id: String,
    pub outcome: RemovalOutcome,
}

/// Failure reason for `fail_pi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiFailReason {
    Changed,
    Budget,
    Ambiguous,
}

/// Tracks typed Pi receipts, capacity reservations, and transcript reconciliation.
#[derive(Debug)]
pub struct PiReceiptTracker {
    pub capacity: PiReceiptCapacity<ClientId>,
    pub typed: HashMap<String, Vec<PiTypedReceipt>>,
    pub consumed_entries: HashMap<String, HashSet<String>>,
    pub completed: Vec<PiCompletedEntry>,
    matcher: PiDeliveryMatcher,
}

impl PiReceiptTracker {
    /// Creates a new Pi receipt tracker with the given per-owner capacity limit.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            capacity: PiReceiptCapacity::new(limit),
            typed: HashMap::new(),
            consumed_entries: HashMap::new(),
            completed: Vec::new(),
            matcher: PiDeliveryMatcher::new(),
        }
    }

    /// Reserves a Pi receipt slot for `owner` if `identity.agent == "pi"`.
    ///
    /// # Errors
    /// Returns `pending_limit` when `owner` is already at capacity.
    pub fn reserve(
        &mut self,
        owner: ClientId,
        identity: &PendingIdentity,
    ) -> Result<Option<PiReceiptReservation<ClientId>>, PendingQueueError> {
        if identity.agent.as_deref() != Some("pi") {
            return Ok(None);
        }
        self.capacity.reserve(owner).map(Some).ok_or_else(|| {
            PendingQueueError::herdr(
                "pending_limit",
                "Too many Pi transcript receipts are still waiting; dismiss one before sending more",
            )
        })
    }

    /// Releases an unused reservation.
    pub fn release(&mut self, reservation: Option<&mut PiReceiptReservation<ClientId>>) {
        self.capacity.release(reservation);
    }

    /// Computes the normalized receipt text for a Pi submission (`piReceiptText`).
    #[must_use]
    pub fn receipt_text(identity: &PendingIdentity, text: &str) -> Option<String> {
        if identity.agent.as_deref() != Some("pi") {
            return None;
        }
        let switched = model_switch_text(identity.agent.as_deref(), text);
        let cleaned = pending_text(&switched).ok()?;
        Some(close_mention(&cleaned))
    }

    /// Captures a Pi delivery anchor before pressing Enter (`preparePiReceipt`).
    pub fn prepare_receipt<H: PendingQueueHost>(
        host: &mut H,
        pane_id: &str,
        identity: &PendingIdentity,
    ) -> Option<Option<PiDeliveryAnchor>> {
        if identity.agent.as_deref() != Some("pi") {
            return None;
        }
        let Some(found) = host.pi_transcript_path(pane_id, false) else {
            return Some(None);
        };
        match found {
            PiTranscriptLookup::Existing { path, .. } => {
                Some(host.capture_pi_delivery_anchor(&path, false, None))
            }
            PiTranscriptLookup::Unwritten { path } => {
                let expected = pi_unwritten_header_id(&path)?;
                Some(host.capture_pi_delivery_anchor(&path, true, Some(&expected)))
            }
        }
    }

    /// Returns cloned pending messages for `(pane_id, owner)`.
    #[must_use]
    pub fn messages(&self, pane_id: &str, owner: ClientId) -> Vec<PendingMessage> {
        self.typed
            .get(pane_id)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item.owner == owner)
                    .map(|item| item.message.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Records a typed Pi receipt after Enter was committed (`recordPiTyped`).
    ///
    /// Returns the created receipt ID if recorded, or `None` if capacity retention failed.
    #[allow(clippy::too_many_arguments)]
    pub fn record_typed<H: PendingQueueHost>(
        &mut self,
        host: &mut H,
        owner: ClientId,
        resume_key: Option<String>,
        pane_id: &str,
        request_id: i64,
        text: &str,
        identity: &PendingIdentity,
        anchor: Option<PiDeliveryAnchor>,
        reservation: Option<&mut PiReceiptReservation<ClientId>>,
        template: bool,
    ) -> Option<String> {
        let holds_slot = if anchor.is_none() {
            self.capacity.release(reservation);
            false
        } else {
            if !self.capacity.retain(owner, reservation) {
                return None;
            }
            true
        };
        let id = format!("pi:{}", host.next_uuid());
        let created_at = format_iso_utc_ms(i64::try_from(host.now_ms()).unwrap_or(0));
        let error = if anchor.is_none() {
            Fault::new(
                "transcript_unconfirmed",
                "Pi's exact transcript could not be resolved before Enter",
            )
        } else {
            Fault::new(
                "pi_transcript_pending",
                "Waiting for Pi's durable transcript append",
            )
        };
        let receipt = PiTypedReceipt {
            owner,
            resume_key,
            match_text: pi_record_text(text),
            template,
            identity: identity.clone(),
            anchor,
            holds_slot,
            message: PendingMessage {
                id: id.clone(),
                request_id,
                text: text.to_owned(),
                state: PendingState::Uncertain,
                created_at,
                sending_at: None,
                error: Some(error),
                waiting: None,
                agent_only: None,
            },
        };
        self.typed
            .entry(pane_id.to_owned())
            .or_default()
            .push(receipt);
        Some(id)
    }

    /// Marks matching pending Pi receipts on `pane_id` as failed and releases their slots (`failPi`).
    ///
    /// Returns `true` if any receipt changed state.
    pub fn fail_ids(&mut self, pane_id: &str, ids: &HashSet<String>, reason: PiFailReason) -> bool {
        let Some(items) = self.typed.get_mut(pane_id) else {
            return false;
        };
        let mut changed = false;
        for item in items.iter_mut() {
            let is_pending = item
                .message
                .error
                .as_ref()
                .is_some_and(|e| e.code == "pi_transcript_pending");
            if !is_pending || !item.holds_slot || !ids.contains(&item.message.id) {
                continue;
            }
            item.holds_slot = false;
            self.capacity.remove(&item.owner, 1);
            item.message.error = Some(match reason {
                PiFailReason::Budget => Fault::new(
                    "transcript_unconfirmed",
                    "Pi's transcript exceeded the confirmation budget",
                ),
                PiFailReason::Ambiguous => Fault::new(
                    "transcript_unconfirmed",
                    "Pi's transcript shows the same text submitted before this send",
                ),
                PiFailReason::Changed => Fault::new(
                    "pi_transcript_target_changed",
                    "The Pi terminal or session changed before its transcript append was confirmed",
                ),
            });
            changed = true;
        }
        if changed && !self.has_pending(pane_id) {
            self.consumed_entries.remove(pane_id);
        }
        changed
    }

    /// Marks all pending Pi receipts on `pane_id` as failed (`failPi(paneId, all)`).
    pub fn fail_all(&mut self, pane_id: &str, reason: PiFailReason) -> bool {
        let ids: HashSet<String> = self
            .typed
            .get(pane_id)
            .map(|items| items.iter().map(|i| i.message.id.clone()).collect())
            .unwrap_or_default();
        self.fail_ids(pane_id, &ids, reason)
    }

    /// Returns `true` if `pane_id` still has any receipt in `pi_transcript_pending`.
    #[must_use]
    pub fn has_pending(&self, pane_id: &str) -> bool {
        self.typed.get(pane_id).is_some_and(|items| {
            items.iter().any(|item| {
                item.message
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == "pi_transcript_pending")
            })
        })
    }

    /// Reconciles pending Pi receipts on `pane_id` against the bound JSONL transcript
    /// (`reconcilePiDeliveries` in `server/core/pending.ts`).
    ///
    /// Returns any consumed removal notices so the caller can publish updates.
    pub fn reconcile<H: PendingQueueHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
    ) -> Vec<PiRemovalNotice> {
        if !self.has_pending(pane_id) {
            return Vec::new();
        }
        let active_items: Vec<(String, PendingIdentity, PiDeliveryAnchor, String, bool)> = self
            .typed
            .get(pane_id)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let is_pending = item
                            .message
                            .error
                            .as_ref()
                            .is_some_and(|e| e.code == "pi_transcript_pending");
                        if is_pending && item.holds_slot {
                            item.anchor.clone().map(|anchor| {
                                (
                                    item.message.id.clone(),
                                    item.identity.clone(),
                                    anchor,
                                    item.match_text.clone(),
                                    item.template,
                                )
                            })
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        if active_items.is_empty() {
            return Vec::new();
        }

        let bound_pid = active_items[0].1.process_pid;
        let Ok(current) = current_identity(host, pane_id, bound_pid, None) else {
            return Vec::new();
        };
        let identity = current.identity;

        // Keep waiting if the process birth briefly reads as unknown for the same PID.
        if identity.process_birth.is_none()
            && active_items.iter().any(|(_, item_id, _, _, _)| {
                item_id.process_pid == identity.process_pid && item_id.process_birth.is_some()
            })
        {
            return Vec::new();
        }

        let platform = Some(host.platform());
        let mut same_ids = HashSet::new();
        let mut diff_ids = HashSet::new();
        for (id, item_identity, _, _, _) in &active_items {
            if same_pending_identity(item_identity, &identity, platform) {
                same_ids.insert(id.clone());
            } else {
                diff_ids.insert(id.clone());
            }
        }
        if !diff_ids.is_empty() {
            self.fail_ids(pane_id, &diff_ids, PiFailReason::Changed);
        }
        if same_ids.is_empty() {
            return Vec::new();
        }

        let Some(found) = host.pi_transcript_path(pane_id, false) else {
            return Vec::new();
        };
        let path = found.path().to_owned();
        let mut matching_ids = HashSet::new();
        let mut path_mismatch_ids = HashSet::new();
        for (id, _, anchor, _, _) in &active_items {
            if !same_ids.contains(id) {
                continue;
            }
            if anchor.path == path {
                matching_ids.insert(id.clone());
            } else {
                path_mismatch_ids.insert(id.clone());
            }
        }
        if !path_mismatch_ids.is_empty() {
            self.fail_ids(pane_id, &path_mismatch_ids, PiFailReason::Changed);
        }
        if matching_ids.is_empty() || found.is_unwritten() {
            return Vec::new();
        }

        let candidates: Vec<PiDeliveryCandidate> = active_items
            .iter()
            .filter(|(id, _, _, _, _)| matching_ids.contains(id))
            .map(
                |(id, _, anchor, match_text, template)| PiDeliveryCandidate {
                    id: id.clone(),
                    text: match_text.clone(),
                    template: *template,
                    anchor: anchor.clone(),
                },
            )
            .collect();

        let entries = self.consumed_entries.entry(pane_id.to_owned()).or_default();
        let mut result = self
            .matcher
            .match_deliveries(Path::new(&path), &candidates, entries);
        for _ in 0..4 {
            if !result.retry {
                break;
            }
            host.sleep_ms(25);
            result = self
                .matcher
                .match_deliveries(Path::new(&path), &candidates, entries);
        }
        if result.retry {
            return Vec::new();
        }

        if !result.changed.is_empty() {
            let set: HashSet<String> = result.changed.into_iter().collect();
            self.fail_ids(pane_id, &set, PiFailReason::Changed);
        }
        if !result.unavailable.is_empty() {
            let set: HashSet<String> = result.unavailable.into_iter().collect();
            self.fail_ids(pane_id, &set, PiFailReason::Budget);
        }
        if !result.ambiguous.is_empty() {
            let set: HashSet<String> = result.ambiguous.into_iter().collect();
            self.fail_ids(pane_id, &set, PiFailReason::Ambiguous);
        }
        if result.consumed.is_empty() {
            return Vec::new();
        }

        let consumed_set: HashSet<String> = result.consumed.into_iter().collect();
        let now_ms = host.now_ms();
        let mut notices = Vec::new();
        if let Some(items) = self.typed.get_mut(pane_id) {
            let mut retained = Vec::with_capacity(items.len());
            for mut item in items.drain(..) {
                let is_pending = item
                    .message
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == "pi_transcript_pending");
                if is_pending && item.holds_slot && consumed_set.contains(&item.message.id) {
                    item.holds_slot = false;
                    self.capacity.remove(&item.owner, 1);
                    if let Some(ref key) = item.resume_key {
                        self.completed.push(PiCompletedEntry {
                            pane_id: pane_id.to_owned(),
                            key: key.clone(),
                            id: item.message.id.clone(),
                            at: now_ms,
                        });
                    }
                    notices.push(PiRemovalNotice {
                        owner: item.owner,
                        id: item.message.id,
                        outcome: RemovalOutcome::Consumed,
                    });
                } else {
                    retained.push(item);
                }
            }
            if retained.is_empty() {
                self.typed.remove(pane_id);
            } else {
                *items = retained;
            }
        }
        if !self.has_pending(pane_id) {
            self.consumed_entries.remove(pane_id);
        }
        notices
    }

    /// Discards a non-pending Pi receipt belonging to `(owner, pane_id, id)` (`discardPiReceipt`).
    pub fn discard(&mut self, owner: ClientId, pane_id: &str, id: &str) -> bool {
        let Some(items) = self.typed.get_mut(pane_id) else {
            return false;
        };
        let Some(pos) = items
            .iter()
            .position(|c| c.owner == owner && c.message.id == id)
        else {
            return false;
        };
        if items[pos]
            .message
            .error
            .as_ref()
            .is_some_and(|e| e.code == "pi_transcript_pending")
        {
            return false;
        }
        items.remove(pos);
        if items.is_empty() {
            self.typed.remove(pane_id);
        }
        true
    }
}

/// Entry stored inside [`CodexDeliveries`] for native rollout reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexTypedEntry {
    pub identity: Option<PendingIdentity>,
    pub item_id: Option<String>,
    pub item_text: Option<String>,
}

/// Tracks native Codex rollout delivery anchors and reconciles uncertain sends
/// (`codexTyped`, `prepareCodexReceipt`, `reconcileCodexDeliveries`).
#[derive(Debug, Default)]
pub struct CodexDeliveryTracker {
    pub deliveries: CodexDeliveries<CodexTypedEntry>,
}

impl CodexDeliveryTracker {
    /// Creates an empty Codex delivery tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            deliveries: CodexDeliveries::new(),
        }
    }

    /// Captures a Codex rollout delivery anchor if the pane is running Codex with a known PID
    /// and birth timestamp (`prepareCodexReceipt`).
    pub fn prepare_receipt<H: PendingQueueHost>(
        host: &mut H,
        pane_id: &str,
        identity: &PendingIdentity,
    ) -> Option<CodexDeliveryAnchor> {
        if identity.agent.as_deref() != Some("codex")
            || identity.process_pid.is_none()
            || identity.process_birth.is_none()
        {
            return None;
        }
        let pane = host
            .client_snapshot()
            .ok()?
            .into_iter()
            .find(|c| c.pane_id == pane_id)?;
        let path = host.codex_open_rollout(pane_id, pane.cwd.as_deref())?;
        capture_codex_delivery(Path::new(&path)).ok().flatten()
    }

    /// Registers an uncertain Codex delivery attempt for rollout reconciliation.
    pub fn add(
        &mut self,
        pane_id: &str,
        text: &str,
        anchor: CodexDeliveryAnchor,
        at: i64,
        entry: CodexTypedEntry,
        client_id: &str,
    ) -> bool {
        self.deliveries
            .add(pane_id, text, Some(anchor), at, entry, client_id)
    }

    /// Drops all pending Codex rollout attempts for `pane_id`.
    pub fn invalidate(&mut self, pane_id: &str) {
        self.deliveries.invalidate(pane_id);
    }

    /// Reconciles pending Codex delivery attempts on `pane_id` against the open rollout file
    /// (`reconcileCodexDeliveries`).
    ///
    /// Returns the confirmed [`CodexTypedEntry`] values; for each confirmed item, when
    /// `state_dir` is provided, persists its consumed fingerprint via [`remember_codex_consumed`].
    pub fn reconcile<H: PendingQueueHost>(
        &mut self,
        host: &mut H,
        pane_id: &str,
        state_dir: Option<&Path>,
    ) -> Vec<CodexTypedEntry> {
        if self.deliveries.values(pane_id).is_empty() {
            return Vec::new();
        }
        for attempt in 0..3 {
            let entries: Vec<PendingIdentity> = self
                .deliveries
                .values(pane_id)
                .into_iter()
                .filter_map(|e| e.identity.clone())
                .collect();
            if entries.is_empty() {
                return Vec::new();
            }
            let bound = entries[0].process_pid;
            let platform = host.platform().to_owned();
            let matches = |cur: &crate::host::CurrentIdentityResult| -> bool {
                cur.recognized
                    && entries.iter().all(|id| {
                        id.process_pid.is_some()
                            && id.process_birth.is_some()
                            && cur.identity.process_pid == id.process_pid
                            && cur.identity.process_birth == id.process_birth
                            && same_pending_identity(id, &cur.identity, Some(&platform))
                    })
            };
            let Ok(current) = current_identity(host, pane_id, bound, None) else {
                if attempt == 2 {
                    return Vec::new();
                }
                continue;
            };
            if !matches(&current) {
                self.deliveries.invalidate(pane_id);
                return Vec::new();
            }
            let Some(path) = host.codex_open_rollout(pane_id, current.pane.cwd.as_deref()) else {
                continue;
            };
            let confirmed = self.deliveries.reconcile(
                pane_id,
                Path::new(&path),
                Some(|| {
                    let cur = current_identity(host, pane_id, bound, None)
                        .map_err(|e| ovis_pi_codex_readers::Error::ReadPending(e.to_string()))?;
                    Ok(matches(&cur))
                }),
            );
            match confirmed {
                Ok(receipts) => {
                    if let Some(dir) = state_dir {
                        for entry in &receipts {
                            if let (Some(id), Some(text)) =
                                (entry.item_id.as_deref(), entry.item_text.as_deref())
                            {
                                let _ = remember_codex_consumed(dir, id, pane_id, text);
                            }
                        }
                    }
                    return receipts;
                }
                Err(_) => {
                    if attempt == 2 {
                        return Vec::new();
                    }
                }
            }
        }
        Vec::new()
    }

    /// Checks whether a resend ID was previously confirmed consumed on disk (`codexConsumedReplay`).
    ///
    /// # Errors
    /// Returns `pending_uncertain` if the consumed ledger on disk cannot be read.
    pub fn check_consumed_replay(
        state_dir: &Path,
        id: &str,
        pane_id: &str,
        text: &str,
    ) -> Result<ConsumedReplay, PendingQueueError> {
        codex_consumed_replay(state_dir, id, pane_id, text).map_err(|_| {
            PendingQueueError::herdr(
                "pending_uncertain",
                "The saved delivery record could not be read. Check the terminal before sending again.",
            )
        })
    }
}
