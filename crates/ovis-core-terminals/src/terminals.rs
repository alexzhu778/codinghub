//! 1:1 port of Ovis `server/core/terminals.ts`:
//! terminal pane attachment registry, client claims, output flow control,
//! replay & zstd delivery, Windows fit control, conversation watches, and
//! deterministic timer-driven process lifecycle coordination.

use indexmap::{IndexMap, IndexSet};

use crate::error::{Fault, TerminalError};
use crate::js_blank::is_js_blank;
use crate::output::{
    AttachBatch, AttachReverseVideo, AttachStartupProbes, BatchTimerAction, MAX_REPLAY_BYTES,
    OUTPUT_HARD_BYTES, OUTPUT_HIGH_BYTES, OUTPUT_LOW_BYTES, OUTPUT_STALL_MS, OutputVerdict,
    OutputWindow, ReplayBuffer, TERMINAL_ZSTD_MIN_BYTES, is_takeover_exit,
    is_valid_receipt_resume_id, offers_zstd, wire_bytes,
};
use crate::protocol::{
    AttachClaim, AttachRequest, AttachmentView, ClientId, ClientRole, ClientState,
    ConversationDeltaFrame, ConversationWatchRequest, EndReason, FitGrid, FlowMeta, Geometry,
    PaneId, PtyAckRequest, ResizeRequest, ServerMessage, SightingFacts, TerminalSighting,
};
use crate::terminal_process::{
    ATTACH_HELD_MESSAGE, ATTACH_HELD_RETRY_MS, ATTACH_HOLD_MAX_BYTES, ATTACH_HOLD_MS,
    ATTACH_LEAVE_KEYS, ATTACH_REFUSAL_EXIT_MS, ATTACH_RELOOKUP_FOR_MS, ATTACH_RELOOKUP_MAX_MS,
    ATTACH_RELOOKUP_MS, ATTACH_RESIZE_REDRAW_MS, ATTACH_RETRY_FOR_MS, ATTACH_RETRY_MAX_MS,
    ATTACH_RETRY_MS, ATTACH_TAKEOVER_EXIT_MS, AttachmentKind, CLEAR_JOINER_HISTORY, FitBlockedKind,
    FitLease, FitSlotState, FitState, PaneAttachment, ProcessLifecycleState, PtyAttemptState,
    attach_screen_started, is_held_refusal, is_preamble, is_read_race, is_refusing,
    refusal_line_start, resolve_attach_binary, terminal_info_for,
};
use crate::traits::{
    Clock, CommandRunner, ConversationMonitorConfig, ConversationWatcher, CoreSpawnSpec,
    MirrorSpawnSpec, ProcessProbe, PtySpawnSpec, RegistryCallbacks, SessionCommand, TimerId,
    TimerKind, TimerQueue, VirtualClock, WindowsControlSpec,
};

/// Maximum number of detached conversation watches allowed per client connection.
pub const DETACHED_CONVERSATION_WATCHES: usize = 32;

/// Coalesce delay for SIGWINCH repaint requests.
pub const REPAINT_COALESCE_MS: u64 = 50;

/// Minimum interval between consecutive SIGWINCH repaint requests.
pub const REPAINT_MIN_INTERVAL_MS: u64 = 1_000;

/// Validates terminal geometry (`cols` and `rows` must be finite integers in `1..=1000`).
#[must_use]
pub fn valid_geometry(cols: f64, rows: f64) -> Option<Geometry> {
    if !cols.is_finite() || !rows.is_finite() || cols.fract() != 0.0 || rows.fract() != 0.0 {
        return None;
    }
    if !(1.0..=1000.0).contains(&cols) || !(1.0..=1000.0).contains(&rows) {
        return None;
    }
    Some(Geometry::new(cols as u16, rows as u16))
}

/// Validates integer terminal geometry (`1..=1000`).
#[must_use]
pub fn valid_geometry_i64(cols: i64, rows: i64) -> Option<Geometry> {
    if !(1..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
        return None;
    }
    Some(Geometry::new(cols as u16, rows as u16))
}

/// Configuration for [`TerminalRegistry`].
#[derive(Debug, Clone)]
pub struct TerminalRegistryConfig {
    pub hold_for: u64,
    pub held_retry: u64,
    pub retry_for: u64,
    pub relookup_for: u64,
    pub conversation: ConversationMonitorConfig,
}

impl Default for TerminalRegistryConfig {
    fn default() -> Self {
        Self {
            hold_for: ATTACH_HOLD_MS,
            held_retry: ATTACH_HELD_RETRY_MS,
            retry_for: ATTACH_RETRY_FOR_MS,
            relookup_for: ATTACH_RELOOKUP_FOR_MS,
            conversation: ConversationMonitorConfig::default(),
        }
    }
}

/// Record of an attachment currently draining after its last viewer detached cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainingAttachment {
    pub owner: ClientId,
    pub session_id: u64,
    pub is_windows_control: bool,
}

/// Core terminal registry and attachment coordinator (`createTerminalRegistry` in `terminals.ts`).
pub struct TerminalRegistry<P, R, W, CB>
where
    P: ProcessProbe,
    R: CommandRunner,
    W: ConversationWatcher,
    CB: RegistryCallbacks,
{
    pub config: TerminalRegistryConfig,
    pub clock: VirtualClock,
    pub timers: TimerQueue,
    pub probe: P,
    pub runner: R,
    pub conversations: W,
    pub callbacks: CB,
    pub stopped: bool,
    pub clients: IndexMap<ClientId, ClientState>,
    pub attachments: IndexMap<PaneId, PaneAttachment>,
    /// Pane IDs waiting on retiring process session IDs before the next attach may start.
    pub retiring_attachments: IndexMap<PaneId, Vec<u64>>,
    /// Panes whose last viewer detached cleanly and whose attach is draining queued input.
    pub draining_attachments: IndexMap<PaneId, DrainingAttachment>,
    /// Per-client set of pane IDs whose conversation delta preview needs a reset/resync.
    pub dirty_previews: IndexMap<ClientId, IndexSet<PaneId>>,
    /// Pending pane moves for panes that were mid-creation when `pane_moved` arrived.
    pending_moves: IndexMap<PaneId, Vec<PaneId>>,
    next_attachment_id: u64,
    next_claim_id: u64,
    next_stream_id: u64,
    next_lease_id: u64,
}

