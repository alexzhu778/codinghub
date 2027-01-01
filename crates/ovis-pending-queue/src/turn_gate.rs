//! Turn-gate state machine (`pendingContext` and `dispatchPendingText` from `server/core/pending.ts`).

use std::collections::{HashMap, HashSet};

use ovis_agent_rules::codex_steering::{
    CodexSteeringContext, SteeringError, SteeringIo, SteeringOutcome, interrupt_codex_steering,
};
use ovis_conv_aux::command_data_send::codex_disagrees;
use ovis_core_composer_input::{
    ClientId, ComposerPane, InputDraftError, PaneReadFormat, PaneReadSource, PromptSet,
    close_backslash, close_mention, codex_takes_as_data, model_switch_text, secret_prompt,
};
use ovis_dialogs_core::shared::ParsedPrompt;
use ovis_dialogs_registry_records::registry::{agent_picker_waits, waits as registry_waits};
use ovis_grok_omp_acp_readers::core::grok_queue::{
    GrokBeforeSend, GrokPaneSight, GrokSendNowIo, grok_echo, grok_queue, send_grok_queued_now,
};
use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::opencode_skill_attach::PromptPiece;
use ovis_pane_state::HerdrPane;
use ovis_pane_state::mirror_input::{PASTE_END, PASTE_START};
use ovis_pane_state::types::AgentStatus as PaneAgentStatus;
use ovis_prompt_detect::{
    codex_questions_collapsed, parse_prompt_full, pi_lists_template, pi_runs_command,
    waiting_kind_of,
};
use pending_input::{
    AgentStatus, Fault, PendingIdentity, PendingInputs, PendingWaiting, same_pending_identity,
};

use crate::agent_only::{agent_runs, without_escapes};
use crate::birth_guard::{current_identity, no_masked_prompt, same_start, still_in_front};
use crate::codex_screen::{HerdrBlockState, codex_screen_refusal};
use crate::delivery_anchors::{CodexDeliveryTracker, CodexTypedEntry, PiReceiptTracker};
use crate::error::{
    AGY_SEND_NOW_QUEUED_MESSAGE, PendingQueueError, WINDOWS_CTRL_ENTER, agent_not_ready_fault,
    agent_picker_refusal, pasted_not_sent_fault, target_changed_fault,
};
use crate::host::{
    CodexDataSendResult, CodexSteerOutcome, DraftRefusal, PendingContext, PendingLease,
    PendingOwner, PendingQueueConfig, PendingQueueHost, SubmitReply,
};

/// Options controlling [`pending_context`] evaluation.
#[derive(Debug, Clone, Copy, Default)]
pub struct PendingContextOptions {
    /// `true` after this delivery has already pasted its own text into the terminal.
    pub pasted: bool,
    /// `true` for `#511` agent-only messages (never type into shell or collapsed Codex queue).
    pub agent_only: bool,
    /// `true` when accepting a waiting row (`hold` or `queue` with `agents == "reported"` or `cardWaiting`).
    pub accept_waiting_card: bool,
}

/// Returns `true` when `parsed` is a Claude held-message prompt (`isClaudeHeld`).
#[must_use]
pub fn is_claude_held_prompt(parsed: &ParsedPrompt) -> bool {
    parsed.responder == "claude-submit"
}

/// Converts [`ovis_pane_state::types::AgentStatus`] to [`pending_input::AgentStatus`].
#[must_use]
pub fn to_pending_status(status: PaneAgentStatus) -> AgentStatus {
    match status {
        PaneAgentStatus::Working => AgentStatus::Working,
        PaneAgentStatus::Idle => AgentStatus::Idle,
        PaneAgentStatus::Done => AgentStatus::Done,
        PaneAgentStatus::Blocked => AgentStatus::Blocked,
        PaneAgentStatus::Unknown => AgentStatus::Unknown,
        PaneAgentStatus::Other(s) => AgentStatus::Other(s),
    }
}

fn composer_to_herdr_pane(pane: &ComposerPane) -> HerdrPane {
    HerdrPane {
        pane_id: pane.pane_id.clone(),
        workspace_id: pane.workspace_id.clone(),
        tab_id: pane.tab_id.clone(),
        focused: pane.focused,
        cwd: pane.cwd.clone(),
        foreground_cwd: None,
        agent: pane.agent.clone(),
        agent_status: pane.agent_status.clone(),
        agent_session: pane.agent_session.clone(),
        agent_kind: None,
        agent_message: None,
    }
}

