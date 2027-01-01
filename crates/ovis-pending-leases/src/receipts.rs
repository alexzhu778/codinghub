//! Presentation-only receipt ledger, command-key deduplication, held-copy resume proofs,
//! and pane-end / pane-move receipt tracking (`prunePi`, `keepReceipts`, `resumePi`, `heldPart`,
//! `pushResumed`, `commands`, `completed`, `endedPanes`, `firstReceipts` in `server/core/pending.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use ovis_core_composer_input::ClientId;
use ovis_pending_queue::{
    FIRST_MESSAGE_RECEIPTS, Fault, PI_RESUME_LIMIT, PI_RESUME_MS, PendingMessage, PendingState,
    PiReceiptTracker, RemovalOutcome, Removed,
};

use crate::frames::{HeldPart, PendingRemovalFrame, PendingServerFrame};
use crate::host::PendingLeasesHost;

/// Pending-message summary stored inside a [`CommandReceipt`] (never stores text or lease).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPendingSummary {
    pub id: String,
    pub created_at: String,
    pub request_id: i64,
    pub agent_only: Option<bool>,
    pub state: PendingState,
}

/// Command-key deduplication receipt (`CommandReceipt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandReceipt {
    pub hash: String,
    pub at_elapsed: u64,
    pub fault: Option<Fault>,
    pub pending: Option<CommandPendingSummary>,
}

/// Outcome tracked in the monotonic `completed` receipt ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletedOutcome {
    Sent,
    Discarded,
    Consumed,
    Held,
    Uncertain,
    Sending,
}

impl CompletedOutcome {
    /// Converts terminal outcomes (`Sent`, `Discarded`, `Consumed`) to [`RemovalOutcome`].
    #[must_use]
    pub const fn to_removal_outcome(self) -> Option<RemovalOutcome> {
        match self {
            Self::Sent => Some(RemovalOutcome::Sent),
            Self::Discarded => Some(RemovalOutcome::Discarded),
            Self::Consumed => Some(RemovalOutcome::Consumed),
            Self::Held | Self::Uncertain | Self::Sending => None,
        }
    }
}

/// Monotonic-clock entry in `completed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedEntry {
    pub pane_id: String,
    pub key: String,
    pub id: String,
    pub outcome: CompletedOutcome,
    pub at_elapsed: u64,
    pub hash: Option<String>,
    pub gone: bool,
}

/// Payload pushed to successor browser tabs (`pushResumed`).
#[derive(Debug, Clone)]
pub enum ResumePart {
    Removed(Vec<PendingRemovalFrame>),
    Held(HeldPart),
}

/// Parses an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS(.mmm)?Z`) into Unix epoch milliseconds.
#[must_use]
pub fn parse_iso_utc_ms(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date_part, time_part) = s.split_once('T')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, ms_str) = match time_part.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (time_part, None),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let ms: i64 = match ms_str {
        None => 0,
        Some("") => 0,
        Some(m) => {
            let digits: String = m.chars().take(3).collect();
            let mut val: i64 = digits.parse().ok()?;
            for _ in digits.len()..3 {
                val *= 10;
            }
            val
        }
    };
    // Howard Hinnant's civil-from-days inverse algorithm (days since 1970-01-01)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(secs * 1000 + ms)
}

/// Computes the scoped browser/device resume key (`resumeKey` in `server/core/pending.ts`).
#[must_use]
pub fn resume_key(device_id: Option<&str>, resume_id: Option<&str>) -> Option<String> {
    let id = resume_id.filter(|s| !s.is_empty())?;
    let val = match device_id {
        Some(dev) if !dev.is_empty() => serde_json::json!([dev, id]),
        _ => serde_json::json!([serde_json::Value::Null, id]),
    };
    Some(val.to_string())
}