impl<P, R, W, CB> TerminalRegistry<P, R, W, CB>
where
    P: ProcessProbe,
    R: CommandRunner,
    W: ConversationWatcher,
    CB: RegistryCallbacks,
{
    /// Creates a new [`TerminalRegistry`] with injected probe, command runner, conversation watcher,
    /// callbacks, and virtual clock.
    #[must_use]
    pub fn new(
        config: TerminalRegistryConfig,
        clock: VirtualClock,
        probe: P,
        runner: R,
        conversations: W,
        callbacks: CB,
    ) -> Self {
        Self {
            config,
            clock,
            timers: TimerQueue::new(),
            probe,
            runner,
            conversations,
            callbacks,
            stopped: false,
            clients: IndexMap::new(),
            attachments: IndexMap::new(),
            retiring_attachments: IndexMap::new(),
            draining_attachments: IndexMap::new(),
            dirty_previews: IndexMap::new(),
            pending_moves: IndexMap::new(),
            next_attachment_id: 0,
            next_claim_id: 0,
            next_stream_id: 0,
            next_lease_id: 0,
        }
    }

    /// Registers a client connection in the registry.
    pub fn add_client(&mut self, client: ClientState) {
        self.clients.insert(client.id.clone(), client);
    }

    /// Removes a client connection from the registry.
    pub fn remove_client(&mut self, client_id: &str) -> Option<ClientState> {
        self.dirty_previews.shift_remove(client_id);
        self.clients.shift_remove(client_id)
    }

    /// Returns a read-only snapshot of live attachment views (`attachments` map in TS).
    #[must_use]
    pub fn attachment_views(&self) -> IndexMap<PaneId, AttachmentView> {
        self.attachments
            .iter()
            .map(|(pane_id, a)| {
                (
                    pane_id.clone(),
                    AttachmentView {
                        cols: a.cols,
                        rows: a.rows,
                        held: a.held,
                    },
                )
            })
            .collect()
    }

    /// Returns the number of currently armed timers.
    #[must_use]
    pub fn timer_count(&self) -> usize {
        self.timers.len()
    }

    /// Marks the registry as stopped (cancels future attachment creation).
    pub fn set_stopped(&mut self, stopped: bool) {
        self.stopped = stopped;
    }

    /// Injects a pre-built attachment directly (useful for unit tests mirroring TS `attachment = ...`).
    pub fn insert_attachment(&mut self, attachment: PaneAttachment) {
        self.attachments
            .insert(attachment.pane_id.clone(), attachment);
    }

    fn next_attachment_id(&mut self) -> u64 {
        self.next_attachment_id = self.next_attachment_id.saturating_add(1);
        self.next_attachment_id
    }

    fn next_claim_id(&mut self) -> u64 {
        self.next_claim_id = self.next_claim_id.saturating_add(1);
        self.next_claim_id
    }

    fn next_stream_id(&mut self) -> String {
        self.next_stream_id = self.next_stream_id.saturating_add(1);
        format!("stream-{}", self.next_stream_id)
    }

    fn next_lease_id(&mut self) -> u64 {
        self.next_lease_id = self.next_lease_id.saturating_add(1);
        self.next_lease_id
    }

    // ---------------------------------------------------------------------
    // Client messaging & conversation notifications
    // ---------------------------------------------------------------------

    /// Sends a [`ServerMessage`] to `client_id`. Returns serialized byte length, or `0` if closed/rejected.
    pub fn send_to_client(&mut self, client_id: &str, message: ServerMessage) -> usize {
        let Some(client) = self.clients.get_mut(client_id) else {
            return 0;
        };
        if client.closing || !client.open || !client.accept_send {
            return 0;
        }
        let encoded_len = serde_json::to_string(&message)
            .map(|s| s.len())
            .unwrap_or(0);
        client.sent_frames.push(message);
        encoded_len
    }

    /// Broadcasts `message` to every client currently attached to `pane_id`.
    pub fn broadcast(&mut self, pane_id: &str, message: ServerMessage) {
        let recipients: Vec<ClientId> = self
            .attachments
            .get(pane_id)
            .map(|a| a.clients.iter().cloned().collect())
            .unwrap_or_default();
        for cid in recipients {
            self.send_to_client(&cid, message.clone());
        }
    }

    /// Returns whether `client_id` is actively following conversation updates for `pane_id`.
    #[must_use]
    pub fn follows(&self, client_id: &str, pane_id: &str) -> bool {
        let Some(client) = self.clients.get(client_id) else {
            return false;
        };
        !client.closing
            && client.open
            && ((client.attached.contains_key(pane_id)
                && client.conversation_interests.contains(pane_id))
                || client.conversation_watches.contains(pane_id))
    }

    /// Notifies all following clients that a conversation transcript changed.
    pub fn notify_conversation(&mut self, pane_id: &str, signature: &str) {
        self.callbacks.transcript_changed(pane_id);
        let followers: Vec<ClientId> = self
            .clients
            .keys()
            .filter(|cid| self.follows(cid, pane_id))
            .cloned()
            .collect();
        for cid in followers {
            self.send_to_client(
                &cid,
                ServerMessage::ConversationChanged {
                    pane_id: pane_id.to_string(),
                    signature: signature.to_string(),
                },
            );
        }
    }

    fn clear_dirty_preview(&mut self, client_id: &str, pane_id: &str) -> bool {
        let is_dirty = self
            .dirty_previews
            .get(client_id)
            .is_some_and(|set| set.contains(pane_id));
        if !is_dirty {
            return true;
        }
        if self.follows(client_id, pane_id) {
            let sent = self.send_to_client(
                client_id,
                ServerMessage::ConversationDelta {
                    pane_id: pane_id.to_string(),
                    kind: None,
                    delta: None,
                    reset: Some(true),
                    resync: Some(true),
                },
            );
            if sent == 0 {
                return false;
            }
        }
        if let Some(set) = self.dirty_previews.get_mut(client_id) {
            set.shift_remove(pane_id);
        }
        true
    }

    /// Forwards a best-effort `conversation-delta` frame, marking the preview dirty on backpressure/failure.
    pub fn notify_conversation_delta(&mut self, frame: ConversationDeltaFrame) {
        let client_ids: Vec<ClientId> = self.clients.keys().cloned().collect();
        for cid in client_ids {
            if !self.follows(&cid, &frame.pane_id) {
                continue;
            }
            if !self.clear_dirty_preview(&cid, &frame.pane_id) {
                continue;
            }
            let backlog = self
                .clients
                .get(&cid)
                .map_or(usize::MAX, ClientState::backlog);
            if backlog < OUTPUT_LOW_BYTES {
                let sent = self.send_to_client(
                    &cid,
                    ServerMessage::ConversationDelta {
                        pane_id: frame.pane_id.clone(),
                        kind: frame.kind.clone(),
                        delta: frame.delta.clone(),
                        reset: frame.reset,
                        resync: frame.resync,
                    },
                );
                if sent != 0 {
                    continue;
                }
            }
            self.dirty_previews
                .entry(cid.clone())
                .or_default()
                .insert(frame.pane_id.clone());
            self.clear_dirty_preview(&cid, &frame.pane_id);
        }
    }

    fn release_conversation(&mut self, pane_id: &str) {
        let mut followed = false;
        let client_ids: Vec<ClientId> = self.clients.keys().cloned().collect();
        for cid in client_ids {
            if self.follows(&cid, pane_id) {
                followed = true;
            } else if let Some(set) = self.dirty_previews.get_mut(&cid) {
                set.shift_remove(pane_id);
            }
        }
        if !followed {
            self.conversations.unwatch(pane_id);
        }
    }

    // ---------------------------------------------------------------------
    // Output flow control & delivery
    // ---------------------------------------------------------------------

    /// Reconciles output backpressure across all viewers of `pane_id`, pausing/resuming
    /// the backing session or ending stalled clients.
    pub fn reconcile_output(&mut self, pane_id: &str) {
        let Some((attachment_id, kind, client_ids, active_session, fit_session)) =
            self.attachments.get(pane_id).map(|a| {
                let fit_sess = a
                    .fit
                    .as_ref()
                    .and_then(|f| f.lease.as_ref())
                    .and_then(|l| l.session_id);
                (
                    a.attachment_id,
                    a.kind,
                    a.clients.iter().cloned().collect::<Vec<_>>(),
                    a.active_session_id(),
                    fit_sess,
                )
            })
        else {
            return;
        };
        let Some(session_id) = active_session else {
            return;
        };
        let now = self.clock.now_ms();
        let alone_eligible = client_ids.len() == 1 && kind == AttachmentKind::Core;
        let mut paused = false;
        let mut to_end: Vec<ClientId> = Vec::new();
        let mut stalled_updates: Vec<(ClientId, Option<u64>)> = Vec::new();

        for cid in &client_ids {
            let Some(client) = self.clients.get_mut(cid) else {
                continue;
            };
            let buffered = client.backlog();
            let large = client.large_ahead();
            if let Some(window) = client.output.get_mut(pane_id) {
                match window.check(buffered, now, large, alone_eligible) {
                    OutputVerdict::Stop => to_end.push(cid.clone()),
                    OutputVerdict::Pause => paused = true,
                    OutputVerdict::Flow => {}
                }
                continue;
            }
            if buffered < OUTPUT_HIGH_BYTES {
                stalled_updates.push((cid.clone(), None));
                continue;
            }
            let since = self
                .attachments
                .get(pane_id)
                .and_then(|a| a.stalled.get(cid).copied())
                .unwrap_or(now);
            stalled_updates.push((cid.clone(), Some(since)));
            if now.saturating_sub(since) >= OUTPUT_STALL_MS || buffered >= OUTPUT_HARD_BYTES {
                to_end.push(cid.clone());
            } else {
                paused = true;
            }
        }

        if let Some(attachment) = self.attachments.get_mut(pane_id)
            && attachment.attachment_id == attachment_id
        {
            for (cid, since_opt) in stalled_updates {
                if let Some(since) = since_opt {
                    attachment.stalled.insert(cid, since);
                } else {
                    attachment.stalled.shift_remove(&cid);
                }
            }
        }

        for cid in to_end {
            self.callbacks.end(&cid, EndReason::Stalled);
        }

        let still_same = self
            .attachments
            .get(pane_id)
            .is_some_and(|a| a.attachment_id == attachment_id);
        if !still_same {
            return;
        }
        let cmd = if paused {
            SessionCommand::Pause
        } else {
            SessionCommand::Resume
        };
        let _ = self.runner.control(session_id, cmd.clone());
        if let Some(fit_sid) = fit_session {
            let _ = self.runner.control(fit_sid, cmd);
        }
    }

    /// Sends a `pty-data` frame to `client_id`, applying zstd compression and flow offsets when negotiated.
    pub fn send_output(&mut self, client_id: &str, pane_id: &str, data: &str, replay: bool) {
        let bytes = data.len();
        let Some(client) = self.clients.get_mut(client_id) else {
            return;
        };
        let over_window = client
            .output
            .get(pane_id)
            .is_some_and(|w| w.pending().saturating_add(bytes) > OUTPUT_HARD_BYTES);
        if over_window || client.backlog() >= OUTPUT_HARD_BYTES {
            self.callbacks
                .end(&client_id.to_string(), EndReason::Stalled);
            return;
        }
        let (zstd_payload, flow) = if let Some(window) = client.output.get_mut(pane_id) {
            let zstd = if bytes >= TERMINAL_ZSTD_MIN_BYTES {
                window
                    .zstd
                    .as_mut()
                    .and_then(|comp| comp.compress_base64(data))
            } else {
                None
            };
            let wire = zstd.as_ref().map_or_else(|| wire_bytes(data), String::len);
            let offset = window.write(bytes, wire);
            let flow = FlowMeta {
                stream_id: window.id.clone(),
                offset,
            };
            (zstd, Some(flow))
        } else {
            (None, None)
        };

        let frame = ServerMessage::PtyData {
            pane_id: pane_id.to_string(),
            data: if zstd_payload.is_some() {
                String::new()
            } else {
                data.to_string()
            },
            zstd: zstd_payload,
            flow,
            replay: if replay { Some(true) } else { None },
        };
        self.send_to_client(client_id, frame);
    }

    fn drop_output(&mut self, client_id: &str, pane_id: &str) {
        if let Some(client) = self.clients.get_mut(client_id)
            && let Some(mut window) = client.output.shift_remove(pane_id)
        {
            window.close_compressor();
        }
    }

    /// Drains output reconciliation and dirty conversation previews after a client's socket drains.
    pub fn drain_output(&mut self, client_id: &str) {
        let attached_panes: Vec<PaneId> = self
            .clients
            .get(client_id)
            .map(|c| c.attached.keys().cloned().collect())
            .unwrap_or_default();
        for pane_id in attached_panes {
            self.reconcile_output(&pane_id);
        }
        let dirty_panes: Vec<PaneId> = self
            .dirty_previews
            .get(client_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        for pane_id in dirty_panes {
            if !self.clear_dirty_preview(client_id, &pane_id) {
                break;
            }
        }
    }

    // ---------------------------------------------------------------------
    // Windows native fit lease management
    // ---------------------------------------------------------------------

    fn fit_input_unavailable(&mut self, client_id: &str, pane_id: &str) {
        self.send_to_client(
            client_id,
            ServerMessage::Error {
                code: "input_not_ready".to_string(),
                message: "Windows terminal control could not be confirmed. Open the terminal to retry input."
                    .to_string(),
                pane_id: Some(pane_id.to_string()),
            },
        );
    }

    fn fit_held(&mut self, pane_id: &str, client_id: &str, holder: FitBlockedKind) {
        if let Some(a) = self.attachments.get_mut(pane_id)
            && let Some(fit) = a.fit.as_mut()
        {
            fit.blocked.insert(client_id.to_string(), holder);
        }
        self.callbacks
            .hold_pending(&client_id.to_string(), Some(pane_id));
        self.send_to_client(
            client_id,
            ServerMessage::Error {
                code: "attach_held".to_string(),
                message: ATTACH_HELD_MESSAGE.to_string(),
                pane_id: Some(pane_id.to_string()),
            },
        );
    }

    fn retire_fit(&mut self, pane_id: &str, owner: Option<&str>, own: bool) {
        let Some((lease_owner, lease_session, lease_granted, mirror_session)) =
            self.attachments.get_mut(pane_id).and_then(|a| {
                let fit = a.fit.as_mut()?;
                let lease = fit.lease.as_ref()?;
                if let Some(expected_owner) = owner
                    && lease.owner != expected_owner
                {
                    return None;
                }
                let lease = fit.lease.take()?;
                self.timers.cancel(a.retry_timer.take());
                fit.epoch = fit.epoch.saturating_add(1);
                fit.passive_mirrors.clear();
                Some((
                    lease.owner,
                    lease.session_id,
                    lease.granted,
                    a.mirror_session_id,
                ))
            })
        else {
            return;
        };

        if let Some(msid) = mirror_session {
            let _ = self
                .runner
                .control(msid, SessionCommand::SuspendScreen(true));
        }
        self.callbacks.hold_pending(&lease_owner, Some(pane_id));

        if let Some(sid) = lease_session {
            if let Some(a) = self.attachments.get_mut(pane_id)
                && let Some(fit) = a.fit.as_mut()
            {
                fit.retiring_session = Some(sid);
            }
            if own && lease_granted {
                self.draining_attachments.insert(
                    pane_id.to_string(),
                    DrainingAttachment {
                        owner: lease_owner,
                        session_id: sid,
                        is_windows_control: true,
                    },
                );
                let _ = self.runner.control(sid, SessionCommand::Leave);
            } else {
                let _ = self.runner.control(sid, SessionCommand::Kill);
            }
        } else {
            self.resume_mirror_after_fit(pane_id);
        }
    }

    fn resume_mirror_after_fit(&mut self, pane_id: &str) {
        let Some((mirror_session, slot, members, blocked)) =
            self.attachments.get(pane_id).and_then(|a| {
                let fit = a.fit.as_ref()?;
                if fit.lease.is_some() || fit.retiring_session.is_some() {
                    return None;
                }
                Some((
                    a.mirror_session_id,
                    fit.slot,
                    a.clients.iter().cloned().collect::<Vec<_>>(),
                    fit.blocked.clone(),
                ))
            })
        else {
            return;
        };
        if let Some(msid) = mirror_session {
            let _ = self
                .runner
                .control(msid, SessionCommand::SuspendScreen(false));
        }
        for (waiting, holder) in blocked {
            if holder == FitBlockedKind::Retrying {
                continue;
            }
            self.fit_pane(pane_id, &waiting, false, true);
            if self
                .attachments
                .get(pane_id)
                .and_then(|a| a.fit.as_ref())
                .is_some_and(|f| f.lease.is_some())
            {
                return;
            }
        }
        for member in members {
            let is_interact = self
                .clients
                .get(&member)
                .is_some_and(|c| c.mode == ClientRole::Interact);
            if !is_interact {
                continue;
            }
            if slot == Some(FitSlotState::Uncertain) {
                self.fit_input_unavailable(&member, pane_id);
            } else if slot.is_none()
                && !self
                    .attachments
                    .get(pane_id)
                    .and_then(|a| a.fit.as_ref())
                    .is_some_and(|f| f.blocked.contains_key(&member))
            {
                self.send_to_client(
                    &member,
                    ServerMessage::InputReady {
                        pane_id: pane_id.to_string(),
                        ready: None,
                    },
                );
            }
        }
    }

    fn fit_pane(&mut self, pane_id: &str, owner: &str, takeover: bool, retry_failure: bool) {
        let Some((fit_grid, keep_size, is_interact, is_closing, read_only)) =
            self.clients.get(owner).and_then(|c| {
                let claim = c.attached.get(pane_id)?;
                Some((
                    claim.fit_grid,
                    claim.keep_size,
                    c.mode == ClientRole::Interact,
                    c.closing,
                    c.read_only,
                ))
            })
        else {
            return;
        };
        let Some(grid) = fit_grid else {
            return;
        };
        if !grid.drives || keep_size || read_only || is_closing || !is_interact {
            return;
        }
        let Some((has_client, has_blocked, current_owner, slot, blocked_kind, retiring)) =
            self.attachments.get(pane_id).and_then(|a| {
                let fit = a.fit.as_ref()?;
                Some((
                    a.clients.contains(owner),
                    fit.blocked.contains_key(owner),
                    fit.lease.as_ref().map(|l| l.owner.clone()),
                    fit.slot,
                    fit.blocked.get(owner).copied(),
                    fit.retiring_session,
                ))
            })
        else {
            return;
        };
        if !has_client {
            return;
        }
        if takeover && !has_blocked {
            return;
        }
        if !takeover
            && let Some(ref cur) = current_owner
            && cur != owner
        {
            self.fit_held(pane_id, owner, FitBlockedKind::Local);
            return;
        }
        if current_owner.as_deref() == Some(owner) {
            if let Some(a) = self.attachments.get_mut(pane_id)
                && let Some(lease) = a.fit.as_mut().and_then(|f| f.lease.as_mut())
                && (lease.cols != grid.cols || lease.rows != grid.rows)
            {
                lease.cols = grid.cols;
                lease.rows = grid.rows;
                if let Some(sid) = lease.session_id {
                    let _ = self.runner.control(
                        sid,
                        SessionCommand::Resize(Geometry::new(grid.cols, grid.rows)),
                    );
                }
            }
            return;
        }

        if let Some(a) = self.attachments.get_mut(pane_id) {
            self.timers.cancel(a.retry_timer.take());
        }
        let known_external = blocked_kind == Some(FitBlockedKind::External);
        let take_external = takeover
            && current_owner.is_none()
            && slot == Some(FitSlotState::Held)
            && known_external;
        if has_blocked
            && let Some(fit) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.fit.as_mut())
        {
            fit.blocked
                .insert(owner.to_string(), FitBlockedKind::Retrying);
        }
        if let Some(prev_owner) = current_owner {
            self.fit_held(pane_id, &prev_owner, FitBlockedKind::Local);
            self.retire_fit(pane_id, None, false);
        }

        let lease_id = self.next_lease_id();
        let lease = FitLease {
            lease_id,
            owner: owner.to_string(),
            session_id: None,
            granted: false,
            cols: grid.cols,
            rows: grid.rows,
            initial_cols: grid.cols,
            initial_rows: grid.rows,
            take_external,
            known_external,
            retry_failure,
            read_deadline: None,
            read_retries: 0,
        };
        let members: Vec<ClientId> = if let Some(a) = self.attachments.get_mut(pane_id) {
            if let Some(fit) = a.fit.as_mut() {
                fit.lease = Some(lease);
                fit.epoch = fit.epoch.saturating_add(1);
            }
            a.clients.iter().cloned().collect()
        } else {
            return;
        };

        for member in members {
            self.callbacks.hold_pending(&member, Some(pane_id));
            let is_member_interact = self
                .clients
                .get(&member)
                .is_some_and(|c| c.mode == ClientRole::Interact);
            if !is_member_interact {
                continue;
            }
            if member == owner {
                self.send_to_client(
                    &member,
                    ServerMessage::InputReady {
                        pane_id: pane_id.to_string(),
                        ready: Some(false),
                    },
                );
            } else {
                let blocked_or_slot = self
                    .attachments
                    .get(pane_id)
                    .and_then(|a| a.fit.as_ref())
                    .is_some_and(|f| f.slot.is_some() || f.blocked.contains_key(&member));
                if !blocked_or_slot {
                    self.send_to_client(
                        &member,
                        ServerMessage::Error {
                            code: "input_not_ready".to_string(),
                            message: "Another viewer is opening this Windows terminal for input."
                                .to_string(),
                            pane_id: Some(pane_id.to_string()),
                        },
                    );
                }
            }
        }

        if retiring.is_none() {
            self.start_fit_session(pane_id);
        }
    }

    fn start_fit_session(&mut self, pane_id: &str) {
        let Some((spec, mirror_session)) = self.attachments.get(pane_id).and_then(|a| {
            let fit = a.fit.as_ref()?;
            let lease = fit.lease.as_ref()?;
            Some((
                WindowsControlSpec {
                    pane_id: pane_id.to_string(),
                    command: fit.command.clone(),
                    socket: fit.socket.clone(),
                    target: fit.terminal.clone(),
                    takeover: lease.take_external,
                    cols: lease.cols,
                    rows: lease.rows,
                },
                a.mirror_session_id,
            ))
        }) else {
            return;
        };
        if let Some(msid) = mirror_session {
            let _ = self
                .runner
                .control(msid, SessionCommand::SuspendScreen(true));
        }
        match self.runner.spawn_windows_control(spec) {
            Ok(sid) => {
                if let Some(lease) = self
                    .attachments
                    .get_mut(pane_id)
                    .and_then(|a| a.fit.as_mut())
                    .and_then(|f| f.lease.as_mut())
                {
                    lease.session_id = Some(sid);
                }
            }
            Err(_) => {
                if let Some(fit) = self
                    .attachments
                    .get_mut(pane_id)
                    .and_then(|a| a.fit.as_mut())
                {
                    fit.slot = Some(FitSlotState::Uncertain);
                }
                self.retire_fit(pane_id, None, false);
            }
        }
    }

    /// Releases all Windows fit leases and draining Windows control sessions owned by `client_id`.
    pub fn release_fit(&mut self, client_id: &str) {
        let draining_to_kill: Vec<u64> = self
            .draining_attachments
            .values()
            .filter(|d| d.owner == client_id && d.is_windows_control)
            .map(|d| d.session_id)
            .collect();
        for sid in draining_to_kill {
            let _ = self.runner.control(sid, SessionCommand::Kill);
        }
        let panes: Vec<PaneId> = self
            .clients
            .get_mut(client_id)
            .map(|c| {
                for claim in c.attached.values_mut() {
                    if let Some(grid) = claim.fit_grid.as_mut() {
                        grid.drives = false;
                    }
                }
                c.attached.keys().cloned().collect()
            })
            .unwrap_or_default();
        for pane_id in panes {
            if self
                .attachments
                .get(&pane_id)
                .is_some_and(|a| a.kind == AttachmentKind::Mirror)
            {
                self.retire_fit(&pane_id, Some(client_id), false);
            }
        }
    }

    // ---------------------------------------------------------------------
    // Attachment lifecycle: close, move, resize, repaint, detach
    // ---------------------------------------------------------------------

    /// Closes and tears down a pane's attachment (and any draining session if `left_by` is `None`).
    pub fn close_attachment(&mut self, pane_id: &str, left_by: Option<&str>) {
        if left_by.is_none()
            && let Some(draining) = self.draining_attachments.shift_remove(pane_id)
        {
            let _ = self
                .runner
                .control(draining.session_id, SessionCommand::Kill);
        }
        let Some(mut attachment) = self.attachments.shift_remove(pane_id) else {
            return;
        };
        let members: Vec<ClientId> = attachment.clients.iter().cloned().collect();
        for member in &members {
            self.callbacks.hold_pending(member, Some(pane_id));
        }

        // Cancel all timers owned by this attachment.
        self.timers.cancel_for_pane(pane_id);
        if let Some(attempt) = attachment.attempt.as_mut()
            && let Some(history) = attempt.history.as_mut()
        {
            let _ = history.cancel();
        }

        for member in &members {
            if let Some(client) = self.clients.get_mut(member) {
                client.attached.shift_remove(pane_id);
                client.conversation_interests.shift_remove(pane_id);
            }
            self.drop_output(member, pane_id);
        }
        self.release_conversation(pane_id);

        if attachment.kind == AttachmentKind::Mirror
            && let Some(fit) = attachment.fit.as_mut()
        {
            if let Some(lease) = fit.lease.take()
                && let Some(sid) = lease.session_id
            {
                let _ = self.runner.control(sid, SessionCommand::Kill);
                self.retiring_attachments
                    .entry(pane_id.to_string())
                    .or_default()
                    .push(sid);
            }
            if let Some(rsid) = fit.retiring_session.take() {
                self.retiring_attachments
                    .entry(pane_id.to_string())
                    .or_default()
                    .push(rsid);
            }
        }

        let draining = match (left_by, attachment.active_session_id()) {
            (Some(owner), Some(sid))
                if attachment.kind != AttachmentKind::Mirror
                    && attachment.ready
                    && !attachment.held =>
            {
                Some(DrainingAttachment {
                    owner: owner.to_string(),
                    session_id: sid,
                    is_windows_control: false,
                })
            }
            _ => None,
        };

        if let Some(sid) = attachment.active_session_id() {
            self.retiring_attachments
                .entry(pane_id.to_string())
                .or_default()
                .push(sid);
            if let Some(drain) = draining {
                let _ = attachment.set_lifecycle(ProcessLifecycleState::Draining);
                self.draining_attachments.insert(pane_id.to_string(), drain);
                let _ = self.runner.control(sid, SessionCommand::Leave);
            } else {
                let _ = attachment.set_lifecycle(ProcessLifecycleState::Exited);
                let _ = self.runner.control(sid, SessionCommand::Kill);
            }
        }
    }

    /// Closes all active and draining attachments (used during server shutdown).
    pub fn close_attachments(&mut self) {
        let active: Vec<PaneId> = self.attachments.keys().cloned().collect();
        for pane_id in active {
            self.close_attachment(&pane_id, None);
        }
        let draining: Vec<PaneId> = self.draining_attachments.keys().cloned().collect();
        for pane_id in draining {
            self.close_attachment(&pane_id, None);
        }
    }

    /// Signals that a retiring or draining session has completely exited, unblocking any waiting attaches.
    pub fn on_session_exited(&mut self, session_id: u64) {
        self.draining_attachments
            .retain(|_, d| d.session_id != session_id);
        let mut empty_panes = Vec::new();
        for (pane_id, sessions) in &mut self.retiring_attachments {
            sessions.retain(|&sid| sid != session_id);
            if sessions.is_empty() {
                empty_panes.push(pane_id.clone());
            }
        }
        for pane_id in empty_panes {
            self.retiring_attachments.shift_remove(&pane_id);
        }
        // Also check Windows fit retiring sessions
        let fit_resumed: Vec<PaneId> = self
            .attachments
            .iter_mut()
            .filter_map(|(pane_id, a)| {
                let fit = a.fit.as_mut()?;
                if fit.retiring_session == Some(session_id) {
                    fit.retiring_session = None;
                    Some(pane_id.clone())
                } else {
                    None
                }
            })
            .collect();
        for pane_id in fit_resumed {
            if self
                .attachments
                .get(&pane_id)
                .and_then(|a| a.fit.as_ref())
                .is_some_and(|f| f.lease.is_some())
            {
                self.start_fit_session(&pane_id);
            } else {
                self.resume_mirror_after_fit(&pane_id);
            }
        }
    }

    /// Handles herdr moving a pane from `from` to `to` (#1503): ends `from`'s attach with `pty-exit`
    /// and transfers its exit wait to `to` so `to`'s first attach waits for the old process to exit.
    pub fn pane_moved(&mut self, from: &str, to: &str) {
        if from == to {
            return;
        }
        if self.draining_attachments.contains_key(from) {
            self.close_attachment(from, None);
        }
        if self.attachments.contains_key(from) {
            self.flush_core_history(from);
            self.broadcast(
                from,
                ServerMessage::PtyExit {
                    pane_id: from.to_string(),
                    code: None,
                },
            );
            self.close_attachment(from, None);
        }
        if let Some(sessions) = self.retiring_attachments.get(from).cloned() {
            let entry = self.retiring_attachments.entry(to.to_string()).or_default();
            for sid in sessions {
                if !entry.contains(&sid) {
                    entry.push(sid);
                }
            }
        } else {
            self.pending_moves
                .entry(from.to_string())
                .or_default()
                .push(to.to_string());
        }
    }

    /// Returns whether `pane_id` currently has retiring sessions blocking a new attach.
    #[must_use]
    pub fn is_retiring(&self, pane_id: &str) -> bool {
        self.retiring_attachments
            .get(pane_id)
            .is_some_and(|v| !v.is_empty())
    }

    fn drive_pty(&mut self, pane_id: &str, client_id: &str, cols: u16, rows: u16) {
        if let Some(claim) = self
            .clients
            .get_mut(client_id)
            .and_then(|c| c.attached.get_mut(pane_id))
        {
            claim.keep_size = false;
        }
        if let Some(attachment) = self.attachments.get_mut(pane_id)
            && attachment.kind != AttachmentKind::Mirror
        {
            attachment.grids.shift_remove(client_id);
            attachment
                .grids
                .insert(client_id.to_string(), Geometry::new(cols, rows));
            attachment.driver = Some(client_id.to_string());
        }
        self.resize_pty(pane_id, cols, rows);
    }

    /// Schedules a coalesced SIGWINCH repaint for a non-mirror attachment.
    pub fn request_repaint(&mut self, pane_id: &str) {
        let now = self.clock.now_ms();
        let Some(delay) = self.attachments.get(pane_id).and_then(|a| {
            if a.kind == AttachmentKind::Mirror || a.repaint_timer.is_some() {
                return None;
            }
            let cooldown = a.repainted_at.map_or(0, |t| {
                t.saturating_add(REPAINT_MIN_INTERVAL_MS)
                    .saturating_sub(now)
            });
            Some(REPAINT_COALESCE_MS.max(cooldown))
        }) else {
            return;
        };
        let tid = self.timers.schedule(
            now.saturating_add(delay),
            TimerKind::Repaint {
                pane_id: pane_id.to_string(),
            },
        );
        if let Some(a) = self.attachments.get_mut(pane_id) {
            a.repaint_timer = Some(tid);
        }
    }

    fn resize_pty(&mut self, pane_id: &str, cols: u16, rows: u16) {
        let should_resize = self.attachments.get(pane_id).is_some_and(|a| {
            a.kind != AttachmentKind::Mirror && (a.cols != cols || a.rows != rows)
        });
        if !should_resize {
            return;
        }
        self.flush_core_history(pane_id);
        let now = self.clock.now_ms();
        let Some(session_id) = self.attachments.get_mut(pane_id).and_then(|a| {
            a.cols = cols;
            a.rows = rows;
            a.resizes = a.resizes.saturating_add(1);
            a.resized_to.push(format!("{cols}x{rows}"));
            if a.resized_to.len() > 16 {
                let excess = a.resized_to.len() - 16;
                a.resized_to.drain(0..excess);
            }
            self.timers.cancel(a.repaint_timer.take());
            a.repainted_at = Some(now);
            a.active_session_id()
        }) else {
            return;
        };
        let _ = self.runner.control(
            session_id,
            SessionCommand::Resize(Geometry::new(cols, rows)),
        );
        self.broadcast(
            pane_id,
            ServerMessage::PaneGeometry {
                pane_id: pane_id.to_string(),
                cols,
                rows,
                fixed: None,
                windows_fit: None,
            },
        );
    }

    fn detach_internal(&mut self, pane_id: &str, client_id: &str, own: bool) {
        self.callbacks
            .hold_pending(&client_id.to_string(), Some(pane_id));
        if let Some(client) = self.clients.get_mut(client_id) {
            client.conversation_interests.shift_remove(pane_id);
        }
        self.drop_output(client_id, pane_id);
        self.release_conversation(pane_id);

        let Some((was_attached, is_mirror, remaining_clients, suspend_mirror_screen)) =
            self.attachments.get_mut(pane_id).map(|a| {
                let was = a.clients.shift_remove(client_id);
                a.stalled.shift_remove(client_id);
                a.grids.shift_remove(client_id);
                let mut suspend = false;
                if a.kind == AttachmentKind::Mirror {
                    a.unscreened.shift_remove(client_id);
                    if let Some(fit) = a.fit.as_mut() {
                        fit.blocked.shift_remove(client_id);
                        if fit.passive_mirrors.shift_remove(client_id)
                            && fit.passive_mirrors.is_empty()
                            && fit.lease.as_ref().is_some_and(|l| l.granted)
                        {
                            suspend = true;
                        }
                    }
                }
                if a.driver.as_deref() == Some(client_id) {
                    a.driver = None;
                }
                (
                    was,
                    a.kind == AttachmentKind::Mirror,
                    a.clients.len(),
                    suspend,
                )
            })
        else {
            return;
        };

        if suspend_mirror_screen
            && let Some(msid) = self
                .attachments
                .get(pane_id)
                .and_then(|a| a.mirror_session_id)
        {
            let _ = self
                .runner
                .control(msid, SessionCommand::SuspendScreen(true));
        }
        if is_mirror {
            self.retire_fit(pane_id, Some(client_id), own && was_attached);
        }
        if remaining_clients == 0 {
            self.close_attachment(
                pane_id,
                if own && was_attached {
                    Some(client_id)
                } else {
                    None
                },
            );
        } else {
            self.reconcile_output(pane_id);
        }
    }

    /// Detaches all panes claimed by `client_id` and kills any draining attachments it owns.
    pub fn detach_claimed(&mut self, client_id: &str) {
        let panes: Vec<PaneId> = self
            .clients
            .get(client_id)
            .map(|c| c.attached.keys().cloned().collect())
            .unwrap_or_default();
        for pane_id in panes {
            self.detach_internal(&pane_id, client_id, false);
        }
        let draining_panes: Vec<(PaneId, u64)> = self
            .draining_attachments
            .iter()
            .filter(|(_, d)| d.owner == client_id)
            .map(|(p, d)| (p.clone(), d.session_id))
            .collect();
        for (pane_id, sid) in draining_panes {
            self.draining_attachments.shift_remove(&pane_id);
            let _ = self.runner.control(sid, SessionCommand::Kill);
        }
    }

    /// Drops all claims, conversation watches/interests, dirty previews, and output windows for `client_id`.
    pub fn drop_claims(&mut self, client_id: &str) {
        self.dirty_previews.shift_remove(client_id);
        let (followed, output_panes): (Vec<PaneId>, Vec<PaneId>) =
            if let Some(client) = self.clients.get_mut(client_id) {
                client.attached.clear();
                client.conversation_interests.clear();
                let watched: Vec<PaneId> = client.conversation_watches.drain(..).collect();
                let outs: Vec<PaneId> = client.output.keys().cloned().collect();
                (watched, outs)
            } else {
                return;
            };
        for pane_id in followed {
            self.release_conversation(&pane_id);
        }
        for pane_id in output_panes {
            self.drop_output(client_id, &pane_id);
        }
    }

    /// Pokes a mirror attachment to trigger an immediate poll.
    pub fn poke(&mut self, pane_id: &str) {
        if let Some(msid) = self
            .attachments
            .get(pane_id)
            .filter(|a| a.kind == AttachmentKind::Mirror)
            .and_then(|a| a.mirror_session_id)
        {
            let _ = self.runner.control(msid, SessionCommand::Poke);
        }
    }

    // ---------------------------------------------------------------------
    // Sighting & Input Guards (`sight` in terminals.ts)
    // ---------------------------------------------------------------------

    /// Captures a [`TerminalSighting`] for `client_id` on `pane_id`.
    #[must_use]
    pub fn sight(&self, client_id: &str, pane_id: &str) -> TerminalSighting {
        let attachment = self.attachments.get(pane_id);
        let seen_member = attachment.is_some_and(|a| a.clients.contains(client_id));
        let fit = attachment
            .filter(|a| a.kind == AttachmentKind::Mirror)
            .and_then(|a| a.fit.as_ref());
        let fit_lease = fit.and_then(|f| f.lease.as_ref());
        let session_id = if seen_member {
            fit_lease
                .and_then(|l| l.session_id)
                .or_else(|| attachment.and_then(PaneAttachment::active_session_id))
        } else {
            None
        };
        let claim_id = self
            .clients
            .get(client_id)
            .and_then(|c| c.attached.get(pane_id))
            .map(|c| c.claim_id);
        TerminalSighting {
            client_id: client_id.to_string(),
            pane_id: pane_id.to_string(),
            origin_attachment_id: if seen_member {
                attachment.map(|a| a.attachment_id)
            } else {
                None
            },
            pty_session_id: session_id,
            claim_id,
            windows: fit.is_some(),
            fit_epoch: fit.map(|f| f.epoch),
            fit_lease_id: fit_lease.map(|l| l.lease_id),
            seen_member,
        }
    }

    /// Computes live [`SightingFacts`] for a previously captured [`TerminalSighting`].
    #[must_use]
    pub fn sighting_facts(&self, sighting: &TerminalSighting) -> SightingFacts {
        let now_attachment = self.attachments.get(&sighting.pane_id);
        let now_claim_id = self
            .clients
            .get(&sighting.client_id)
            .and_then(|c| c.attached.get(&sighting.pane_id))
            .map(|c| c.claim_id);

        let same_attachment = match (now_attachment, sighting.origin_attachment_id) {
            (Some(a), Some(id)) => a.attachment_id == id,
            (None, None) => !sighting.seen_member,
            _ => false,
        };
        let seen_attachment = if same_attachment {
            now_attachment
        } else {
            None
        };
        let current_session = seen_attachment.and_then(|a| {
            a.fit
                .as_ref()
                .and_then(|f| f.lease.as_ref())
                .and_then(|l| l.session_id)
                .or_else(|| a.active_session_id())
        });

        let mut facts = SightingFacts {
            attached: now_attachment.is_some(),
            origin: sighting.seen_member,
            same_attachment,
            same_pty: sighting.pty_session_id.is_some()
                && current_session == sighting.pty_session_id,
            same_claim: now_claim_id == sighting.claim_id,
            claimed: now_claim_id.is_some(),
            member: seen_attachment.is_some_and(|a| a.clients.contains(&sighting.client_id)),
            ready: seen_attachment.is_some_and(|a| a.ready),
            held: seen_attachment.is_some_and(|a| a.held),
            current_held: now_attachment.is_some_and(|a| a.held),
            mirror: seen_attachment.is_some_and(|a| a.kind == AttachmentKind::Mirror),
            cols: seen_attachment.map(|a| a.cols),
        };

        if let Some(active_fit) = now_attachment
            .filter(|a| a.kind == AttachmentKind::Mirror)
            .and_then(|a| a.fit.as_ref())
            && (active_fit.lease.is_some()
                || active_fit.retiring_session.is_some()
                || active_fit.slot.is_some()
                || active_fit.blocked.contains_key(&sighting.client_id)
                || Some(active_fit.epoch) != sighting.fit_epoch)
        {
            let own = active_fit
                .lease
                .as_ref()
                .is_some_and(|l| l.owner == sighting.client_id && l.granted);
            facts.same_pty =
                facts.same_pty && sighting.windows && Some(active_fit.epoch) == sighting.fit_epoch;
            facts.same_claim = facts.same_claim && facts.same_pty;
            facts.ready = facts.ready && own;
            facts.member = facts.member && own;
            facts.held = !own;
            facts.current_held = !own;
            facts.mirror = false;
        }

        facts
    }

    /// Writes input through a previously captured [`TerminalSighting`].
    pub fn write_sighting(
        &mut self,
        sighting: &TerminalSighting,
        data: &str,
        automatic: bool,
    ) -> bool {
        let Some(a) = self.attachments.get(&sighting.pane_id) else {
            return false;
        };
        if let Some(fit) = a.fit.as_ref() {
            if Some(fit.epoch) != sighting.fit_epoch
                || fit.retiring_session.is_some()
                || fit.slot.is_some()
                || fit.blocked.contains_key(&sighting.client_id)
            {
                return false;
            }
            if let Some(lease_id) = sighting.fit_lease_id {
                let Some(lease) = fit.lease.as_ref() else {
                    return false;
                };
                if lease.lease_id != lease_id || lease.owner != sighting.client_id {
                    return false;
                }
                let Some(sid) = lease.session_id else {
                    return false;
                };
                return self
                    .runner
                    .control(
                        sid,
                        SessionCommand::Write {
                            data: data.to_string(),
                            automatic: false,
                        },
                    )
                    .unwrap_or(false);
            }
        }
        let Some(sid) = sighting.pty_session_id else {
            return false;
        };
        let is_core = a.kind == AttachmentKind::Core;
        self.runner
            .control(
                sid,
                SessionCommand::Write {
                    data: data.to_string(),
                    automatic: is_core && automatic,
                },
            )
            .unwrap_or(false)
    }

    // ---------------------------------------------------------------------
    // Spawning attachments (`spawnAttachment` in terminal-process.ts)
    // ---------------------------------------------------------------------

    fn spawn_attachment(
        &mut self,
        pane_id: &str,
        cols: u16,
        rows: u16,
        for_observer: bool,
    ) -> Result<(), TerminalError> {
        if self.stopped {
            return Err(TerminalError::ServerStopped);
        }
        let mirrored = !self.probe.terminal_attach_supported()?;
        let snapshot = self.probe.session_snapshot(None)?;
        let info = terminal_info_for(&snapshot, pane_id)?;
        if self.stopped {
            return Err(TerminalError::ServerStopped);
        }

        let spawn_cols = if for_observer || mirrored {
            info.rect.map_or(80, |r| r.width)
        } else {
            cols
        };
        let spawn_rows = if for_observer || mirrored {
            info.rect.map_or(24, |r| r.height)
        } else {
            rows
        };

        let attachment_id = self.next_attachment_id();

        if mirrored {
            let socket = self.probe.herdr_socket_path()?;
            let native_cmd = self.probe.native_control(&socket)?;
            if self.stopped {
                return Err(TerminalError::ServerStopped);
            }
            let session_id = self.runner.spawn_mirror(MirrorSpawnSpec {
                pane_id: pane_id.to_string(),
                terminal_id: info.terminal_id.clone(),
                cols: spawn_cols,
                rows: spawn_rows,
            })?;
            let mut attachment = PaneAttachment::new(
                attachment_id,
                pane_id.to_string(),
                info.terminal_id.clone(),
                info.engine,
                AttachmentKind::Mirror,
                spawn_cols,
                spawn_rows,
            );
            attachment.mirror_session_id = Some(session_id);
            if let Some(command) = native_cmd {
                attachment.fit = Some(FitState {
                    command,
                    terminal: info.terminal_id,
                    socket,
                    lease: None,
                    retiring_session: None,
                    epoch: 0,
                    slot: None,
                    blocked: IndexMap::new(),
                    passive_mirrors: IndexSet::new(),
                });
            }
            self.attachments.insert(pane_id.to_string(), attachment);
            return Ok(());
        }

        let on_core = self.probe.is_core_runtime();
        let kind = if on_core {
            AttachmentKind::Core
        } else {
            AttachmentKind::Pty
        };
        let attachment = PaneAttachment::new(
            attachment_id,
            pane_id.to_string(),
            info.terminal_id,
            info.engine,
            kind,
            spawn_cols,
            spawn_rows,
        );
        self.attachments.insert(pane_id.to_string(), attachment);
        if let Err(err) = self.start_pty_attempt(pane_id) {
            self.attachments.shift_remove(pane_id);
            return Err(err);
        }
        Ok(())
    }

    fn may_take_over(&self, pane_id: &str, client_id: Option<&str>) -> Option<ClientId> {
        let cid = client_id?;
        let attachment = self.attachments.get(pane_id)?;
        let client = self.clients.get(cid)?;
        if attachment.clients.contains(cid)
            && client.mode == ClientRole::Interact
            && !client.closing
        {
            Some(cid.to_string())
        } else {
            None
        }
    }

    fn start_pty_attempt(&mut self, pane_id: &str) -> Result<u64, TerminalError> {
        let on_core = self.probe.is_core_runtime();
        let command = resolve_attach_binary(&mut self.probe)?;
        let (terminal_id, cols, rows, resizes, taking_over) = {
            let takeover_candidate = self
                .attachments
                .get(pane_id)
                .and_then(|a| a.takeover.clone());
            let taking_over = self.may_take_over(pane_id, takeover_candidate.as_deref());
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return Err(TerminalError::PaneNotFound {
                    pane_id: pane_id.to_string(),
                });
            };
            a.takeover = None;
            a.trying = true;
            a.kind = if on_core {
                AttachmentKind::Core
            } else {
                AttachmentKind::Pty
            };
            a.replay_prefix = if on_core {
                Some(CLEAR_JOINER_HISTORY.to_string())
            } else {
                None
            };
            (
                a.terminal_id.clone(),
                a.cols,
                a.rows,
                a.resizes,
                taking_over,
            )
        };

        let session_id = if on_core {
            self.runner.spawn_core(CoreSpawnSpec {
                pane_id: pane_id.to_string(),
                terminal_id,
                cols,
                rows,
            })?
        } else {
            let mut args = vec!["terminal".to_string(), "attach".to_string(), terminal_id];
            if taking_over.is_some() {
                args.push("--takeover".to_string());
            }
            let socket = self.probe.herdr_socket_path()?;
            let leave_chord = if self.probe.is_windows() {
                None
            } else {
                Some(ATTACH_LEAVE_KEYS.to_string())
            };
            self.runner.spawn_pty(PtySpawnSpec {
                pane_id: pane_id.to_string(),
                command,
                args,
                env: vec![("HERDR_SOCKET_PATH".to_string(), socket)],
                cols,
                rows,
                leave_chord,
            })?
        };

        let attempt = PtyAttemptState::new(session_id, on_core, taking_over, resizes, cols, rows);
        if let Some(a) = self.attachments.get_mut(pane_id) {
            a.attempt = Some(attempt);
            let _ = a.set_lifecycle(ProcessLifecycleState::Probing);
        }
        Ok(session_id)
    }

    // ---------------------------------------------------------------------
    // Protocol Frame Handlers (`terminalFrames` in terminals.ts)
    // ---------------------------------------------------------------------

    /// Handles a client `attach` frame.
    pub fn handle_attach(
        &mut self,
        client_id: &str,
        req: &AttachRequest,
    ) -> Result<(), TerminalError> {
        if !self.clients.contains_key(client_id) {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        }
        if let Some(fc) = req.flow_control.as_deref()
            && fc != "ack"
        {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "invalid_flow_control".to_string(),
                    message: "flow_control must be ack".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::InvalidFlowControl {
                value: fc.to_string(),
            });
        }
        let Some(geometry) = valid_geometry(req.cols, req.rows) else {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "invalid_geometry".to_string(),
                    message: "cols and rows must be integers in 1..1000".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::InvalidGeometry {
                cols: req.cols as i64,
                rows: req.rows as i64,
            });
        };

        let is_observe = self
            .clients
            .get(client_id)
            .is_some_and(|c| c.mode == ClientRole::Observe);
        let claim_id = self
            .clients
            .get(client_id)
            .and_then(|c| c.attached.get(&req.pane_id))
            .map(|c| c.claim_id)
            .unwrap_or_else(|| self.next_claim_id());
        let fit_grid = if req.windows_fit {
            Some(FitGrid {
                cols: geometry.cols,
                rows: geometry.rows,
                drives: !req.keep_size && !is_observe,
            })
        } else {
            None
        };
        let receipt_resume_id = req
            .receipt_resume_id
            .as_deref()
            .filter(|id| is_valid_receipt_resume_id(id))
            .map(str::to_string);

        if let Some(client) = self.clients.get_mut(client_id) {
            let entry = client
                .attached
                .entry(req.pane_id.clone())
                .or_insert_with(|| AttachClaim {
                    claim_id,
                    keep_size: req.keep_size,
                    receipt_resume_id: None,
                    fit_grid: None,
                });
            entry.keep_size = req.keep_size;
            entry.fit_grid = fit_grid;
            if let Some(rid) = receipt_resume_id {
                entry.receipt_resume_id = Some(rid);
            }
        }

        if !self.attachments.contains_key(&req.pane_id) {
            if let Err(err) = self.spawn_attachment(
                &req.pane_id,
                geometry.cols,
                geometry.rows,
                is_observe || req.keep_size,
            ) {
                if let Some(client) = self.clients.get_mut(client_id)
                    && client
                        .attached
                        .get(&req.pane_id)
                        .is_some_and(|c| c.claim_id == claim_id)
                {
                    client.attached.shift_remove(&req.pane_id);
                    client.conversation_interests.shift_remove(&req.pane_id);
                }
                self.release_conversation(&req.pane_id);
                return Err(err);
            }
            // If `pane_moved` happened before this pane finished spawning, transfer retirement now.
            if let Some(targets) = self.pending_moves.shift_remove(&req.pane_id) {
                for target in targets {
                    self.pane_moved(&req.pane_id, &target);
                }
            }
        }

        let client_valid = self.clients.get(client_id).is_some_and(|c| {
            !c.closing
                && c.attached
                    .get(&req.pane_id)
                    .is_some_and(|cl| cl.claim_id == claim_id)
        });
        if self.stopped || !client_valid {
            self.release_unclaimed(&req.pane_id);
            return Ok(());
        }

        if !self.attachments.contains_key(&req.pane_id) {
            if let Some(client) = self.clients.get_mut(client_id) {
                client.attached.shift_remove(&req.pane_id);
                client.conversation_interests.shift_remove(&req.pane_id);
            }
            self.release_conversation(&req.pane_id);
            self.send_to_client(
                client_id,
                ServerMessage::PtyExit {
                    pane_id: req.pane_id.clone(),
                    code: None,
                },
            );
            return Ok(());
        }

        let already_attached = self
            .attachments
            .get(&req.pane_id)
            .is_some_and(|a| a.clients.contains(client_id));

        if !already_attached {
            self.flush_core_history(&req.pane_id);
        }

        if !self.attachments.contains_key(&req.pane_id) {
            if let Some(client) = self.clients.get_mut(client_id) {
                client.attached.shift_remove(&req.pane_id);
                client.conversation_interests.shift_remove(&req.pane_id);
            }
            self.release_conversation(&req.pane_id);
            self.send_to_client(
                client_id,
                ServerMessage::PtyExit {
                    pane_id: req.pane_id.clone(),
                    code: None,
                },
            );
            return Ok(());
        }

        if let Some(a) = self.attachments.get_mut(&req.pane_id) {
            a.clients.insert(client_id.to_string());
        }

        if !already_attached && req.flow_control.as_deref() == Some("ack") {
            self.drop_output(client_id, &req.pane_id);
            let stream_id = self.next_stream_id();
            let comp = if offers_zstd(req.compress.as_deref()) {
                self.runner.create_zstd()
            } else {
                None
            };
            if let Some(client) = self.clients.get_mut(client_id) {
                client
                    .output
                    .insert(req.pane_id.clone(), OutputWindow::new(stream_id, comp));
            }
        }

        let is_mirror_with_fit = self
            .attachments
            .get(&req.pane_id)
            .is_some_and(|a| a.kind == AttachmentKind::Mirror && a.fit.is_some());
        if is_mirror_with_fit {
            let drives_fit = fit_grid.is_some_and(|g| g.drives) && !req.keep_size;
            if !drives_fit {
                self.retire_fit(&req.pane_id, Some(client_id), false);
            } else {
                self.fit_pane(&req.pane_id, client_id, false, true);
            }
        }

        let (
            kind,
            cols,
            rows,
            ready,
            held,
            recovering,
            truncated,
            alternate,
            replay_prefix,
            fit_owner,
            fit_granted,
            has_fit,
            fit_retiring,
            fit_slot,
            fit_blocked_client,
            passive_mirror,
            mirror_current,
            replay_text,
        ) = {
            let Some(a) = self.attachments.get(&req.pane_id) else {
                return Ok(());
            };
            let fit = a.fit.as_ref();
            let lease = fit.and_then(|f| f.lease.as_ref());
            (
                a.kind,
                a.cols,
                a.rows,
                a.ready,
                a.held,
                a.recovering,
                a.replay.truncated(),
                a.replay.alternate_screen(),
                a.replay_prefix.clone(),
                lease.map(|l| l.owner.clone()),
                lease.is_some_and(|l| l.granted),
                fit.is_some(),
                fit.is_some_and(|f| f.retiring_session.is_some()),
                fit.and_then(|f| f.slot),
                fit.is_some_and(|f| f.blocked.contains_key(client_id)),
                fit.is_some_and(|f| f.passive_mirrors.contains(client_id)),
                a.mirror_current.clone(),
                a.replay.text(),
            )
        };

        if kind == AttachmentKind::Mirror
            && (fit_owner.as_deref() != Some(client_id) || fit_granted)
        {
            let offered = has_fit && fit_grid.is_some();
            self.send_to_client(
                client_id,
                ServerMessage::PaneGeometry {
                    pane_id: req.pane_id.clone(),
                    cols,
                    rows,
                    fixed: Some(fit_owner.as_deref() != Some(client_id)),
                    windows_fit: if offered { Some(true) } else { None },
                },
            );
        }

        let mut is_passive = passive_mirror;
        if !already_attached
            && fit_granted
            && fit_owner.as_deref() != Some(client_id)
            && kind == AttachmentKind::Mirror
            && truncated
            && let Some(a) = self.attachments.get_mut(&req.pane_id)
        {
            if let Some(fit) = a.fit.as_mut() {
                fit.passive_mirrors.insert(client_id.to_string());
                is_passive = true;
            }
            if let Some(msid) = a.mirror_session_id {
                let _ = self
                    .runner
                    .control(msid, SessionCommand::SuspendScreen(false));
            }
        }

        let tail = if kind == AttachmentKind::Mirror && (!fit_granted || is_passive) {
            mirror_current.unwrap_or_default()
        } else {
            replay_text
        };

        let drives = !is_observe && !req.keep_size;
        if kind != AttachmentKind::Mirror && !drives {
            self.send_to_client(
                client_id,
                ServerMessage::PaneGeometry {
                    pane_id: req.pane_id.clone(),
                    cols,
                    rows,
                    fixed: None,
                    windows_fit: None,
                },
            );
        }

        let clear = if kind != AttachmentKind::Mirror && truncated {
            replay_prefix.unwrap_or_default()
        } else {
            String::new()
        };
        let replay = if tail.is_empty() || clear.is_empty() {
            tail
        } else if alternate {
            tail.replacen("\x1b[?1049l", &clear, 1)
        } else {
            format!("{clear}{tail}")
        };

        if !already_attached && recovering {
            self.send_to_client(
                client_id,
                ServerMessage::OutputRecovering {
                    pane_id: req.pane_id.clone(),
                },
            );
        }

        if !already_attached && !replay.is_empty() {
            let now = self.clock.now_ms();
            if let Some(client) = self.clients.get_mut(client_id) {
                let ahead = client.backlog();
                let large = client.large_ahead();
                if let Some(window) = client.output.get_mut(&req.pane_id) {
                    window.join(&replay, ahead, now, large);
                }
            }
            self.send_output(client_id, &req.pane_id, &replay, true);
            if kind != AttachmentKind::Mirror && ready && !held && truncated {
                self.request_repaint(&req.pane_id);
            }
        }

        if !already_attached
            && replay.is_empty()
            && kind == AttachmentKind::Mirror
            && let Some(a) = self.attachments.get_mut(&req.pane_id)
        {
            a.unscreened.insert(client_id.to_string());
        }

        if !already_attached && held {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "attach_held".to_string(),
                    message: ATTACH_HELD_MESSAGE.to_string(),
                    pane_id: Some(req.pane_id.clone()),
                },
            );
        }

        self.reconcile_output(&req.pane_id);
        if self.clients.get(client_id).is_none_or(|c| c.closing) {
            return Ok(());
        }

        let fit_blocks_ready = kind == AttachmentKind::Mirror
            && (fit_retiring || fit_slot.is_some() || fit_blocked_client);
        let fit_allows_ready =
            fit_owner.is_none() || (fit_owner.as_deref() == Some(client_id) && fit_granted);
        if ready && !held && fit_allows_ready && !fit_blocks_ready {
            self.send_to_client(
                client_id,
                ServerMessage::InputReady {
                    pane_id: req.pane_id.clone(),
                    ready: None,
                },
            );
        } else if kind == AttachmentKind::Mirror
            && fit_slot == Some(FitSlotState::Uncertain)
            && fit_owner.is_none()
            && !fit_retiring
            && !is_observe
        {
            self.fit_input_unavailable(client_id, &req.pane_id);
        }

        if !already_attached {
            self.callbacks
                .attached(&client_id.to_string(), &req.pane_id);
        }
        if kind == AttachmentKind::Mirror {
            return Ok(());
        }
        if drives {
            self.drive_pty(&req.pane_id, client_id, geometry.cols, geometry.rows);
        } else if let Some(a) = self.attachments.get_mut(&req.pane_id) {
            a.grids.shift_remove(client_id);
        }
        Ok(())
    }

    fn release_unclaimed(&mut self, pane_id: &str) {
        let Some(empty) = self.attachments.get(pane_id).map(|a| a.clients.is_empty()) else {
            return;
        };
        if !empty {
            return;
        }
        if self
            .clients
            .values()
            .any(|c| c.attached.contains_key(pane_id))
        {
            return;
        }
        self.close_attachment(pane_id, None);
    }

    /// Handles a client `take-over` frame.
    pub fn handle_take_over(
        &mut self,
        client_id: &str,
        pane_id: &str,
    ) -> Result<(), TerminalError> {
        let Some(client) = self.clients.get(client_id) else {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        };
        if client.mode == ClientRole::Observe {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "read_only".to_string(),
                    message: "this connection is in observe mode".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::ReadOnly {
                message: "this connection is in observe mode".to_string(),
            });
        }
        let kind = self
            .attachments
            .get(pane_id)
            .map(|a| (a.kind, a.clients.contains(client_id)));
        match kind {
            Some((AttachmentKind::Mirror, _)) => {
                self.fit_pane(pane_id, client_id, true, true);
            }
            Some((_, true)) => {
                self.request_pty_takeover(pane_id, client_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn request_pty_takeover(&mut self, pane_id: &str, client_id: &str) {
        let Some((held, trying)) = self.attachments.get(pane_id).map(|a| (a.held, a.trying)) else {
            return;
        };
        if !held {
            return;
        }
        if trying {
            if let Some(a) = self.attachments.get_mut(pane_id) {
                a.takeover_wanted = Some(client_id.to_string());
            }
            return;
        }
        if let Some(a) = self.attachments.get_mut(pane_id) {
            self.timers.cancel(a.retry_timer.take());
            a.takeover = Some(client_id.to_string());
        }
        self.again_pty(pane_id);
    }

    /// Handles a client `detach` frame.
    pub fn handle_detach(&mut self, client_id: &str, pane_id: &str) -> Result<(), TerminalError> {
        let Some(client) = self.clients.get_mut(client_id) else {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        };
        client.attached.shift_remove(pane_id);
        self.detach_internal(pane_id, client_id, true);
        Ok(())
    }

    /// Handles a client `conversation-watch` frame.
    pub fn handle_conversation_watch(
        &mut self,
        client_id: &str,
        req: &ConversationWatchRequest,
    ) -> Result<(), TerminalError> {
        if !self.clients.contains_key(client_id) {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        }
        if is_js_blank(&req.pane_id) {
            let msg = "pane_id must be a nonempty string, enabled a boolean and detached a boolean when given";
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "invalid_conversation_watch".to_string(),
                    message: msg.to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::InvalidConversationWatch {
                message: msg.to_string(),
            });
        }
        if req.detached == Some(true) {
            if !req.enabled {
                if let Some(c) = self.clients.get_mut(client_id) {
                    c.conversation_watches.shift_remove(&req.pane_id);
                }
                self.release_conversation(&req.pane_id);
                return Ok(());
            }
            let at_limit = self.clients.get(client_id).is_some_and(|c| {
                !c.conversation_watches.contains(&req.pane_id)
                    && c.conversation_watches.len() >= DETACHED_CONVERSATION_WATCHES
            });
            if at_limit {
                self.send_to_client(
                    client_id,
                    ServerMessage::Error {
                        code: "too_many_conversation_watches".to_string(),
                        message: format!(
                            "at most {DETACHED_CONVERSATION_WATCHES} detached conversation watches per connection"
                        ),
                        pane_id: Some(req.pane_id.clone()),
                    },
                );
                return Err(TerminalError::TooManyConversationWatches {
                    pane_id: req.pane_id.clone(),
                    limit: DETACHED_CONVERSATION_WATCHES,
                });
            }
            if let Some(c) = self.clients.get_mut(client_id) {
                c.conversation_watches.insert(req.pane_id.clone());
            }
            self.conversations.watch(&req.pane_id);
            return Ok(());
        }

        if req.enabled {
            let is_attached = self
                .clients
                .get(client_id)
                .is_some_and(|c| c.attached.contains_key(&req.pane_id));
            if !is_attached {
                self.send_to_client(
                    client_id,
                    ServerMessage::Error {
                        code: "not_attached".to_string(),
                        message: "conversation interest requires an attached pane".to_string(),
                        pane_id: Some(req.pane_id.clone()),
                    },
                );
                return Err(TerminalError::NotAttached {
                    pane_id: req.pane_id.clone(),
                });
            }
            if let Some(c) = self.clients.get_mut(client_id) {
                c.conversation_interests.insert(req.pane_id.clone());
            }
            self.conversations.watch(&req.pane_id);
        } else {
            if let Some(c) = self.clients.get_mut(client_id) {
                c.conversation_interests.shift_remove(&req.pane_id);
            }
            self.release_conversation(&req.pane_id);
        }
        Ok(())
    }

    /// Handles a client `pty-ack` frame.
    pub fn handle_pty_ack(
        &mut self,
        client_id: &str,
        req: &PtyAckRequest,
    ) -> Result<(), TerminalError> {
        let Some(client) = self.clients.get_mut(client_id) else {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        };
        if let Some(window) = client.output.get_mut(&req.pane_id)
            && window.id == req.stream_id
            && !window.acknowledge(&req.stream_id, req.offset)
        {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "invalid_ack".to_string(),
                    message: "offset must acknowledge bytes already sent".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::InvalidAck {
                stream_id: req.stream_id.clone(),
                offset: usize::try_from(req.offset).unwrap_or(usize::MAX),
            });
        }
        self.reconcile_output(&req.pane_id);
        Ok(())
    }

    /// Handles a client `resize` frame.
    pub fn handle_resize(
        &mut self,
        client_id: &str,
        req: &ResizeRequest,
    ) -> Result<(), TerminalError> {
        let Some(client) = self.clients.get(client_id) else {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        };
        if client.mode == ClientRole::Observe {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "read_only".to_string(),
                    message: "this connection is in observe mode".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::ReadOnly {
                message: "this connection is in observe mode".to_string(),
            });
        }
        let Some(geometry) = valid_geometry(req.cols, req.rows) else {
            self.send_to_client(
                client_id,
                ServerMessage::Error {
                    code: "invalid_geometry".to_string(),
                    message: "cols and rows must be integers in 1..1000".to_string(),
                    pane_id: None,
                },
            );
            return Err(TerminalError::InvalidGeometry {
                cols: req.cols as i64,
                rows: req.rows as i64,
            });
        };

        let is_mirror_with_fit = self
            .attachments
            .get(&req.pane_id)
            .is_some_and(|a| a.kind == AttachmentKind::Mirror && a.fit.is_some());
        if is_mirror_with_fit {
            let mut should_fit = false;
            let is_member = self
                .attachments
                .get(&req.pane_id)
                .is_some_and(|a| a.clients.contains(client_id));
            if is_member
                && let Some(claim) = self
                    .clients
                    .get_mut(client_id)
                    .and_then(|c| c.attached.get_mut(&req.pane_id))
                && let Some(grid) = claim.fit_grid.as_mut()
                && grid.drives
                && !claim.keep_size
            {
                grid.cols = geometry.cols;
                grid.rows = geometry.rows;
                should_fit = self
                    .attachments
                    .get(&req.pane_id)
                    .and_then(|a| a.fit.as_ref())
                    .and_then(|f| f.lease.as_ref())
                    .is_some_and(|l| l.owner == client_id);
            }
            if should_fit {
                self.fit_pane(&req.pane_id, client_id, false, true);
            }
            return Ok(());
        }

        if let Some(claim) = self
            .clients
            .get_mut(client_id)
            .and_then(|c| c.attached.get_mut(&req.pane_id))
        {
            claim.keep_size = false;
        }
        self.drive_pty(&req.pane_id, client_id, geometry.cols, geometry.rows);
        Ok(())
    }

    /// Handles a client `release-size` frame.
    pub fn handle_release_size(
        &mut self,
        client_id: &str,
        pane_id: &str,
    ) -> Result<(), TerminalError> {
        let Some(client) = self.clients.get_mut(client_id) else {
            return Err(TerminalError::UnknownClient {
                client_id: client_id.to_string(),
            });
        };
        if client.mode != ClientRole::Interact {
            return Ok(());
        }
        let Some(claim) = client.attached.get_mut(pane_id) else {
            return Ok(());
        };
        claim.keep_size = true;
        if let Some(grid) = claim.fit_grid.as_mut() {
            grid.drives = false;
        }
        let kind = self.attachments.get(pane_id).map(|a| a.kind);
        if kind == Some(AttachmentKind::Mirror) {
            self.retire_fit(pane_id, Some(client_id), false);
            return Ok(());
        }
        let Some(next_driver) = self.attachments.get_mut(pane_id).and_then(|a| {
            a.grids.shift_remove(client_id);
            if a.driver.as_deref() != Some(client_id) {
                return None;
            }
            a.driver = None;
            a.grids
                .iter()
                .rev()
                .find(|(other, _)| {
                    a.clients.contains(*other)
                        && self.clients.get(*other).is_some_and(|c| {
                            c.mode == ClientRole::Interact
                                && c.attached.get(pane_id).is_some_and(|cl| !cl.keep_size)
                        })
                })
                .map(|(other, &geo)| (other.clone(), geo))
        }) else {
            return Ok(());
        };
        self.drive_pty(
            pane_id,
            &next_driver.0,
            next_driver.1.cols,
            next_driver.1.rows,
        );
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Process Data, Exit & Timer Event Machine (`terminal-process.ts`)
    // ---------------------------------------------------------------------

    fn forward_output(&mut self, pane_id: &str, data: &str) {
        if data.is_empty() {
            return;
        }
        let recipients: Vec<ClientId> = if let Some(a) = self.attachments.get_mut(pane_id) {
            a.replay.append(data);
            a.clients.iter().cloned().collect()
        } else {
            return;
        };
        for cid in recipients {
            self.send_output(&cid, pane_id, data, false);
        }
        self.reconcile_output(pane_id);
    }

    fn show_pty_output(&mut self, pane_id: &str, data: &str) {
        let drawn = self
            .attachments
            .get_mut(pane_id)
            .and_then(|a| a.attempt.as_mut())
            .map(|att| {
                if let Some(rv) = att.reverse_video.as_mut() {
                    rv.push(data)
                } else {
                    data.to_string()
                }
            })
            .unwrap_or_default();
        if !drawn.is_empty() {
            self.forward_output(pane_id, &drawn);
        }
    }

    fn flush_pty_tail(&mut self, pane_id: &str, taken: bool) {
        let (tail_data, rv_cut) = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            self.timers.cancel(att.tail_timer.take());
            att.tail_deadline = None;
            let data = att.output_tail.flush(taken);
            let cut = att
                .reverse_video
                .as_mut()
                .map(AttachReverseVideo::flush)
                .unwrap_or_default();
            (data, cut)
        };
        if !tail_data.is_empty() {
            self.show_pty_output(pane_id, &tail_data);
        }
        if !rv_cut.is_empty() {
            self.forward_output(pane_id, &rv_cut);
        }
    }

    fn publish_pty_output(&mut self, pane_id: &str, data: &str) {
        let now = self.clock.now_ms();
        let (visible, schedule_timer) = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            self.timers.cancel(att.tail_timer.take());
            let visible = att.output_tail.push(data);
            let sched = if !att.output_tail.pending() {
                att.tail_deadline = None;
                None
            } else {
                let deadline = *att
                    .tail_deadline
                    .get_or_insert(now.saturating_add(ATTACH_TAKEOVER_EXIT_MS));
                Some((att.session_id, deadline))
            };
            (visible, sched)
        };
        if !visible.is_empty() {
            self.show_pty_output(pane_id, &visible);
        }
        if let Some((session_id, fire_at)) = schedule_timer {
            let tid = self.timers.schedule(
                fire_at,
                TimerKind::OutputTail {
                    pane_id: pane_id.to_string(),
                    session_id,
                },
            );
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.tail_timer = Some(tid);
            }
        }
    }

    fn flush_guard(&mut self, pane_id: &str) {
        let data = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            self.timers.cancel(att.guard_timer.take());
            std::mem::take(&mut att.guarded)
        };
        if !data.is_empty() {
            self.publish_pty_output(pane_id, &data);
        }
    }

    fn guard_pty_output(&mut self, pane_id: &str, data: &str) {
        let now = self.clock.now_ms();
        let (visible, schedule_guard) = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            self.timers.cancel(att.guard_timer.take());
            let mut text = std::mem::take(&mut att.guarded);
            text.push_str(data);
            let at = if now < att.guard_until {
                refusal_line_start(&text)
            } else {
                None
            };
            let visible = if let Some(idx) = at {
                att.guarded = text[idx..].to_string();
                text[..idx].to_string()
            } else {
                att.guarded.clear();
                text
            };
            let sched = if !att.guarded.is_empty() {
                Some((att.session_id, att.guard_until.max(now)))
            } else {
                None
            };
            (visible, sched)
        };
        if !visible.is_empty() {
            self.publish_pty_output(pane_id, &visible);
        }
        if let Some((session_id, fire_at)) = schedule_guard {
            let tid = self.timers.schedule(
                fire_at,
                TimerKind::RefusalGuard {
                    pane_id: pane_id.to_string(),
                    session_id,
                },
            );
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.guard_timer = Some(tid);
            }
        }
    }

    fn release_held(&mut self, pane_id: &str) {
        let data = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            self.timers.cancel(att.hold_timer.take());
            let Some(mut held) = att.held.take() else {
                return;
            };
            if let Some(probes) = att.probes.as_mut() {
                held.push_str(&probes.flush());
            }
            att.sync_update = None;
            held
        };
        if !data.is_empty() {
            self.guard_pty_output(pane_id, &data);
        }
    }

    fn pty_took(&mut self, pane_id: &str) {
        let now = self.clock.now_ms();
        let (is_refusing_now, held_since, session_id) = {
            let Some(a) = self.attachments.get(pane_id) else {
                return;
            };
            let Some(att) = a.attempt.as_ref() else {
                return;
            };
            (
                is_refusing(&att.output_tail_ring),
                att.held_since,
                att.session_id,
            )
        };

        if is_refusing_now {
            if now.saturating_sub(held_since) < ATTACH_REFUSAL_EXIT_MS {
                let tid = self.timers.schedule(
                    now.saturating_add(self.config.hold_for),
                    TimerKind::AttachHold {
                        pane_id: pane_id.to_string(),
                        session_id,
                    },
                );
                if let Some(att) = self
                    .attachments
                    .get_mut(pane_id)
                    .and_then(|a| a.attempt.as_mut())
                {
                    att.hold_timer = Some(tid);
                }
                return;
            }
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.retired = true;
            }
            let _ = self.runner.control(session_id, SessionCommand::Kill);
            self.on_pty_exit(pane_id, session_id, None);
            return;
        }

        let (was_held, has_recovery_deadline) = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            a.takeover_wanted = None;
            a.takeover = None;
            if let Some(att) = a.attempt.as_mut() {
                att.taking_over = None;
            }
            let was_held = a.held;
            a.held = false;
            a.ready = true;
            a.recovering = false;
            let _ = a.set_lifecycle(ProcessLifecycleState::Ready);
            (was_held, a.recovery_deadline.is_some())
        };

        if was_held {
            self.broadcast(
                pane_id,
                ServerMessage::AttachResumed {
                    pane_id: pane_id.to_string(),
                },
            );
        }
        self.broadcast(
            pane_id,
            ServerMessage::InputReady {
                pane_id: pane_id.to_string(),
                ready: None,
            },
        );
        self.callbacks.input_ready(pane_id);
        self.release_held(pane_id);

        if has_recovery_deadline {
            let tid = self.timers.schedule(
                now.saturating_add(self.config.relookup_for),
                TimerKind::RecoveryClear {
                    pane_id: pane_id.to_string(),
                    session_id,
                },
            );
            if let Some(a) = self.attachments.get_mut(pane_id) {
                self.timers.cancel(a.recovery_timer.take());
                a.recovery_timer = Some(tid);
            }
        }
    }

    fn pty_hold_ended(&mut self, pane_id: &str) {
        let now = self.clock.now_ms();
        let needs_redraw_wait = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            let resizes = a.resizes;
            let Some(att) = a.attempt.as_mut() else {
                return;
            };
            if !att.at_grid(resizes) {
                att.redraw_wait = true;
                let sid = att.session_id;
                let _ = a.set_lifecycle(ProcessLifecycleState::RedrawWait);
                Some(sid)
            } else {
                None
            }
        };
        if let Some(session_id) = needs_redraw_wait {
            let delay = ATTACH_RESIZE_REDRAW_MS.saturating_sub(self.config.hold_for);
            let tid = self.timers.schedule(
                now.saturating_add(delay),
                TimerKind::AttachHold {
                    pane_id: pane_id.to_string(),
                    session_id,
                },
            );
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.hold_timer = Some(tid);
            }
            return;
        }
        self.pty_took(pane_id);
    }

    /// Feeds raw PTY output from a running `herdr terminal attach` process into the state machine.
    pub fn on_pty_data(&mut self, pane_id: &str, session_id: u64, raw_data: &str) {
        let now = self.clock.now_ms();
        let (data, replies, already_released, hit_max_bytes, start_holding, can_settle) = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            let resizes = a.resizes;
            let current_cols = a.cols;
            let current_rows = a.rows;
            let resized_to = a.resized_to.clone();
            let attachment_held = a.held;
            let Some(att) = a.attempt.as_mut() else {
                return;
            };
            if att.session_id != session_id || att.retired {
                return;
            }

            let mut replies = String::new();
            let data = if !att.holding && att.held.is_some() {
                let before = att.held.clone().unwrap_or_default();
                if let Some(probes) = att.probes.as_mut() {
                    let res = probes.take(raw_data, |text| {
                        let mut combined = String::with_capacity(before.len() + text.len());
                        combined.push_str(&before);
                        combined.push_str(text);
                        is_preamble(&combined)
                    });
                    replies = res.replies;
                    res.output
                } else {
                    raw_data.to_string()
                }
            } else {
                let mut combined = att
                    .probes
                    .as_mut()
                    .map(AttachStartupProbes::flush)
                    .unwrap_or_default();
                combined.push_str(raw_data);
                combined
            };

            if data.is_empty() {
                (data, replies, false, false, false, false)
            } else {
                att.push_diagnostic(&data);
                if att.held.is_none() {
                    (data, replies, true, false, false, false)
                } else {
                    att.note_resize(resizes);
                    if let Some(held) = att.held.as_mut() {
                        held.push_str(&data);
                    }
                    att.held_bytes = att.held_bytes.saturating_add(data.len());
                    if att.resized {
                        att.look_sync_screens(&data, current_cols, current_rows, &resized_to);
                    }
                    if att.holding && att.held_bytes > ATTACH_HOLD_MAX_BYTES {
                        self.timers.cancel(att.hold_timer.take());
                        att.guard_until = att.held_since.saturating_add(self.config.hold_for);
                        (data, replies, false, true, false, false)
                    } else {
                        let mut start_holding = false;
                        if !att.holding && !att.held.as_deref().is_some_and(is_preamble) {
                            att.holding = true;
                            att.held_since = now;
                            start_holding = true;
                        }
                        let at_grid = att.at_grid(resizes);
                        let screen_started = att.held.as_deref().is_some_and(attach_screen_started);
                        let can_settle = att.holding
                            && (att.redraw_wait || !attachment_held)
                            && at_grid
                            && screen_started;
                        if can_settle {
                            self.timers.cancel(att.hold_timer.take());
                            if !att.redraw_wait {
                                att.guard_until =
                                    att.held_since.saturating_add(self.config.hold_for);
                            }
                        }
                        (data, replies, false, false, start_holding, can_settle)
                    }
                }
            }
        };

        if !replies.is_empty() {
            let _ = self.runner.control(
                session_id,
                SessionCommand::Write {
                    data: replies,
                    automatic: false,
                },
            );
        }
        if data.is_empty() {
            return;
        }
        if already_released {
            self.guard_pty_output(pane_id, &data);
            return;
        }
        if hit_max_bytes || can_settle {
            self.pty_took(pane_id);
            return;
        }
        if start_holding {
            if let Some(a) = self.attachments.get_mut(pane_id) {
                let _ = a.set_lifecycle(ProcessLifecycleState::Holding);
            }
            let tid = self.timers.schedule(
                now.saturating_add(self.config.hold_for),
                TimerKind::AttachHold {
                    pane_id: pane_id.to_string(),
                    session_id,
                },
            );
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.hold_timer = Some(tid);
            }
        }
    }

    fn apply_batch_timers(
        &mut self,
        pane_id: &str,
        session_id: u64,
        actions: Vec<BatchTimerAction>,
    ) {
        let now = self.clock.now_ms();
        for action in actions {
            match action {
                BatchTimerAction::ScheduleDeadline(ms) => {
                    let tid = self.timers.schedule(
                        now.saturating_add(ms),
                        TimerKind::CoreBatchDeadline {
                            pane_id: pane_id.to_string(),
                            session_id,
                        },
                    );
                    if let Some(att) = self
                        .attachments
                        .get_mut(pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    {
                        self.timers.cancel(att.history_deadline_timer.take());
                        att.history_deadline_timer = Some(tid);
                    }
                }
                BatchTimerAction::CancelDeadline => {
                    if let Some(att) = self
                        .attachments
                        .get_mut(pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    {
                        self.timers.cancel(att.history_deadline_timer.take());
                    }
                }
                BatchTimerAction::ScheduleGather(ms) => {
                    let tid = self.timers.schedule(
                        now.saturating_add(ms),
                        TimerKind::CoreBatchGather {
                            pane_id: pane_id.to_string(),
                            session_id,
                        },
                    );
                    if let Some(att) = self
                        .attachments
                        .get_mut(pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    {
                        self.timers.cancel(att.history_gather_timer.take());
                        att.history_gather_timer = Some(tid);
                    }
                }
                BatchTimerAction::CancelGather => {
                    if let Some(att) = self
                        .attachments
                        .get_mut(pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    {
                        self.timers.cancel(att.history_gather_timer.take());
                    }
                }
            }
        }
    }

    fn flush_core_history(&mut self, pane_id: &str) {
        let flushed = self
            .attachments
            .get_mut(pane_id)
            .and_then(|a| a.attempt.as_mut())
            .and_then(|att| att.history.as_mut())
            .and_then(AttachBatch::flush);
        if let Some(data) = flushed {
            self.forward_output(pane_id, &data);
        }
    }

    /// Feeds output from a herdr-core attach channel into the batching & readiness state machine.
    pub fn on_core_data(&mut self, pane_id: &str, session_id: u64, data: &str, from_core: bool) {
        let (should_take_first, recovering) = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            let Some(att) = a.attempt.as_mut() else {
                return;
            };
            if att.session_id != session_id {
                return;
            }
            let take_first = !a.ready && !a.recovering;
            if take_first {
                att.held = None;
            }
            (take_first, a.recovering)
        };

        if should_take_first {
            self.pty_took(pane_id);
        }

        let (frames, timer_actions, paint_end_seen) = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            let (frames, timer_actions) = att
                .history
                .as_mut()
                .map_or_else(|| (vec![data.to_string()], Vec::new()), |h| h.push(data));
            let paint_end_seen = att.check_core_paint_end(data);
            (frames, timer_actions, paint_end_seen)
        };

        self.apply_batch_timers(pane_id, session_id, timer_actions);
        for frame in frames {
            self.forward_output(pane_id, &frame);
        }

        if paint_end_seen {
            self.on_core_paint_end(pane_id, session_id);
        }

        if recovering && from_core {
            self.flush_core_history(pane_id);
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.held = None;
            }
            self.pty_took(pane_id);
        }
    }

    /// Signals that herdr-core marked the end of its initial paint (`onPaintEnd`).
    pub fn on_core_paint_end(&mut self, pane_id: &str, session_id: u64) {
        let (frames, timer_actions) = {
            let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            else {
                return;
            };
            if att.session_id != session_id {
                return;
            }
            att.history
                .as_mut()
                .map_or_else(|| (Vec::new(), Vec::new()), AttachBatch::end)
        };
        self.apply_batch_timers(pane_id, session_id, timer_actions);
        for frame in frames {
            self.forward_output(pane_id, &frame);
        }
    }

    /// Feeds a mirror frame into a mirror attachment.
    pub fn on_mirror_data(&mut self, pane_id: &str, frame: &str) {
        let recipients: Vec<(ClientId, bool)> = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            if a.kind != AttachmentKind::Mirror {
                return;
            }
            a.mirror_current = Some(frame.to_string());
            let fit_granted = a
                .fit
                .as_ref()
                .and_then(|f| f.lease.as_ref())
                .is_some_and(|l| l.granted);
            let targets: Vec<ClientId> = if fit_granted {
                a.fit
                    .as_ref()
                    .map(|f| f.passive_mirrors.iter().cloned().collect())
                    .unwrap_or_default()
            } else {
                a.clients.iter().cloned().collect()
            };
            targets
                .into_iter()
                .map(|cid| {
                    let replay = a.unscreened.shift_remove(&cid);
                    (cid, replay)
                })
                .collect()
        };
        for (cid, replay) in recipients {
            self.send_output(&cid, pane_id, frame, replay);
        }
        self.reconcile_output(pane_id);
    }

    /// Handles a WindowsControl `onFrame` event on a mirror attachment.
    pub fn on_fit_frame(&mut self, pane_id: &str, data: &str, grid: Geometry, full: bool) {
        let Some((
            first,
            owner,
            grid_changed,
            members,
            unscreened_cleared,
            was_blocked,
            resize_after,
        )) = self.attachments.get_mut(pane_id).and_then(|a| {
            let fit = a.fit.as_mut()?;
            let lease = fit.lease.as_mut()?;
            let first = !lease.granted;
            lease.granted = true;
            fit.slot = None;
            let grid_changed = first || a.cols != grid.cols || a.rows != grid.rows;
            if grid_changed {
                a.cols = grid.cols;
                a.rows = grid.rows;
            }
            let was_blocked = if first {
                fit.blocked.shift_remove(&lease.owner).is_some()
            } else {
                false
            };
            if full {
                a.replay = ReplayBuffer::new(MAX_REPLAY_BYTES);
                fit.passive_mirrors.clear();
                if let Some(msid) = a.mirror_session_id {
                    let _ = self
                        .runner
                        .control(msid, SessionCommand::SuspendScreen(true));
                }
            }
            a.replay.append(data);
            let mut recipients = Vec::new();
            for member in &a.clients {
                if !fit.passive_mirrors.contains(member) {
                    let replay = a.unscreened.shift_remove(member);
                    recipients.push((member.clone(), replay));
                }
            }
            let resize_after = if first
                && (lease.cols != lease.initial_cols || lease.rows != lease.initial_rows)
            {
                lease
                    .session_id
                    .map(|sid| (sid, Geometry::new(lease.cols, lease.rows)))
            } else {
                None
            };
            Some((
                first,
                lease.owner.clone(),
                grid_changed,
                a.clients.iter().cloned().collect::<Vec<_>>(),
                recipients,
                was_blocked,
                resize_after,
            ))
        })
        else {
            return;
        };

        if grid_changed {
            for member in members {
                self.send_to_client(
                    &member,
                    ServerMessage::PaneGeometry {
                        pane_id: pane_id.to_string(),
                        cols: grid.cols,
                        rows: grid.rows,
                        fixed: Some(member != owner),
                        windows_fit: Some(true),
                    },
                );
            }
        }
        if first {
            if was_blocked {
                self.send_to_client(
                    &owner,
                    ServerMessage::AttachResumed {
                        pane_id: pane_id.to_string(),
                    },
                );
            }
            self.send_to_client(
                &owner,
                ServerMessage::InputReady {
                    pane_id: pane_id.to_string(),
                    ready: None,
                },
            );
        }
        for (member, replay) in unscreened_cleared {
            self.send_output(&member, pane_id, data, replay);
        }
        self.reconcile_output(pane_id);
        if first {
            self.callbacks.input_ready(pane_id);
            if let Some((sid, geo)) = resize_after {
                let _ = self.runner.control(sid, SessionCommand::Resize(geo));
            }
        }
    }

    /// Handles a PTY or Core attach process exiting (`ended(code)` in `terminal-process.ts`).
    pub fn on_pty_exit(&mut self, pane_id: &str, session_id: u64, code: Option<i32>) {
        // End core batching first so any held core output is flushed before exit.
        let (core_frames, core_timers, was_ready, output_ring, taking_over) = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                self.on_session_exited(session_id);
                return;
            };
            let Some(att) = a.attempt.as_mut() else {
                self.on_session_exited(session_id);
                return;
            };
            if att.session_id != session_id || att.ended_once {
                self.on_session_exited(session_id);
                return;
            }
            att.ended_once = true;
            a.trying = false;
            let (frames, timers) = att
                .history
                .as_mut()
                .map_or_else(|| (Vec::new(), Vec::new()), AttachBatch::end);
            self.timers.cancel(att.hold_timer.take());
            self.timers.cancel(att.tail_timer.take());
            self.timers.cancel(att.guard_timer.take());
            self.timers.cancel(a.recovery_timer.take());
            (
                frames,
                timers,
                a.ready,
                att.output_tail_ring.clone(),
                att.taking_over.clone(),
            )
        };

        self.apply_batch_timers(pane_id, session_id, core_timers);
        for frame in core_frames {
            self.forward_output(pane_id, &frame);
        }

        if !self.attachments.contains_key(pane_id) {
            self.on_session_exited(session_id);
            return;
        }

        if code != Some(0) && (is_refusing(&output_ring) || is_takeover_exit(&output_ring)) {
            if let Some(att) = self
                .attachments
                .get_mut(pane_id)
                .and_then(|a| a.attempt.as_mut())
            {
                att.guarded.clear();
            }
        } else {
            self.flush_guard(pane_id);
        }

        if was_ready {
            if let Some(a) = self.attachments.get_mut(pane_id) {
                a.recovering = true;
                let _ = a.set_lifecycle(ProcessLifecycleState::Recovering);
            }
            self.broadcast(
                pane_id,
                ServerMessage::InputReady {
                    pane_id: pane_id.to_string(),
                    ready: Some(false),
                },
            );
            self.callbacks.hold_pending_pane(
                pane_id,
                &Fault::new(
                    "input_not_ready",
                    "The pane's attachment is restarting; review pending messages before sending them",
                ),
            );
        }

        if let Some(a) = self.attachments.get_mut(pane_id) {
            a.ready = false;
        }

        let now = self.clock.now_ms();
        let displaced = code != Some(0) && is_takeover_exit(&output_ring);
        let read_race = !displaced && code != Some(0) && is_read_race(&output_ring);

        if read_race {
            let recovery_deadline = self
                .attachments
                .get(pane_id)
                .and_then(|a| a.recovery_deadline);
            if let Some(rd) = recovery_deadline
                && now >= rd
            {
                if let Some(att) = self
                    .attachments
                    .get_mut(pane_id)
                    .and_then(|a| a.attempt.as_mut())
                {
                    att.held = None;
                }
                self.finish_pty_exit(pane_id, code);
                return;
            }
            let retry_delay = {
                let takeover_next = self.may_take_over(pane_id, taking_over.as_deref());
                let Some(a) = self.attachments.get_mut(pane_id) else {
                    return;
                };
                let refused_since = *a.refused_since.get_or_insert(now);
                let refused_deadline = refused_since.saturating_add(self.config.retry_for);
                let retry_deadline = a.recovery_deadline.unwrap_or(refused_deadline);
                let limit = refused_deadline.min(retry_deadline);
                if now < limit {
                    if let Some(att) = a.attempt.as_mut() {
                        att.held = None;
                    }
                    a.retries = a.retries.saturating_add(1);
                    a.takeover = takeover_next.or_else(|| a.takeover_wanted.take());
                    a.takeover_wanted = None;
                    let exp = 1u64
                        .checked_shl(a.retries.saturating_sub(1).min(16))
                        .unwrap_or(u64::MAX);
                    let delay = ATTACH_RETRY_MS
                        .saturating_mul(exp)
                        .min(ATTACH_RETRY_MAX_MS)
                        .min(retry_deadline.saturating_sub(now));
                    let _ = a.set_lifecycle(ProcessLifecycleState::RetryingReadRace);
                    Some(delay)
                } else {
                    None
                }
            };
            if let Some(delay) = retry_delay {
                let tid = self.timers.schedule(
                    now.saturating_add(delay),
                    TimerKind::AttachRetry {
                        pane_id: pane_id.to_string(),
                    },
                );
                if let Some(a) = self.attachments.get_mut(pane_id) {
                    a.retry_timer = Some(tid);
                }
                return;
            }
        }

        if displaced || (code != Some(0) && is_held_refusal(&output_ring)) {
            self.flush_pty_tail(pane_id, displaced);
            let (was_held, wanted) = {
                let Some(a) = self.attachments.get_mut(pane_id) else {
                    return;
                };
                if let Some(att) = a.attempt.as_mut() {
                    att.held = None;
                }
                a.refused_since = None;
                a.retries = 0;
                let was_held = a.held;
                a.held = true;
                let _ = a.set_lifecycle(ProcessLifecycleState::Held);
                (was_held, a.takeover_wanted.take())
            };
            if !was_held {
                self.broadcast(
                    pane_id,
                    ServerMessage::Error {
                        code: "attach_held".to_string(),
                        message: ATTACH_HELD_MESSAGE.to_string(),
                        pane_id: Some(pane_id.to_string()),
                    },
                );
            }
            let valid_wanted = if !displaced {
                self.may_take_over(pane_id, wanted.as_deref())
            } else {
                None
            };
            if let Some(cid) = valid_wanted {
                if let Some(a) = self.attachments.get_mut(pane_id) {
                    a.takeover = Some(cid);
                }
                self.again_pty(pane_id);
            } else {
                let tid = self.timers.schedule(
                    now.saturating_add(self.config.held_retry),
                    TimerKind::AttachRetry {
                        pane_id: pane_id.to_string(),
                    },
                );
                if let Some(a) = self.attachments.get_mut(pane_id) {
                    a.retry_timer = Some(tid);
                }
            }
            return;
        }

        if let Some(a) = self.attachments.get_mut(pane_id) {
            a.takeover_wanted = None;
            a.takeover = None;
            if let Some(att) = a.attempt.as_mut() {
                att.taking_over = None;
            }
            a.trying = true;
        }
        self.release_held(pane_id);
        self.flush_pty_tail(pane_id, false);

        let first_recovery = {
            let Some(a) = self.attachments.get_mut(pane_id) else {
                return;
            };
            let first = a.recovery_deadline.is_none();
            if first {
                a.recovery_deadline = Some(now.saturating_add(self.config.relookup_for));
            }
            first
        };

        if first_recovery {
            self.run_relookup(pane_id, code);
        } else {
            self.schedule_relookup(pane_id, code);
        }
    }

    fn finish_pty_exit(&mut self, pane_id: &str, code: Option<i32>) {
        self.broadcast(
            pane_id,
            ServerMessage::PtyExit {
                pane_id: pane_id.to_string(),
                code,
            },
        );
        self.close_attachment(pane_id, None);
    }

    fn again_pty(&mut self, pane_id: &str) {
        let should_run = self.attachments.get(pane_id).is_some_and(|a| !a.trying);
        if !should_run {
            return;
        }
        if let Some(a) = self.attachments.get_mut(pane_id) {
            self.timers.cancel(a.retry_timer.take());
            if a.clients.is_empty() {
                self.close_attachment(pane_id, None);
                return;
            }
        }
        if let Err(err) = self.start_pty_attempt(pane_id) {
            let fault = err.to_fault();
            self.broadcast(
                pane_id,
                ServerMessage::Error {
                    code: fault.code,
                    message: fault.message,
                    pane_id: Some(pane_id.to_string()),
                },
            );
            self.finish_pty_exit(pane_id, None);
        }
    }

    fn schedule_relookup(&mut self, pane_id: &str, code: Option<i32>) {
        let now = self.clock.now_ms();
        let Some((deadline, retry_idx)) = self.attachments.get_mut(pane_id).and_then(|a| {
            let deadline = a.recovery_deadline?;
            let idx = a.recovery_retries;
            a.recovery_retries = a.recovery_retries.saturating_add(1);
            Some((deadline, idx))
        }) else {
            return;
        };
        let remaining = deadline.saturating_sub(now);
        if remaining == 0 {
            self.finish_pty_exit(pane_id, code);
            return;
        }
        let exp = 1u64.checked_shl(retry_idx.min(8)).unwrap_or(u64::MAX);
        let delay = ATTACH_RELOOKUP_MS
            .saturating_mul(exp)
            .min(ATTACH_RELOOKUP_MAX_MS)
            .min(remaining);
        let tid = self.timers.schedule(
            now.saturating_add(delay),
            TimerKind::AttachRelookup {
                pane_id: pane_id.to_string(),
            },
        );
        if let Some(a) = self.attachments.get_mut(pane_id) {
            a.relookup_timer = Some(tid);
        }
    }

    fn run_relookup(&mut self, pane_id: &str, code: Option<i32>) {
        let now = self.clock.now_ms();
        let Some((has_clients, deadline)) = self
            .attachments
            .get(pane_id)
            .map(|a| (!a.clients.is_empty(), a.recovery_deadline.unwrap_or(now)))
        else {
            return;
        };
        if !has_clients {
            self.close_attachment(pane_id, None);
            return;
        }
        if now >= deadline {
            self.finish_pty_exit(pane_id, code);
            return;
        }
        let timeout_ms = deadline.saturating_sub(now).max(1);
        match self
            .probe
            .session_snapshot(Some(timeout_ms))
            .and_then(|snap| terminal_info_for(&snap, pane_id))
        {
            Ok(info) => {
                if !self.attachments.contains_key(pane_id) {
                    return;
                }
                if self.clock.now_ms() >= deadline {
                    self.finish_pty_exit(pane_id, code);
                    return;
                }
                if self
                    .attachments
                    .get(pane_id)
                    .is_some_and(|a| a.clients.is_empty())
                {
                    self.close_attachment(pane_id, None);
                    return;
                }
                if let Some(a) = self.attachments.get_mut(pane_id)
                    && info.terminal_id != a.terminal_id
                {
                    a.terminal_id = info.terminal_id;
                    a.refused_since = None;
                    a.retries = 0;
                }
                if let Err(err) = self.start_pty_attempt(pane_id) {
                    let fault = err.to_fault();
                    self.broadcast(
                        pane_id,
                        ServerMessage::Error {
                            code: fault.code,
                            message: fault.message,
                            pane_id: Some(pane_id.to_string()),
                        },
                    );
                    self.finish_pty_exit(pane_id, code);
                }
            }
            Err(err) => {
                if !self.attachments.contains_key(pane_id) {
                    return;
                }
                if err.is_pane_gone() {
                    self.finish_pty_exit(pane_id, code);
                    return;
                }
                self.schedule_relookup(pane_id, code);
            }
        }
    }

    // ---------------------------------------------------------------------
    // Deterministic Virtual Timer Driver
    // ---------------------------------------------------------------------

    /// Advances the virtual clock by `delta_ms`, firing every due timer in exact timestamp order.
    pub fn advance_time_ms(&mut self, delta_ms: u64) {
        let target = self.clock.now_ms().saturating_add(delta_ms);
        while let Some((tid, fire_at, kind)) = self.timers.pop_due(target) {
            self.clock.set(fire_at);
            self.fire_timer(tid, kind);
        }
        self.clock.set(target);
    }

    fn fire_timer(&mut self, tid: TimerId, kind: TimerKind) {
        match kind {
            TimerKind::AttachHold {
                pane_id,
                session_id,
            } => {
                let is_redraw = {
                    let Some(att) = self
                        .attachments
                        .get_mut(&pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    else {
                        return;
                    };
                    if att.session_id != session_id || att.hold_timer != Some(tid) {
                        return;
                    }
                    att.hold_timer = None;
                    att.redraw_wait
                };
                if is_redraw {
                    self.pty_took(&pane_id);
                } else {
                    self.pty_hold_ended(&pane_id);
                }
            }
            TimerKind::OutputTail {
                pane_id,
                session_id,
            } => {
                let should_flush = {
                    let Some(att) = self
                        .attachments
                        .get_mut(&pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    else {
                        return;
                    };
                    if att.session_id != session_id || att.tail_timer != Some(tid) {
                        return;
                    }
                    att.tail_timer = None;
                    att.guarded.is_empty()
                };
                if should_flush {
                    self.flush_pty_tail(&pane_id, false);
                }
            }
            TimerKind::RefusalGuard {
                pane_id,
                session_id,
            } => {
                let valid = self
                    .attachments
                    .get_mut(&pane_id)
                    .and_then(|a| a.attempt.as_mut())
                    .is_some_and(|att| {
                        if att.session_id == session_id && att.guard_timer == Some(tid) {
                            att.guard_timer = None;
                            true
                        } else {
                            false
                        }
                    });
                if valid {
                    self.flush_guard(&pane_id);
                }
            }
            TimerKind::AttachRetry { pane_id } => {
                let should_finish = {
                    let Some(a) = self.attachments.get_mut(&pane_id) else {
                        return;
                    };
                    if a.retry_timer != Some(tid) {
                        return;
                    }
                    a.retry_timer = None;
                    a.recovery_deadline
                        .is_some_and(|d| self.clock.now_ms() >= d)
                };
                if should_finish {
                    self.finish_pty_exit(&pane_id, None);
                } else {
                    self.again_pty(&pane_id);
                }
            }
            TimerKind::AttachRelookup { pane_id } => {
                let valid = self.attachments.get_mut(&pane_id).is_some_and(|a| {
                    if a.relookup_timer == Some(tid) {
                        a.relookup_timer = None;
                        true
                    } else {
                        false
                    }
                });
                if valid {
                    self.run_relookup(&pane_id, None);
                }
            }
            TimerKind::RecoveryClear {
                pane_id,
                session_id,
            } => {
                if let Some(a) = self.attachments.get_mut(&pane_id)
                    && a.recovery_timer == Some(tid)
                {
                    a.recovery_timer = None;
                    if a.active_session_id() == Some(session_id) && a.ready {
                        a.recovery_deadline = None;
                        a.recovery_retries = 0;
                    }
                }
            }
            TimerKind::Repaint { pane_id } => {
                let now = self.clock.now_ms();
                let session_to_winch = self.attachments.get_mut(&pane_id).and_then(|a| {
                    if a.repaint_timer != Some(tid) {
                        return None;
                    }
                    a.repaint_timer = None;
                    if !a.ready || a.held {
                        return None;
                    }
                    a.repainted_at = Some(now);
                    a.active_session_id()
                });
                if let Some(sid) = session_to_winch {
                    let _ = self.runner.control(sid, SessionCommand::Winch);
                }
            }
            TimerKind::CoreBatchDeadline {
                pane_id,
                session_id,
            } => {
                let valid = self
                    .attachments
                    .get_mut(&pane_id)
                    .and_then(|a| a.attempt.as_mut())
                    .is_some_and(|att| {
                        if att.session_id == session_id && att.history_deadline_timer == Some(tid) {
                            att.history_deadline_timer = None;
                            true
                        } else {
                            false
                        }
                    });
                if valid {
                    self.on_core_paint_end(&pane_id, session_id);
                }
            }
            TimerKind::CoreBatchGather {
                pane_id,
                session_id,
            } => {
                let (frames, actions) = {
                    let Some(att) = self
                        .attachments
                        .get_mut(&pane_id)
                        .and_then(|a| a.attempt.as_mut())
                    else {
                        return;
                    };
                    if att.session_id != session_id || att.history_gather_timer != Some(tid) {
                        return;
                    }
                    att.history_gather_timer = None;
                    att.history
                        .as_mut()
                        .map_or_else(|| (Vec::new(), Vec::new()), AttachBatch::on_gather_timer)
                };
                self.apply_batch_timers(&pane_id, session_id, actions);
                for frame in frames {
                    self.forward_output(&pane_id, &frame);
                }
            }
            TimerKind::FitRetry { pane_id } => {
                let valid = self.attachments.get_mut(&pane_id).is_some_and(|a| {
                    if a.retry_timer == Some(tid) {
                        a.retry_timer = None;
                        true
                    } else {
                        false
                    }
                });
                if valid {
                    self.resume_mirror_after_fit(&pane_id);
                }
            }
        }
    }
}