/// Evaluates the full turn-gate, identity, and screen safety checks before queuing or typing
/// (`pendingContext` in `server/core/pending.ts`).
///
/// # Errors
/// Returns `pending_target_changed`, `agent_blocked` (including [`CodexOwnScreenRefusal`]),
/// `agent_not_ready`, or lease-authorization errors.
pub fn pending_context<H: PendingQueueHost>(
    host: &mut H,
    owner: ClientId,
    pane_id: &str,
    lease: &PendingLease,
    mut pinned_identity: Option<&mut PendingIdentity>,
    opts: PendingContextOptions,
) -> Result<PendingContext, PendingQueueError> {
    host.authorize_pending(owner, pane_id, lease)?;

    let bound_pid = pinned_identity.as_deref().and_then(|id| id.process_pid);
    let mut resolved = current_identity(host, pane_id, bound_pid, None)?;

    // Re-read once if a previously known Claude session briefly read as None during rewrite (#2125/#2279).
    let claude_unknown = |pinned: Option<&PendingIdentity>, cur: &PendingIdentity| -> bool {
        pinned.is_some_and(|p| p.claude_session.is_some()) && cur.claude_session.is_none()
    };
    if claude_unknown(pinned_identity.as_deref(), &resolved.identity) {
        resolved = current_identity(host, pane_id, bound_pid, None)?;
    }

    let lost = claude_unknown(pinned_identity.as_deref(), &resolved.identity);
    let lost_pi = pinned_identity.as_deref().is_some_and(|id| {
        id.agent.as_deref() == Some("pi")
            && id.pi_session.is_none()
            && id.session.is_some()
            && resolved.identity.session.is_none()
    });
    if let Some(id) = pinned_identity.as_deref() {
        let acp_changed = id
            .session
            .as_deref()
            .is_some_and(|s| s.starts_with("acp:") && id.session != resolved.identity.session);
        if !same_pending_identity(id, &resolved.identity, Some(host.platform()))
            || acp_changed
            || lost
            || lost_pi
        {
            return Err(PendingQueueError::from_fault(target_changed_fault()));
        }
    }

    if let Some(id) = pinned_identity.as_deref_mut() {
        if id.session.is_none() {
            id.session = resolved.identity.session.clone();
        }
        if id.process_pid.is_none() {
            id.process_pid = resolved.identity.process_pid;
        }
        if id.process_birth.is_none() {
            id.process_birth = resolved.identity.process_birth;
        }
        if id.claude_session.is_none() {
            id.claude_session = resolved.identity.claude_session.clone();
        }
    }

    if resolved
        .identity
        .session
        .as_deref()
        .is_some_and(|s| s.starts_with("acp:"))
    {
        host.authorize_pending(owner, pane_id, lease)?;
        if resolved.pane.agent_status == PaneAgentStatus::Blocked {
            return Err(PendingQueueError::herdr(
                "agent_blocked",
                "Answer the approval card first",
            ));
        }
        if resolved.pane.agent_status == PaneAgentStatus::Unknown {
            return Err(PendingQueueError::herdr(
                "agent_not_ready",
                "The ACP agent is not ready",
            ));
        }
        let working = resolved.pane.agent_status == PaneAgentStatus::Working;
        return Ok(PendingContext {
            pane: resolved.pane,
            identity: resolved.identity,
            working,
            screen: String::new(),
            processes: resolved.processes,
            collapsed: false,
            agent_in_front: true,
            card_blocked: false,
        });
    }

    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if secret_prompt(&screen, lease.cols, PromptSet::V3).is_some() {
        return Err(PendingQueueError::herdr(
            "agent_blocked",
            "The terminal is waiting for masked input; answer it with the secret-input form first",
        ));
    }

    let agent_ref = resolved.identity.agent.as_deref();
    let collapsed = agent_ref == Some("codex") && codex_questions_collapsed(&screen);
    let held = if !opts.pasted && agent_ref == Some("claude") {
        host.claude_held_candidate(pane_id)
    } else {
        None
    };
    let prompt =
        agent_ref.and_then(|agent| parse_prompt_full(agent, &screen, held.as_deref(), true));
    let waits = match prompt.as_ref() {
        Some(p) => {
            !((opts.pasted && is_claude_held_prompt(p)) || host.claude_held_is_grey(pane_id, p))
        }
        None => false,
    };

    let own = if agent_ref == Some("codex") {
        let herdr_state = if resolved.pane.agent_status == PaneAgentStatus::Blocked {
            HerdrBlockState::Blocked
        } else {
            HerdrBlockState::Rest
        };
        let card_title = if waits {
            prompt.as_ref().map(|p| p.prompt.title.as_str())
        } else {
            None
        };
        codex_screen_refusal(&screen, card_title, waits && prompt.is_some(), herdr_state)
    } else {
        None
    };

    let own_is_unannounced = own.as_ref().is_some_and(PendingQueueError::is_unannounced);
    let reg_waits = agent_ref.is_some_and(|a| registry_waits(a, &screen));
    let waiting_card = opts.accept_waiting_card
        && resolved.pane.agent_status != PaneAgentStatus::Blocked
        && waits
        && prompt.as_ref().and_then(waiting_kind_of).is_some()
        && !own_is_unannounced
        && !reg_waits;

    if let Some(err) = own
        && !waiting_card
    {
        return Err(err);
    }
    if let Some(agent) = agent_ref
        && resolved.pane.agent_status != PaneAgentStatus::Blocked
        && !waiting_card
        && agent_picker_waits(agent, &screen)
    {
        return Err(agent_picker_refusal());
    }
    if agent_ref.is_some()
        && ((!waiting_card && waits)
            || reg_waits
            || (resolved.pane.agent_status == PaneAgentStatus::Blocked && !collapsed))
    {
        return Err(PendingQueueError::herdr(
            "agent_blocked",
            "The agent is waiting for an answer in the terminal",
        ));
    }
    if agent_ref.is_some()
        && !matches!(
            resolved.pane.agent_status,
            PaneAgentStatus::Working | PaneAgentStatus::Idle | PaneAgentStatus::Done
        )
        && !collapsed
        && !waiting_card
    {
        return Err(PendingQueueError::herdr(
            "agent_not_ready",
            "The agent's current input state is not known",
        ));
    }

    still_in_front(
        host,
        pane_id,
        resolved.identity.process_pid,
        pinned_identity.as_deref(),
        opts.agent_only,
    )?;
    host.authorize_pending(owner, pane_id, lease)?;

    let agent_in_front = agent_runs(&resolved.identity, resolved.recognized);
    let working = agent_ref.is_some()
        && (resolved.pane.agent_status == PaneAgentStatus::Working || collapsed);

    Ok(PendingContext {
        pane: resolved.pane,
        identity: resolved.identity,
        working,
        screen,
        processes: resolved.processes,
        collapsed,
        agent_in_front,
        card_blocked: waiting_card,
    })
}

/// OMP startup tracking state per pane (`ompStarts`, `ompWaits`, `ompUnknown`, `linesTyped`).
#[derive(Debug, Default)]
pub struct OmpStartTracker {
    pub waits: HashSet<String>,
    pub unknown: HashMap<String, u64>,
    pub starts: HashMap<String, OmpStartEntry>,
    pub lines_typed: HashMap<String, u64>,
}

/// Active OMP startup window for a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmpStartEntry {
    pub typed: u64,
    pub until: u64,
}

impl OmpStartTracker {
    /// Total typed count for `pane_id` (`typedCount`).
    #[must_use]
    pub fn typed_count(&self, host_typed_into: u64, pane_id: &str) -> u64 {
        host_typed_into.saturating_add(self.lines_typed.get(pane_id).copied().unwrap_or(0))
    }

    /// Returns `true` if anything was typed into `pane_id` since OMP started (`typedSinceStart`).
    #[must_use]
    pub fn typed_since_start(&self, host_typed_into: u64, pane_id: &str) -> bool {
        self.starts
            .get(pane_id)
            .is_some_and(|start| self.typed_count(host_typed_into, pane_id) != start.typed)
    }

