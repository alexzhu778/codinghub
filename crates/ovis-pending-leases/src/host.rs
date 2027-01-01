//! Lease authority table, sighting guard, and host trait (`PendingLeasesHost`)
//! for `ovis-pending-leases`.

use std::collections::HashMap;

use ovis_core_composer_input::{ClientId, SightingId};
use ovis_core_terminals::SightingFacts;
use ovis_herdr_client::{FailureViewOutput, HerdrError};
use ovis_pending_queue::{
    ATTACH_HELD_MESSAGE, DraftRefusal, PendingLease, PendingQueueError, PendingQueueHost,
};

use crate::frames::PendingServerFrame;

/// Result of `host.sight(client, pane_id)` capturing a terminal sighting and its initial facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SightingSnapshot {
    pub sighting_id: SightingId,
    pub facts: SightingFacts,
    pub windows: bool,
}

/// Parameters forwarded to `PendingLeasesHost::submit_immediate` (`submitText`).
#[derive(Debug, Clone)]
pub struct ImmediateSubmitRequest<'a> {
    pub client_id: ClientId,
    pub pane_id: &'a str,
    pub text: &'a str,
    pub payload: &'a str,
    pub arrived_at: u64,
    pub typed: bool,
    pub clear_draft: Option<&'a str>,
    pub draft_confirmation: Option<&'a DraftRefusal>,
    pub send_anyway: bool,
    pub agent_only: bool,
    pub is_resend: bool,
}

/// Result of `PendingLeasesHost::submit_immediate`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImmediateSubmitResult {
    /// When Codex started a turn on its app-server, the opaque turn token to wait behind.
    pub codex_turn_token: Option<u64>,
    /// Set to `true` when failure happened after bytes were written to the terminal.
    pub after_write_failure: bool,
}

/// Exact port of `typingGuards.pendingLease` from `server/input-guard.ts`.
///
/// A pending message's lease, once its terminal is not held: the same attach and session,
/// still claimed, joined, and ready.
#[must_use]
pub const fn pending_lease_guard(facts: &SightingFacts) -> bool {
    facts.same_attachment && facts.same_pty && facts.claimed && facts.member && facts.ready
}

/// Extended host trait for [`crate::PendingController`], adding client registry, sighting facts,
/// frame emission, immediate submit delegation, and Claude dialog / OMP hooks on top of
/// [`PendingQueueHost`].
pub trait PendingLeasesHost: PendingQueueHost {
    /// Returns all currently tracked client IDs (`clients`).
    fn all_clients(&self) -> Vec<ClientId>;

    /// Returns `true` if `client_id` is in the active client set (`clients.has(client)`).
    fn has_client(&self, client_id: ClientId) -> bool;

    /// Returns `true` if `client_id`'s connection is closing (`connectionOf(client).closing`).
    fn is_closing(&self, client_id: ClientId) -> bool;

    /// Returns `true` if `client_id` is present (`clients.has(client) && !closing`).
    fn is_present(&self, client_id: ClientId) -> bool {
        self.has_client(client_id) && !self.is_closing(client_id)
    }

    /// Returns `true` if `client_id` is in observe mode (`connectionOf(client).mode === "observe"`).
    fn is_observe_mode(&self, client_id: ClientId) -> bool;

    /// Returns `client.data.connectionId`, if any.
    fn client_connection_id(&self, client_id: ClientId) -> Option<String>;

    /// Returns `client.data.deviceId`, if any.
    fn client_device_id(&self, _client_id: ClientId) -> Option<String> {
        None
    }

    /// Returns `true` when `client.data.bridge` is set.
    fn client_is_bridge(&self, _client_id: ClientId) -> bool {
        false
    }

    /// Returns `true` when `client.data.managedReceipts` is set.
    fn client_managed_receipts(&self, _client_id: ClientId) -> bool {
        false
    }

    /// Returns `client.data.commandBrowser`, if any.
    fn client_command_browser(&self, _client_id: ClientId) -> Option<String> {
        None
    }

    /// Returns `true` if `client_id` has `pane_id` attached (`client.data.attached.has(paneId)`).
    fn is_client_attached(&self, client_id: ClientId, pane_id: &str) -> bool;

    /// Returns `client.data.attached.get(paneId)?.receiptResumeId`.
    fn client_receipt_resume_id(&self, _client_id: ClientId, _pane_id: &str) -> Option<String> {
        None
    }

    /// Returns `true` if `attachments.get(paneId)?.held` is true.
    fn attachment_held(&self, _pane_id: &str) -> bool {
        false
    }

    /// Captures a terminal sighting for `(client_id, pane_id)` (`sight(client, paneId)`).
    fn sight(&mut self, client_id: ClientId, pane_id: &str) -> SightingSnapshot;

    /// Reads the live [`SightingFacts`] for a previously captured `sighting_id`
    /// (`lease.sighting.facts()`).
    fn sighting_facts(&mut self, sighting_id: SightingId) -> SightingFacts;

    /// Authorizes `client_id`'s socket for typing (`authorizeSocket(client)`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] (e.g. `read_only`, `revoked`, `disconnected`) on failure.
    fn authorize_socket(&mut self, client_id: ClientId) -> Result<(), PendingQueueError>;

    /// Sends a server frame to `client_id` (`send(client, frame)`).
    fn send_frame(&mut self, client_id: ClientId, frame: PendingServerFrame);