/// Builds a [`HeldPart`] payload from monotonic timestamps (`heldPart`).
#[must_use]
pub fn build_held_part(entries: &[(String, u64)], now_ms: u64, elapsed_ms: u64) -> HeldPart {
    let mut held = Vec::with_capacity(entries.len());
    let mut held_ms = BTreeMap::new();
    let mut held_until = BTreeMap::new();
    for (id, at) in entries {
        let left = at.saturating_add(PI_RESUME_MS).saturating_sub(elapsed_ms);
        held.push(id.clone());
        held_ms.insert(id.clone(), left);
        held_until.insert(id.clone(), now_ms.saturating_add(left));
    }
    HeldPart {
        held,
        held_ms,
        held_until,
        server_time: now_ms,
    }
}

/// Manages `commands`, `submitting`, `completed`, `ended_panes`, `receipt_keys`, and
/// `first_receipts`.
#[derive(Debug, Default)]
pub struct ReceiptLedger {
    pub commands: IndexMap<String, CommandReceipt>,
    pub submitting: HashSet<String>,
    pub completed: Vec<CompletedEntry>,
    pub ended_panes: IndexMap<String, u64>,
    pub receipt_keys: HashMap<ClientId, HashMap<String, String>>,
    pub first_receipts: HashMap<String, Vec<Removed>>,
}

impl ReceiptLedger {
    /// Creates an empty [`ReceiptLedger`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends first-message removals for `pane_id`, keeping at most [`FIRST_MESSAGE_RECEIPTS`].
    pub fn record_first_receipts(&mut self, pane_id: &str, removed: &[Removed]) {
        let entry = self.first_receipts.entry(pane_id.to_owned()).or_default();
        entry.extend(removed.iter().cloned());
        if entry.len() > FIRST_MESSAGE_RECEIPTS {
            let drain_count = entry.len() - FIRST_MESSAGE_RECEIPTS;
            entry.drain(0..drain_count);
        }
    }

    /// Inserts a command-key receipt, evicting the oldest entry if at [`PI_RESUME_LIMIT`].
    pub fn insert_command(&mut self, key: String, receipt: CommandReceipt) {
        if self.commands.len() >= PI_RESUME_LIMIT && !self.commands.contains_key(&key) {
            self.commands.shift_remove_index(0);
        }
        self.commands.insert(key, receipt);
    }

    /// Records that `pane_id` ended (`pane_not_found`): removes its held receipts and marks
    /// in-flight `sending` claims as `gone` so their held receipts are not restored.
    pub fn record_pane_ended(&mut self, pane_id: &str, now_ms: u64) {
        self.first_receipts.remove(pane_id);
        self.ended_panes.shift_remove(pane_id);
        self.ended_panes.insert(pane_id.to_owned(), now_ms);
        if self.ended_panes.len() > PI_RESUME_LIMIT {
            self.ended_panes.shift_remove_index(0);
        }
        for idx in (0..self.completed.len()).rev() {
            if self.completed[idx].pane_id != pane_id {
                continue;
            }
            match self.completed[idx].outcome {
                CompletedOutcome::Held => {
                    self.completed.remove(idx);
                }
                CompletedOutcome::Sending => {
                    self.completed[idx].gone = true;
                }
                _ => {}
            }
        }
    }

    /// Carries receipts from `from` to `to` when herdr moves a pane (`movePendingPane`).
    pub fn move_pane(&mut self, from: &str, to: &str) {
        if let Some(receipts) = self.first_receipts.remove(from) {
            self.record_first_receipts(to, &receipts);
        }
        for entry in &mut self.completed {
            if entry.pane_id == from {
                entry.pane_id = to.to_owned();
            }
        }
    }

    /// Removes held receipts owned by a non-resumable closing client while keeping its keys.
    pub fn drop_held_for_client(&mut self, client: ClientId) {
        if let Some(keys) = self.receipt_keys.get(&client) {
            for id in keys.keys() {
                if let Some(pos) = self
                    .completed
                    .iter()
                    .position(|e| e.id == *id && e.outcome == CompletedOutcome::Held)
                {
                    self.completed.remove(pos);
                }
            }
        }
    }