    /// Returns `true` if anything was typed while OMP started, expiring stale windows
    /// (`typedWhileOmpStarted`).
    pub fn typed_while_omp_started(
        &mut self,
        now_ms: u64,
        host_typed_into: u64,
        pane_id: &str,
    ) -> bool {
        let Some(start) = self.starts.get(pane_id).copied() else {
            return false;
        };
        if now_ms >= start.until {
            if self.waits.contains(pane_id) && self.typed_since_start(host_typed_into, pane_id) {
                return true;
            }
            self.forget(pane_id);
            return false;
        }
        self.typed_since_start(host_typed_into, pane_id)
    }

    /// Clears OMP startup tracking for `pane_id` (`forgetOmpStart`).
    pub fn forget(&mut self, pane_id: &str) {
        self.starts.remove(pane_id);
        self.lines_typed.remove(pane_id);
    }

    /// Records an OMP startup window if not already tracked, or updates its `until` deadline.
    pub fn note_start(&mut self, pane_id: &str, host_typed_into: u64, until: u64) {
        if let Some(entry) = self.starts.get_mut(pane_id) {
            entry.until = until;
        } else {
            let typed = self.typed_count(host_typed_into, pane_id);
            self.starts
                .insert(pane_id.to_owned(), OmpStartEntry { typed, until });
        }
    }
}

/// Parameters for [`dispatch_pending_text`].
#[derive(Debug, Clone)]
pub struct DispatchRequest {
    pub owner: ClientId,
    pub resume_key: Option<String>,
    pub pane_id: String,
    pub text: String,
    pub lease: PendingLease,
    pub identity: PendingIdentity,
    pub automatic: bool,
    pub arrived_at: u64,
    pub interrupt_working_codex: bool,
    pub request_id: i64,
    pub agent_only: bool,
    pub queued: bool,
    pub native_item_id: Option<String>,
}

/// Side-effect hooks for [`dispatch_pending_text`] (committing, withdrawal, waiting, uncertain,
/// OMP wait scheduling, and Claude dialog wait scheduling).
pub trait DispatchCallbacks {
    fn is_withdrawn(&self) -> bool {
        false
    }
    fn on_committing(
        &mut self,
        _pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
        _working: bool,
        _restarting: bool,
        _read_mark: Option<u64>,
    ) {
    }
    fn on_waiting(
        &mut self,
        _pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
        _waiting: Option<PendingWaiting>,
    ) {
    }
    fn on_uncertain(&mut self) {}
    fn on_wait_for_omp(&mut self, _pane_id: &str, _until: u64) {}
    fn on_wait_for_claude_dialog(&mut self, _pane_id: &str, _before: AgentStatus, _mark: u64) {}
}

/// No-op implementation of [`DispatchCallbacks`].
#[derive(Debug, Default)]
pub struct NoopDispatchCallbacks;

impl DispatchCallbacks for NoopDispatchCallbacks {}