    /// Delegates an immediate submit to `submitText`.
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] when immediate delivery fails.
    fn submit_immediate(
        &mut self,
        req: ImmediateSubmitRequest<'_>,
        on_after_write_failure: &mut dyn FnMut(),
    ) -> Result<ImmediateSubmitResult, PendingQueueError>;

    /// Checks whether a Claude dialog has closed (`claudeDialogClosed(paneId)`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if the screen read fails.
    fn claude_dialog_closed(&mut self, _pane_id: &str) -> Result<bool, PendingQueueError> {
        Ok(true)
    }

    /// Optional custom Herdr failure view mapper (`options.herdrFailure`).
    fn map_herdr_failure(&self, _err: &HerdrError) -> Option<FailureViewOutput> {
        None
    }

    /// Emits a server warning log line (`console.warn`).
    fn warn_log(&mut self, _message: &str) {}
}

/// Manages per-`(client, pane)` authority tokens and lease verification (`pendingAuthorities`,
/// `pendingLease`, `authorizePending`, `typists` in `server/core/pending.ts`).
#[derive(Debug, Default)]
pub struct LeaseTable {
    authorities: HashMap<ClientId, HashMap<String, u64>>,
    next_authority_id: u64,
}

impl LeaseTable {
    /// Creates an empty [`LeaseTable`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            authorities: HashMap::new(),
            next_authority_id: 1,
        }
    }

    /// Acquires (or reuses) a send lease for `(owner, pane_id)` and immediately validates it
    /// (`pendingLease`).
    ///
    /// # Errors
    /// Returns `input_not_ready` if not attached, or any [`Self::authorize`] failure.
    pub fn acquire<H: PendingLeasesHost>(
        &mut self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
    ) -> Result<PendingLease, PendingQueueError> {
        let snap = host.sight(owner, pane_id);
        if !snap.facts.attached {
            return Err(PendingQueueError::herdr(
                "input_not_ready",
                "The pane is not attached and ready",
            ));
        }
        let authority_id = {
            let per_pane = self.authorities.entry(owner).or_default();
            if let Some(&existing) = per_pane.get(pane_id) {
                existing
            } else {
                let id = self.next_authority_id;
                self.next_authority_id = self.next_authority_id.saturating_add(1);
                per_pane.insert(pane_id.to_owned(), id);
                id
            }
        };
        let lease = PendingLease {
            sighting_id: snap.sighting_id,
            authority_id,
            cols: snap.facts.cols.map(usize::from),
            windows: snap.windows,
        };
        self.authorize(host, owner, pane_id, &lease)?;
        Ok(lease)
    }

    /// Validates that `owner` still holds the authority token and live sighting facts in `lease`
    /// (`authorizePending`).
    ///
    /// # Errors
    /// Returns `disconnected`, `pending_lease_lost`, `attach_held`, `input_not_ready`, or any
    /// `authorize_socket` error.
    pub fn authorize<H: PendingLeasesHost>(
        &self,
        host: &mut H,
        owner: ClientId,
        pane_id: &str,
        lease: &PendingLease,
    ) -> Result<(), PendingQueueError> {
        host.authorize_socket(owner)?;
        if !host.is_present(owner) {
            return Err(PendingQueueError::herdr(
                "disconnected",
                "The pending message's connection closed",
            ));
        }
        let current_auth = self
            .authorities
            .get(&owner)
            .and_then(|m| m.get(pane_id))
            .copied();
        if current_auth != Some(lease.authority_id) {
            return Err(PendingQueueError::herdr(
                "pending_lease_lost",
                "The pending message's authority changed; review it before sending again",
            ));
        }
        let facts = host.sighting_facts(lease.sighting_id);
        if facts.current_held || host.attachment_held(pane_id) {
            return Err(PendingQueueError::herdr("attach_held", ATTACH_HELD_MESSAGE));
        }
        if !pending_lease_guard(&facts) {
            return Err(PendingQueueError::herdr(
                "input_not_ready",
                "The pending message's pane connection changed",
            ));
        }
        Ok(())
    }

    /// Revokes authority for `owner` on `pane_id` (or all panes when `pane_id` is `None`).
    ///
    /// Rejoining the same shared attachment or returning to interact never revives a captured
    /// lease because a fresh monotonic `authority_id` will be minted on the next [`Self::acquire`].
    pub fn revoke_client(&mut self, owner: ClientId, pane_id: Option<&str>) {
        match pane_id {
            None => {
                self.authorities.remove(&owner);
            }
            Some(pid) => {
                if let Some(per_pane) = self.authorities.get_mut(&owner) {
                    per_pane.remove(pid);
                }
            }
        }
    }

    /// Revokes authority for every client on `pane_id`.
    pub fn revoke_pane(&mut self, pane_id: &str) {
        for per_pane in self.authorities.values_mut() {
            per_pane.remove(pane_id);
        }
    }

    /// Returns all connections that could currently type into `pane_id`: attached, allowed to
    /// type, and with a ready pending lease (`typists`).
    pub fn typists<H: PendingLeasesHost>(&self, host: &mut H, pane_id: &str) -> Vec<ClientId> {
        let clients = host.all_clients();
        let mut out = Vec::new();
        for client in clients {
            if !host.is_client_attached(client, pane_id) {
                continue;
            }
            if host.authorize_socket(client).is_err() {
                continue;
            }
            let snap = host.sight(client, pane_id);
            if pending_lease_guard(&snap.facts) {
                out.push(client);
            }
        }
        out
    }
}