    /// Prunes expired `commands`, `pi_tracker.completed`, `completed`, and dead-owner `pi_tracker.typed`
    /// (`prunePi` in `server/core/pending.ts`).
    pub fn prune<H: PendingLeasesHost>(&mut self, host: &H, pi_tracker: &mut PiReceiptTracker) {
        let elapsed = host.elapsed_ms();
        let now = host.now_ms();

        // 1. Prune expired command receipts from the front (insertion-ordered by elapsed).
        while let Some((_, first)) = self.commands.first() {
            if elapsed.saturating_sub(first.at_elapsed) < PI_RESUME_MS {
                break;
            }
            self.commands.shift_remove_index(0);
        }

        // 2. Prune pi_tracker.completed by wall-clock cutoff and PI_RESUME_LIMIT.
        let cutoff = now.saturating_sub(PI_RESUME_MS);
        while let Some(first) = pi_tracker.completed.first() {
            if first.at < cutoff || pi_tracker.completed.len() > PI_RESUME_LIMIT {
                pi_tracker.completed.remove(0);
            } else {
                break;
            }
        }

        // 3. Prune `completed` by monotonic `elapsed` (never pruning `Sending`).
        let ended = elapsed.saturating_sub(PI_RESUME_MS);
        let mut idx = 0;
        while idx < self.completed.len() && self.completed[idx].at_elapsed < ended {
            if self.completed[idx].outcome == CompletedOutcome::Sending {
                idx += 1;
            } else {
                self.completed.remove(idx);
            }
        }

        // 4. Cap only `Held` and `Discarded` entries at PI_RESUME_LIMIT (keeping `Sent` and `Uncertain`
        // for their full 10-minute window).
        let is_counted = |e: &CompletedEntry| {
            matches!(
                e.outcome,
                CompletedOutcome::Held | CompletedOutcome::Discarded
            )
        };
        let counted_total = self.completed.iter().filter(|e| is_counted(e)).count();
        let mut over = counted_total.saturating_sub(PI_RESUME_LIMIT);
        while over > 0 {
            if let Some(pos) = self.completed.iter().position(is_counted) {
                self.completed.remove(pos);
                over -= 1;
            } else {
                break;
            }
        }

        // 5. Prune dead-owner Pi typed receipts past cutoff or PI_RESUME_LIMIT.
        let mut dead_count: usize = 0;
        let pane_ids: Vec<String> = pi_tracker.typed.keys().cloned().collect();
        for pane_id in pane_ids {
            let Some(items) = pi_tracker.typed.remove(&pane_id) else {
                continue;
            };
            let mut kept = Vec::with_capacity(items.len());
            for item in items {
                let owner_live = host.is_present(item.owner);
                let created_ms = parse_iso_utc_ms(&item.message.created_at)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let drop_item = !owner_live && {
                    dead_count += 1;
                    created_ms < cutoff || dead_count > PI_RESUME_LIMIT
                };
                if drop_item {
                    if item.holds_slot {
                        pi_tracker.capacity.remove(&item.owner, 1);
                    }
                } else {
                    kept.push(item);
                }
            }
            let still_pending = kept.iter().any(|item| {
                item.message
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == "pi_transcript_pending")
            });
            if !kept.is_empty() {
                pi_tracker.typed.insert(pane_id.clone(), kept);
            }
            if !still_pending {
                pi_tracker.consumed_entries.remove(&pane_id);
            }
        }
    }

    /// Pushes a resumed receipt/held notice to live sibling tabs matching `kept` (`pushResumed`).
    pub fn push_resumed<H: PendingLeasesHost>(
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
        kept: &str,
        part: &ResumePart,
    ) {
        let clients = host.all_clients();
        for successor in clients {
            if successor == owner
                || !host.is_present(successor)
                || !host.is_client_attached(successor, pane_id)
                || host.is_observe_mode(successor)
            {
                continue;
            }
            let succ_key = resume_key(
                host.client_device_id(successor).as_deref(),
                host.client_receipt_resume_id(successor, pane_id).as_deref(),
            );
            if succ_key.as_deref() != Some(kept) {
                continue;
            }
            if host.authorize_socket(successor).is_err() {
                continue;
            }
            let frame = match part {
                ResumePart::Removed(removed) => PendingServerFrame::PendingMessages {
                    pane_id: pane_id.to_owned(),
                    messages: Vec::new(),
                    removed: Some(removed.clone()),
                    held: None,
                    held_ms: None,
                    held_until: None,
                    server_time: None,
                },
                ResumePart::Held(h) => PendingServerFrame::PendingMessages {
                    pane_id: pane_id.to_owned(),
                    messages: Vec::new(),
                    removed: None,
                    held: Some(h.held.clone()),
                    held_ms: Some(h.held_ms.clone()),
                    held_until: Some(h.held_until.clone()),
                    server_time: Some(h.server_time),
                },
            };
            host.send_frame(successor, frame);
        }
    }

    /// Records exact outcomes and post-disconnect held receipts for `owner` (`keepReceipts`).
    pub fn keep_receipts<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        pi_tracker: &mut PiReceiptTracker,
        owner: ClientId,
        pane_id: &str,
        messages: &[PendingMessage],
        removed: Option<&[Removed]>,
    ) {
        let resumable = host.authorize_socket(owner).is_ok();
        let key = if resumable {
            resume_key(
                host.client_device_id(owner).as_deref(),
                host.client_receipt_resume_id(owner, pane_id).as_deref(),
            )
        } else {
            None
        };
        let mut keys = self.receipt_keys.remove(&owner).unwrap_or_default();
        if let Some(ref k) = key {
            for message in messages {
                keys.entry(message.id.clone()).or_insert_with(|| k.clone());
            }
        }
        for message in messages {
            let kept = if resumable {
                keys.get(&message.id).cloned()
            } else {
                None
            };
            let Some(kept) = kept else {
                continue;
            };
            let existing = self
                .completed
                .iter()
                .position(|e| e.id == message.id && e.outcome != CompletedOutcome::Sending);
            if message.state != PendingState::Held {
                if let Some(pos) = existing
                    && self.completed[pos].outcome == CompletedOutcome::Held
                {
                    self.completed.remove(pos);
                }
                continue;
            }
            if let Some(pos) = existing
                && self.completed[pos].outcome == CompletedOutcome::Held
                && self.completed[pos].pane_id == pane_id
            {
                continue;
            }
            if host.is_present(owner) {
                continue;
            }
            if let Some(&ended) = self.ended_panes.get(pane_id) {
                let created_ms = parse_iso_utc_ms(&message.created_at)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                if created_ms <= ended {
                    continue;
                }
            }
            if let Some(pos) = existing {
                self.completed.remove(pos);
            }
            let at = host.elapsed_ms();
            self.completed.push(CompletedEntry {
                pane_id: pane_id.to_owned(),
                key: kept.clone(),
                id: message.id.clone(),
                outcome: CompletedOutcome::Held,
                at_elapsed: at,
                hash: None,
                gone: false,
            });
            let hp = build_held_part(&[(message.id.clone(), at)], host.now_ms(), at);
            Self::push_resumed(host, owner, pane_id, &kept, &ResumePart::Held(hp));
        }

        if let Some(removed_items) = removed {
            for item in removed_items {
                let kept = keys.remove(&item.id);
                let existing = self
                    .completed
                    .iter()
                    .position(|e| e.id == item.id && e.outcome != CompletedOutcome::Sending);
                if let Some(pos) = existing
                    && (item.outcome != RemovalOutcome::Dismissed
                        || self.completed[pos].outcome == CompletedOutcome::Held)
                {
                    self.completed.remove(pos);
                }
                let outcome = match item.outcome {
                    RemovalOutcome::Sent => CompletedOutcome::Sent,
                    RemovalOutcome::Discarded => CompletedOutcome::Discarded,
                    RemovalOutcome::Consumed => CompletedOutcome::Consumed,
                    RemovalOutcome::Dismissed => continue,
                };
                let Some(kept) = kept else {
                    continue;
                };
                self.completed.push(CompletedEntry {
                    pane_id: pane_id.to_owned(),
                    key: kept.clone(),
                    id: item.id.clone(),
                    outcome,
                    at_elapsed: host.elapsed_ms(),
                    hash: None,
                    gone: false,
                });
                Self::push_resumed(
                    host,
                    owner,
                    pane_id,
                    &kept,
                    &ResumePart::Removed(vec![PendingRemovalFrame {
                        id: item.id.clone(),
                        outcome: item.outcome,
                        resumed: Some(true),
                    }]),
                );
            }
        }

        if !keys.is_empty() {
            self.receipt_keys.insert(owner, keys);
        }
        self.prune(host, pi_tracker);
    }

    /// Rebinds presentation-only Pi receipts and replays completed/held outcomes to a reconnecting
    /// browser tab (`resumePi`).
    pub fn resume_pi<H: PendingLeasesHost>(
        &self,
        host: &mut H,
        pi_tracker: &mut PiReceiptTracker,
        client: ClientId,
        pane_id: &str,
        closing: Option<ClientId>,
    ) -> bool {
        let mut rebound = false;
        let key = resume_key(
            host.client_device_id(client).as_deref(),
            host.client_receipt_resume_id(client, pane_id).as_deref(),
        );
        let Some(key) = key else {
            return false;
        };
        if host.is_observe_mode(client) {
            return false;
        }
        if host.authorize_socket(client).is_err() {
            return false;
        }

        if let Some(items) = pi_tracker.typed.get_mut(pane_id) {
            for item in items.iter_mut() {
                let owner_live = host.is_present(item.owner);
                if item.resume_key.as_deref() != Some(key.as_str())
                    || (owner_live && Some(item.owner) != closing)
                {
                    continue;
                }
                if item.holds_slot {
                    if !pi_tracker.capacity.retain(client, None) {
                        continue;
                    }
                    pi_tracker.capacity.remove(&item.owner, 1);
                }
                item.owner = client;
                rebound = true;
            }
        }

        let mut removed: Vec<PendingRemovalFrame> = pi_tracker
            .completed
            .iter()
            .filter(|e| e.pane_id == pane_id && e.key == key)
            .map(|e| PendingRemovalFrame {
                id: e.id.clone(),
                outcome: RemovalOutcome::Consumed,
                resumed: None,
            })
            .collect();

        let mut held_entries: Vec<(String, u64)> = Vec::new();
        for entry in &self.completed {
            if entry.pane_id != pane_id || entry.key != key {
                continue;
            }
            if let Some(outcome) = entry.outcome.to_removal_outcome() {
                removed.push(PendingRemovalFrame {
                    id: entry.id.clone(),
                    outcome,
                    resumed: Some(true),
                });
            } else if entry.outcome == CompletedOutcome::Held {
                held_entries.push((entry.id.clone(), entry.at_elapsed));
            }
        }

        if !removed.is_empty() || !held_entries.is_empty() {
            let hp = if held_entries.is_empty() {
                None
            } else {
                Some(build_held_part(
                    &held_entries,
                    host.now_ms(),
                    host.elapsed_ms(),
                ))
            };
            let (held, held_ms, held_until, server_time) = match hp {
                Some(h) => (
                    Some(h.held),
                    Some(h.held_ms),
                    Some(h.held_until),
                    Some(h.server_time),
                ),
                None => (None, None, None, None),
            };
            host.send_frame(
                client,
                PendingServerFrame::PendingMessages {
                    pane_id: pane_id.to_owned(),
                    messages: Vec::new(),
                    removed: if removed.is_empty() {
                        None
                    } else {
                        Some(removed)
                    },
                    held,
                    held_ms,
                    held_until,
                    server_time,
                },
            );
        }

        rebound
    }
}