/// Core turn-gate delivery state machine (`dispatchPendingText` in `server/core/pending.ts`).
///
/// Coordinates pre-paste guards, ACP/Codex-as-data fast paths, input-box checks, OpenCode skill
/// attachment, Codex working steer RPC, bracketed paste, post-paste birth/masked/resumed guards,
/// Enter/Ctrl+Enter commit, Grok send-now, Pi receipt recording, and Codex steering interrupt.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_pending_text<H: PendingQueueHost, C: DispatchCallbacks>(
    host: &mut H,
    pending: &mut PendingInputs<PendingOwner, Option<PendingLease>>,
    pi_tracker: &mut PiReceiptTracker,
    codex_tracker: &mut CodexDeliveryTracker,
    omp_tracker: &mut OmpStartTracker,
    config: &PendingQueueConfig,
    req: &mut DispatchRequest,
    callbacks: &mut C,
) -> SubmitReply {
    let pane_id = req.pane_id.clone();
    let owner = req.owner;
    let lease = req.lease.clone();
    let mut wrote = false;
    let mut stranded = false;
    let mut watch_id: Option<u64> = None;
    let mut pi_reservation = None;
    let mut mark = pending.mark(&pane_id);

    let outcome: Result<SubmitReply, PendingQueueError> = (|| {
        let last_typed = host.last_typed_ms(&pane_id);
        let elapsed_since_typed = host.now_ms().saturating_sub(last_typed);
        if elapsed_since_typed < config.typed_settle_ms {
            host.sleep_ms(config.typed_settle_ms - elapsed_since_typed);
        }

        mark = pending.mark(&pane_id);
        let mut context = pending_context(
            host,
            owner,
            &pane_id,
            &lease,
            Some(&mut req.identity),
            PendingContextOptions::default(),
        )?;

        // ACP fast path
        if context
            .identity
            .session
            .as_deref()
            .is_some_and(|s| s.starts_with("acp:"))
        {
            let child = host.acp_for_pane(&pane_id);
            let expected_session = child
                .as_ref()
                .map(|c| format!("acp:{}:{}", c.id, c.session));
            if child.is_none() || context.identity.session != expected_session {
                return Err(PendingQueueError::from_fault(target_changed_fault()));
            }
            let status = child
                .as_ref()
                .map(|c| c.status.as_str())
                .unwrap_or("unknown");
            if status == "working" {
                pending.observe(&pane_id, AgentStatus::Working, mark);
                return Err(PendingQueueError::herdr(
                    "pending_wait",
                    "The ACP turn is still running",
                ));
            }
            if status == "blocked" {
                return Err(PendingQueueError::herdr(
                    "agent_blocked",
                    "Answer the approval card first",
                ));
            }
            if status == "unknown" {
                return Err(PendingQueueError::herdr(
                    "agent_not_ready",
                    "The ACP agent is not ready",
                ));
            }
            host.authorize_pending(owner, &pane_id, &lease)?;
            if callbacks.is_withdrawn()
                || host.now_ms().saturating_sub(req.arrived_at) > config.submit_deadline_ms
            {
                return Err(PendingQueueError::herdr(
                    "submit_timeout",
                    "The message expired before delivery",
                ));
            }
            callbacks.on_committing(pending, false, false, Some(mark));
            wrote = true;
            host.acp_submit(&pane_id, &req.text)?;
            return Ok(SubmitReply::ok());
        }

        // OMP startup wait
        let mut waited_for_omp = false;
        let mut ends_omp_start = false;
        if context.identity.agent.as_deref() == Some("omp") && req.automatic {
            if let Some(until) = host.omp_starting_until(&pane_id, &context.pane)? {
                callbacks.on_wait_for_omp(&pane_id, until);
                return Err(PendingQueueError::herdr(
                    "pending_wait",
                    "omp is still starting; this message waits until it takes input",
                ));
            }
        } else if context.identity.agent.as_deref() == Some("omp") {
            let deadline_ms = config.submit_deadline_ms;
            let arrived_at = req.arrived_at;
            let mut on_waiting = || {
                waited_for_omp = true;
            };
            let waited_res = {
                let is_withdrawn = callbacks.is_withdrawn();
                let mut check = || -> Result<(), PendingQueueError> {
                    if is_withdrawn {
                        return Err(PendingQueueError::herdr(
                            "pending_discarded",
                            "This message was discarded while it waited for omp; nothing was typed",
                        ));
                    }
                    Ok(())
                };
                host.until_omp_reported(&pane_id, &context.pane, &mut on_waiting, &mut check)
            };
            if waited_for_omp {
                callbacks.on_waiting(pending, Some(PendingWaiting::OmpStarting));
            }
            let waited = match waited_res {
                Ok(w) => {
                    if waited_for_omp {
                        callbacks.on_waiting(pending, None);
                    }
                    w
                }
                Err(e) => {
                    if waited_for_omp {
                        callbacks.on_waiting(pending, None);
                    }
                    return Err(e);
                }
            };
            host.authorize_pending(owner, &pane_id, &lease)?;
            if callbacks.is_withdrawn() {
                return Err(PendingQueueError::herdr(
                    "pending_discarded",
                    "This message was discarded while it waited for omp; nothing was typed",
                ));
            }
            if host.now_ms().saturating_sub(arrived_at) > deadline_ms {
                return Err(PendingQueueError::herdr(
                    "submit_timeout",
                    "The pending message waited too long; nothing was typed",
                ));
            }
            let reported = waited
                .agent_session
                .as_ref()
                .is_some_and(|s| s.source == "herdr:omp");
            ends_omp_start =
                reported || !omp_tracker.typed_since_start(host.typed_into(&pane_id), &pane_id);
            if waited != context.pane {
                mark = pending.mark(&pane_id);
                context = pending_context(
                    host,
                    owner,
                    &pane_id,
                    &lease,
                    Some(&mut req.identity),
                    PendingContextOptions::default(),
                )?;
            }
        }

        // Agent-only guards (#511)
        if req.agent_only && !context.agent_in_front {
            return Err(PendingQueueError::from_fault(agent_not_ready_fault()));
        }
        if req.agent_only && context.collapsed {
            return Err(PendingQueueError::herdr(
                "agent_blocked",
                "The agent is waiting for an answer in the terminal",
            ));
        }

        let switched = model_switch_text(context.identity.agent.as_deref(), &req.text);
        let sent = close_backslash(context.identity.agent.as_deref(), &switched);
        let pi_cmds = host.pi_commands(&pane_id);
        let pi_tracked = context.identity.agent.as_deref() != Some("pi")
            || !pi_runs_command(&req.text, pi_cmds.as_deref().unwrap_or(&[]));
        pi_reservation = if pi_tracked {
            pi_tracker.reserve(owner, &context.identity)?
        } else {
            None
        };
        let receipt_text = if pi_tracked {
            PiReceiptTracker::receipt_text(&context.identity, &req.text)
        } else {
            None
        };
        let pi_template = pi_tracked && pi_lists_template(&req.text, pi_cmds.as_deref());

        if (req.automatic || (req.queued && waited_for_omp))
            && (context.working || host.queue_held(&pane_id, false))
        {
            pending.observe(&pane_id, AgentStatus::Working, mark);
            return Err(PendingQueueError::herdr(
                "pending_wait",
                "The agent is working again; this message still waits for its next turn",
            ));
        }
        if (req.automatic || req.queued) && host.card_waiting(&pane_id) {
            return Err(PendingQueueError::herdr(
                "pending_wait",
                "The agent is waiting for an answer in the terminal",
            ));
        }

        // Codex app-server text-as-data fast path
        if context.identity.agent.as_deref() == Some("codex")
            && !context.working
            && context.agent_in_front
            && !context.collapsed
            && codex_takes_as_data(&req.text, &sent)
        {
            let anchor = if req.native_item_id.is_some() {
                CodexDeliveryTracker::prepare_receipt(host, &pane_id, &context.identity)
            } else {
                None
            };
            same_start(host, Some(&req.identity))?;
            let client_id = host.next_uuid();
            let at = host.now_ms();
            let mut stopped: Option<PendingQueueError> = None;
            let deadline_ms = config.submit_deadline_ms;
            let arrived_at = req.arrived_at;
            let is_withdrawn = callbacks.is_withdrawn();
            let read_mark = pending.mark(&pane_id);
            let mut committed_in_cb = false;
            let via_data = {
                let mut before_send = || -> Result<bool, PendingQueueError> {
                    if is_withdrawn {
                        stopped = Some(PendingQueueError::herdr(
                            "pending_discarded",
                            "This message was discarded before it went; nothing was sent",
                        ));
                        return Ok(false);
                    }
                    committed_in_cb = true;
                    wrote = true;
                    Ok(true)
                };
                host.authorize_pending(owner, &pane_id, &lease)?;
                if host.now_ms().saturating_sub(arrived_at) > deadline_ms {
                    stopped = Some(PendingQueueError::herdr(
                        "submit_timeout",
                        "The pending message waited too long; nothing was sent",
                    ));
                    Ok(CodexDataSendResult::NotServed)
                } else {
                    host.send_codex_text_as_data(
                        &context.pane,
                        &req.text,
                        &client_id,
                        &mut before_send,
                    )
                }
            };
            if committed_in_cb {
                callbacks.on_committing(pending, false, false, Some(read_mark));
            }
            match via_data {
                Err(error) => {
                    let thread_id = host.served_codex_thread_id(&pane_id);
                    if wrote
                        && let Some(ref native_id) = req.native_item_id
                        && let Some(a) = anchor
                        && Some(a.session.as_str()) == thread_id.as_deref()
                    {
                        codex_tracker.add(
                            &pane_id,
                            &req.text,
                            a,
                            i64::try_from(at).unwrap_or(0),
                            CodexTypedEntry {
                                identity: Some(context.identity.clone()),
                                item_id: Some(native_id.clone()),
                                item_text: Some(req.text.clone()),
                            },
                            &client_id,
                        );
                    }
                    return Err(error);
                }
                Ok(CodexDataSendResult::Started {
                    at: turn_at,
                    turn_token,
                }) => {
                    let wait = pending.await_turn(&pane_id);
                    host.register_codex_turn_wait(&pane_id, turn_token, wait);
                    host.note_submitted(&pane_id, &req.text, None, turn_at);
                    return Ok(SubmitReply::ok());
                }
                Ok(CodexDataSendResult::Busy { turn_token }) => {
                    if let Some(err) = stopped {
                        return Err(err);
                    }
                    if req.automatic || req.queued {
                        let wait = pending.await_turn(&pane_id);
                        host.register_codex_turn_wait(&pane_id, turn_token, wait);
                        return Err(PendingQueueError::herdr(
                            "pending_wait",
                            "The agent is working again; this message still waits for its next turn",
                        ));
                    }
                }
                Ok(CodexDataSendResult::NotServed) => {
                    if let Some(err) = stopped {
                        return Err(err);
                    }
                }
            }
        }

        // Terminal input box checks (Claude vs other retained agents; Hermes pruned)
        if context.identity.agent.as_deref() == Some("claude") {
            let deadline = req.arrived_at.saturating_add(config.submit_deadline_ms);
            if let Err(err) = host.free_claude_box(
                &pane_id,
                context.working,
                deadline,
                req.automatic || req.queued,
            ) {
                if let Some(draft_err) = err.as_input_draft() {
                    return Err(PendingQueueError::from(InputDraftError::new(
                        draft_err.draft.clone(),
                        Some(context.identity.clone()),
                        draft_err.box_content.clone(),
                        draft_err.message.clone(),
                    )));
                }
                return Err(err);
            }
        } else {
            host.free_agent_input(
                &pane_id,
                context.identity.agent.as_deref(),
                &context.identity,
            )?;
        }

        // OpenCode skill planning & watch
        let opencode =
            host.opencode_skills_to_type(&context.pane, None, &req.text, &context.screen);
        let mut command = opencode.sent;
        let skills = if req.agent_only {
            Vec::new()
        } else {
            opencode.skills
        };
        let mut attached: Vec<String> = Vec::new();
        let mut prompt: Vec<PromptPiece> = vec![PromptPiece::Pasted {
            pasted: close_mention(&sent),
        }];
        watch_id = host.start_opencode_watch(&context.pane, command.as_ref());

        // Working Codex app-server steer RPC
        if req.interrupt_working_codex
            && req.native_item_id.is_some()
            && context.working
            && context.agent_in_front
            && context.identity.agent.as_deref() == Some("codex")
            && !context.collapsed
            && command.is_none()
            && codex_takes_as_data(&req.text, &sent)
        {
            let argv: Vec<String> = context
                .processes
                .as_ref()
                .and_then(|p| {
                    let target_pid = context
                        .identity
                        .process_pid
                        .and_then(|v| u64::try_from(v).ok())?;
                    p.foreground_processes
                        .iter()
                        .find(|entry| entry.pid == target_pid)
                        .and_then(|entry| entry.argv.clone())
                })
                .unwrap_or_default();
            let herdr_pane = composer_to_herdr_pane(&context.pane);
            if let Some(target) = host.codex_steer_target(&pane_id, &argv)
                && !codex_disagrees(&herdr_pane, &target.thread_id)
            {
                let anchor =
                    CodexDeliveryTracker::prepare_receipt(host, &pane_id, &context.identity);
                let client_id = host.next_uuid();
                let at = host.now_ms();
                let deadline_ms = config.submit_deadline_ms;
                let arrived_at = req.arrived_at;
                let is_withdrawn = callbacks.is_withdrawn();

                let steer_mark = pending.mark(&pane_id);
                let current = pending_context(
                    host,
                    owner,
                    &pane_id,
                    &lease,
                    Some(&mut req.identity),
                    PendingContextOptions {
                        pasted: false,
                        agent_only: true,
                        accept_waiting_card: false,
                    },
                )?;
                let cur_herdr_pane = composer_to_herdr_pane(&current.pane);
                if !current.working
                    || current.collapsed
                    || codex_disagrees(&cur_herdr_pane, &target.thread_id)
                {
                    return Err(PendingQueueError::from_fault(target_changed_fault()));
                }
                no_masked_prompt(host, &pane_id, lease.cols, Some(&req.identity))?;
                host.authorize_pending(owner, &pane_id, &lease)?;
                if is_withdrawn || host.now_ms().saturating_sub(arrived_at) > deadline_ms {
                    return Err(PendingQueueError::herdr(
                        "submit_timeout",
                        "The message expired before delivery",
                    ));
                }

                let mut check_pane = || -> Result<(), PendingQueueError> { Ok(()) };
                let mut steer_wrote = false;
                let mut writing = || -> Result<(), PendingQueueError> {
                    steer_wrote = true;
                    Ok(())
                };
                let reply = host.codex_steer_send(
                    &pane_id,
                    &target,
                    &req.text,
                    &client_id,
                    &mut check_pane,
                    &mut writing,
                )?;
                if steer_wrote {
                    callbacks.on_committing(pending, true, false, Some(steer_mark));
                    wrote = true;
                }
                match reply {
                    CodexSteerOutcome::Accepted => {
                        host.note_submitted(&pane_id, &req.text, command.as_ref(), at);
                        return Ok(SubmitReply::ok());
                    }
                    CodexSteerOutcome::Unknown => {
                        if let Some(a) = anchor
                            && a.session == target.thread_id
                            && let Some(ref native_id) = req.native_item_id
                        {
                            codex_tracker.add(
                                &pane_id,
                                &req.text,
                                a,
                                i64::try_from(at).unwrap_or(0),
                                CodexTypedEntry {
                                    identity: Some(context.identity.clone()),
                                    item_id: Some(native_id.clone()),
                                    item_text: Some(req.text.clone()),
                                },
                                &client_id,
                            );
                        }
                        return Err(PendingQueueError::herdr(
                            "submit_changed",
                            "Immediate delivery was not confirmed. Check the terminal before sending again.",
                        ));
                    }
                    CodexSteerOutcome::Changed => {
                        pending.hold_pane(&pane_id, target_changed_fault());
                        return Err(PendingQueueError::from_fault(target_changed_fault()));
                    }
                    CodexSteerOutcome::Fallback => {}
                }
            }
        }

        // Pre-paste deadline, foreground, masked prompt, lease, and queue_held(fresh) checks
        if host.now_ms().saturating_sub(req.arrived_at) > config.submit_deadline_ms {
            return Err(PendingQueueError::herdr(
                "submit_timeout",
                "The pending message waited too long; nothing was typed",
            ));
        }
        still_in_front(
            host,
            &pane_id,
            context.identity.process_pid,
            Some(&req.identity),
            req.agent_only,
        )?;
        no_masked_prompt(host, &pane_id, lease.cols, Some(&req.identity))?;
        if host.now_ms().saturating_sub(req.arrived_at) > config.submit_deadline_ms {
            return Err(PendingQueueError::herdr(
                "submit_timeout",
                "The pending message waited too long; nothing was typed",
            ));
        }
        host.authorize_pending(owner, &pane_id, &lease)?;
        if (req.automatic || req.queued) && host.queue_held(&pane_id, true) {
            pending.observe(&pane_id, AgentStatus::Working, mark);
            return Err(PendingQueueError::herdr(
                "pending_wait",
                "The agent is working again; this message still waits for its next turn",
            ));
        }

        // Paste text (with OpenCode skills or plain bracketed paste)
        let deadline_ms = config.submit_deadline_ms;
        let arrived_at = req.arrived_at;
        if command.is_some() && !skills.is_empty() {
            let mut skill_wrote = false;
            let mut typing_guard = || -> bool { true };
            let mut on_wrote = || {
                skill_wrote = true;
            };
            let mut revalidate = || -> Result<(), PendingQueueError> { Ok(()) };
            let mut before_key = |screen: &str| -> Result<(), PendingQueueError> {
                if secret_prompt(&without_escapes(screen), lease.cols, PromptSet::V3).is_some() {
                    return Err(PendingQueueError::herdr(
                        "agent_blocked",
                        "The terminal is waiting for masked input; answer it with the secret-input form first",
                    ));
                }
                Ok(())
            };
            let res = host.opencode_type_with_skills(
                &pane_id,
                &req.text,
                &skills,
                &mut typing_guard,
                &mut on_wrote,
                &mut revalidate,
                &mut before_key,
            );
            wrote = wrote || skill_wrote;
            match res {
                Ok(r) => {
                    attached = r.attached;
                    prompt = r.prompt;
                    if !r.missed.is_empty() {
                        command = None;
                    }
                }
                Err(err) => {
                    if !wrote && err.code() == Some("cancelled") {
                        host.authorize_pending(owner, &pane_id, &lease)?;
                        if host.now_ms().saturating_sub(arrived_at) > deadline_ms {
                            return Err(PendingQueueError::herdr(
                                "submit_timeout",
                                "The pending message waited too long; nothing was typed",
                            ));
                        }
                    }
                    return Err(err);
                }
            }
            no_masked_prompt(host, &pane_id, lease.cols, Some(&req.identity))?;
        } else {
            let bracketed = format!("{PASTE_START}{}{PASTE_END}", close_mention(&sent));
            let now_before = host.now_ms();
            let in_time_at_call = now_before.saturating_sub(arrived_at) <= deadline_ms;
            let mut paste_wrote = false;
            let mut guard = || -> bool {
                if !in_time_at_call {
                    return false;
                }
                paste_wrote = true;
                true
            };
            let send_res = host.pane_send_text(&pane_id, &bracketed, &mut guard);
            wrote = paste_wrote;
            if let Err(err) = send_res {
                let qerr = PendingQueueError::Herdr(err);
                if qerr.is_refused_first_write() {
                    wrote = false;
                }
                if qerr.code() == Some("cancelled") {
                    wrote = false;
                    host.authorize_pending(owner, &pane_id, &lease)?;
                    if host.now_ms().saturating_sub(arrived_at) > deadline_ms {
                        return Err(PendingQueueError::herdr(
                            "submit_timeout",
                            "The pending message waited too long; nothing was typed",
                        ));
                    }
                }
                return Err(qerr);
            }
            wrote = true;
        }

        // Fixed settle wait before Enter
        host.sleep_ms(config.submit_delay_ms);

        let map_enter_refused =
            |err: PendingQueueError, agent_only: bool, stranded: &mut bool| -> PendingQueueError {
                if agent_only
                    && matches!(
                        err.code(),
                        Some(
                            "pending_target_changed"
                                | "agent_not_ready"
                                | "agent_blocked"
                                | "pending_wait"
                        )
                    )
                {
                    *stranded = true;
                    return PendingQueueError::from_fault(pasted_not_sent_fault());
                }
                err
            };

        let mut enter_mark = pending.mark(&pane_id);
        let mut before_enter = pending_context(
            host,
            owner,
            &pane_id,
            &lease,
            Some(&mut req.identity),
            PendingContextOptions {
                pasted: true,
                agent_only: req.agent_only,
                accept_waiting_card: false,
            },
        )
        .map_err(|e| map_enter_refused(e, req.agent_only, &mut stranded))?;

        if req.automatic && (before_enter.working || host.queue_held(&pane_id, false)) {
            return Err(map_enter_refused(
                PendingQueueError::herdr(
                    "pending_wait",
                    "The agent started another turn before this queued message could be committed",
                ),
                req.agent_only,
                &mut stranded,
            ));
        }
        if (req.automatic || req.queued) && host.card_waiting(&pane_id) {
            return Err(map_enter_refused(
                PendingQueueError::herdr(
                    "pending_wait",
                    "The agent is waiting for an answer in the terminal",
                ),
                req.agent_only,
                &mut stranded,
            ));
        }
        host.authorize_pending(owner, &pane_id, &lease)?;

        let before_capture_pid = before_enter.identity.process_pid;
        let pi_anchor = if pi_tracked {
            PiReceiptTracker::prepare_receipt(host, &pane_id, &before_enter.identity)
        } else {
            None
        };
        if pi_anchor.is_some() {
            enter_mark = pending.mark(&pane_id);
            before_enter = pending_context(
                host,
                owner,
                &pane_id,
                &lease,
                Some(&mut req.identity),
                PendingContextOptions {
                    pasted: true,
                    agent_only: req.agent_only,
                    accept_waiting_card: false,
                },
            )
            .map_err(|e| map_enter_refused(e, req.agent_only, &mut stranded))?;
            if req.automatic && (before_enter.working || host.queue_held(&pane_id, false)) {
                return Err(map_enter_refused(
                    PendingQueueError::herdr(
                        "pending_wait",
                        "The agent started another turn before this queued message could be committed",
                    ),
                    req.agent_only,
                    &mut stranded,
                ));
            }
            if (req.automatic || req.queued) && host.card_waiting(&pane_id) {
                return Err(map_enter_refused(
                    PendingQueueError::herdr(
                        "pending_wait",
                        "The agent is waiting for an answer in the terminal",
                    ),
                    req.agent_only,
                    &mut stranded,
                ));
            }
            still_in_front(
                host,
                &pane_id,
                before_capture_pid,
                Some(&req.identity),
                req.agent_only,
            )
            .map_err(|e| map_enter_refused(e, req.agent_only, &mut stranded))?;
        }

        if req.agent_only && !before_enter.agent_in_front {
            return Err(map_enter_refused(
                PendingQueueError::from_fault(agent_not_ready_fault()),
                req.agent_only,
                &mut stranded,
            ));
        }
        if req.agent_only && before_enter.collapsed {
            return Err(map_enter_refused(
                PendingQueueError::herdr(
                    "agent_blocked",
                    "The agent is waiting for an answer in the terminal",
                ),
                req.agent_only,
                &mut stranded,
            ));
        }
        no_masked_prompt(host, &pane_id, lease.cols, Some(&req.identity))
            .map_err(|e| map_enter_refused(e, req.agent_only, &mut stranded))?;

        let resumed_now = (req.automatic || req.queued) && host.queue_held(&pane_id, true);
        if resumed_now {
            return Err(map_enter_refused(
                PendingQueueError::herdr(
                    "pending_wait",
                    "The agent started another turn before this queued message could be committed",
                ),
                req.agent_only,
                &mut stranded,
            ));
        }
        host.authorize_pending(owner, &pane_id, &lease)?;

        let steering = !req.automatic && before_enter.working;
        callbacks.on_committing(pending, steering, false, Some(enter_mark));
        let sent_at = host.now_ms();

        let steering_claude = steering && before_enter.identity.agent.as_deref() == Some("claude");
        let mut enter_guard = || -> bool { true };
        let key_res = if steering_claude && lease.windows {
            host.pane_send_text(&pane_id, WINDOWS_CTRL_ENTER, &mut enter_guard)
        } else {
            let key = if steering_claude {
                "ctrl+enter".to_owned()
            } else {
                "Enter".to_owned()
            };
            host.pane_send_keys(&pane_id, &[key], &mut enter_guard)
        };
        key_res?;

        // Grok working send-now second Enter
        if req.interrupt_working_codex && before_enter.identity.agent.as_deref() == Some("grok") {
            let before_send = GrokBeforeSend {
                working: before_enter.working,
                queue: grok_queue(&before_enter.screen),
                echo: grok_echo(&before_enter.screen),
            };
            let mut grok_io = QueueGrokIo {
                host,
                owner,
                pane_id: &pane_id,
                lease: &lease,
                identity: &mut req.identity,
                agent_only: req.agent_only,
            };
            send_grok_queued_now(
                &close_mention(&sent),
                &before_send,
                config.submit_delay_ms,
                &mut grok_io,
            )
            .map_err(|err| PendingQueueError::herdr("submit_changed", err.to_string()))?;
        }

        if ends_omp_start {
            omp_tracker.forget(&pane_id);
        }

        if let Some(ref rt) = receipt_text
            && let Some(anchor_opt) = pi_anchor
        {
            let _ = pi_tracker.record_typed(
                host,
                owner,
                req.resume_key.clone(),
                &pane_id,
                req.request_id,
                rt,
                &before_enter.identity,
                anchor_opt,
                pi_reservation.as_mut(),
                pi_template,
            );
        }

        // Codex/Agy steering interrupt
        let status_at_read = pending.current(&pane_id).cloned();
        let initial_ctx = CodexSteeringContext {
            agent: before_enter.identity.agent.clone(),
            working: before_enter.working,
            screen: before_enter.screen.clone(),
        };
        let mut steering_io = QueueSteeringIo {
            host,
            pending,
            callbacks,
            owner,
            pane_id: &pane_id,
            lease: &lease,
            identity: &mut req.identity,
            status_at_read,
        };
        let steering_outcome = interrupt_codex_steering(
            req.interrupt_working_codex,
            &close_mention(&req.text),
            &initial_ctx,
            &mut steering_io,
        );
        match steering_outcome {
            Ok(Some(SteeringOutcome::Unconfirmed)) | Err(SteeringError::Unconfirmed) => {
                if let Some(w) = watch_id.take() {
                    host.cancel_opencode_watch(w);
                }
                let mut reply = SubmitReply::err(
                    "submit_changed",
                    "Pending-message delivery could not be confirmed. Check the terminal before sending again.",
                );
                reply.keep_turn_gate = true;
                return Ok(reply);
            }
            Ok(Some(SteeringOutcome::Queued)) => {
                if let Some(w) = watch_id.take() {
                    host.cancel_opencode_watch(w);
                }
                let mut reply =
                    SubmitReply::err("agy_send_now_queued", AGY_SEND_NOW_QUEUED_MESSAGE);
                reply.keep_turn_gate = true;
                return Ok(reply);
            }
            Err(SteeringError::Io(err)) => return Err(err),
            Ok(None) => {}
        }

        host.note_submitted(&pane_id, &sent, command.as_ref(), sent_at);
        if let (Some(w), Some(cmd)) = (watch_id.take(), command.as_ref()) {
            host.commit_opencode_watch(w, cmd, &prompt, &attached);
        }
        Ok(SubmitReply::ok())
    })();

    pi_tracker.release(pi_reservation.as_mut());

    match outcome {
        Ok(reply) => reply,
        Err(err) => {
            if let Some(w) = watch_id.take() {
                host.cancel_opencode_watch(w);
            }
            if wrote {
                callbacks.on_uncertain();
            }
            if stranded {
                let f = pasted_not_sent_fault();
                return SubmitReply::err(f.code, f.message);
            }
            let fault = if err.code() == Some("submit_changed") {
                err.to_fault(None)
            } else if wrote {
                Fault::new(
                    "submit_changed",
                    "Pending-message delivery could not be confirmed. Check the terminal before sending again.",
                )
            } else {
                err.to_fault(None)
            };
            let unannounced = !wrote && err.is_unannounced();
            if req.automatic && !wrote && fault.code == "agent_blocked" && !unannounced {
                let before = pending.current(&pane_id).cloned();
                pending.observe(&pane_id, AgentStatus::Blocked, mark);
                if err.is_claude_dialog_refusal()
                    && req.native_item_id.is_some()
                    && let Some(prev) = before
                    && pending.current(&pane_id) == Some(&AgentStatus::Blocked)
                {
                    callbacks.on_wait_for_claude_dialog(&pane_id, prev, mark);
                }
            }
            let mut reply = SubmitReply::err(fault.code, fault.message);
            reply.unannounced = unannounced;
            if req.queued
                && !wrote
                && let Some(draft_err) = err.as_input_draft()
                && let Some(ref id) = draft_err.identity
            {
                reply.refusal = Some(DraftRefusal {
                    draft: draft_err.draft.clone(),
                    box_content: draft_err.box_content.clone(),
                    identity: id.clone(),
                });
            }
            reply
        }
    }
}

struct QueueGrokIo<'a, H: PendingQueueHost> {
    host: &'a mut H,
    owner: ClientId,
    pane_id: &'a str,
    lease: &'a PendingLease,
    identity: &'a mut PendingIdentity,
    agent_only: bool,
}

impl<H: PendingQueueHost> GrokSendNowIo for QueueGrokIo<'_, H> {
    fn sleep(&mut self, delay_ms: u64) {
        self.host.sleep_ms(delay_ms);
    }

    fn look(&mut self) -> Result<GrokPaneSight, ReaderError> {
        let current = pending_context(
            self.host,
            self.owner,
            self.pane_id,
            self.lease,
            Some(self.identity),
            PendingContextOptions {
                pasted: true,
                agent_only: self.agent_only,
                accept_waiting_card: false,
            },
        )
        .map_err(|e| ReaderError::ConversationUnavailable(e.to_string()))?;
        self.host
            .authorize_pending(self.owner, self.pane_id, self.lease)
            .map_err(|e| ReaderError::ConversationUnavailable(e.to_string()))?;
        Ok(GrokPaneSight {
            status: to_pending_status(current.pane.agent_status)
                .as_str()
                .to_owned(),
            screen: current.screen,
        })
    }

    fn last_screen(&mut self) -> Option<Result<String, ReaderError>> {
        Some(
            self.host
                .pane_read(
                    self.pane_id,
                    PaneReadSource::Detection,
                    PaneReadFormat::Text,
                    None,
                )
                .map_err(|e| ReaderError::ConversationUnavailable(e.message)),
        )
    }

    fn send_enter(&mut self) -> Result<(), ReaderError> {
        self.host
            .authorize_pending(self.owner, self.pane_id, self.lease)
            .map_err(|e| ReaderError::ConversationUnavailable(e.to_string()))?;
        let mut guard = || true;
        self.host
            .pane_send_keys(self.pane_id, &["Enter".to_owned()], &mut guard)
            .map_err(|e| ReaderError::ConversationUnavailable(e.message))
    }
}

struct QueueSteeringIo<'a, H: PendingQueueHost, C: DispatchCallbacks> {
    host: &'a mut H,
    pending: &'a mut PendingInputs<PendingOwner, Option<PendingLease>>,
    callbacks: &'a mut C,
    owner: ClientId,
    pane_id: &'a str,
    lease: &'a PendingLease,
    identity: &'a mut PendingIdentity,
    status_at_read: Option<AgentStatus>,
}

impl<H: PendingQueueHost, C: DispatchCallbacks> SteeringIo for QueueSteeringIo<'_, H, C> {
    type Error = PendingQueueError;

    fn read(&mut self) -> Result<CodexSteeringContext, Self::Error> {
        let status = self.pending.current(self.pane_id).cloned();
        let current = pending_context(
            self.host,
            self.owner,
            self.pane_id,
            self.lease,
            Some(self.identity),
            PendingContextOptions {
                pasted: true,
                agent_only: false,
                accept_waiting_card: false,
            },
        )?;
        no_masked_prompt(
            self.host,
            self.pane_id,
            self.lease.cols,
            Some(self.identity),
        )?;
        self.status_at_read = status;
        Ok(CodexSteeringContext {
            agent: current.identity.agent,
            working: current.working,
            screen: current.screen,
        })
    }

    fn press(&mut self, key: &str, deadline: u64) -> Result<(), Self::Error> {
        let still_same_status = self.pending.current(self.pane_id) == self.status_at_read.as_ref();
        let auth_ok = self
            .host
            .authorize_pending(self.owner, self.pane_id, self.lease)
            .is_ok();
        let fresh = self.host.now_ms() < deadline;
        let allowed = auth_ok && fresh && still_same_status;
        let mut guard = || allowed;
        self.host
            .pane_send_keys(self.pane_id, &[key.to_owned()], &mut guard)?;
        Ok(())
    }

    fn restarting(&mut self) {
        self.callbacks.on_committing(self.pending, true, true, None);
    }

    fn now(&mut self) -> u64 {
        self.host.now_ms()
    }

    fn wait(&mut self, ms: u64) {
        self.host.sleep_ms(ms);
    }
}
