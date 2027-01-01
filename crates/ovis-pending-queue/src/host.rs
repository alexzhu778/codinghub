//! Injectable host trait (`PendingQueueHost`) and shared domain types for `ovis-pending-queue`
//! and downstream `ovis-pending-leases`.

use ovis_core_composer_input::{
    CLAUDE_DIALOG_POLL_MS, ClientId, ComposerPane, OMP_REPORT_POLL_MS, OMP_STARTUP_MS,
    PaneReadFormat, PaneReadSource, SightingId,
};
use ovis_dialogs_core::shared::ParsedPrompt;
use ovis_grok_omp_acp_readers::opencode_skill_attach::PromptPiece;
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
use ovis_outcome::{CommandSend, SlashCommand};
use ovis_pi_codex_readers::pi_delivery::PiDeliveryAnchor;
use pending_input::{PendingIdentity, PendingMessage, PendingRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::PendingQueueError;

/// ACP child view used by pending queue (`options.acp?.forPane`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAcpChild {
    pub id: String,
    pub harness: String,
    pub session: String,
    pub status: String,
}

/// Owner of a pending message: either an individual WebSocket client or the bridge-owned
/// `FIRST_MESSAGE_OWNER` for workspace/tab creation `first_message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum PendingOwner {
    Client(ClientId),
    FirstMessage,
}

/// Sentinel owner for create-request `first_message` rows (`FIRST_MESSAGE_OWNER`).
pub const FIRST_MESSAGE_OWNER: PendingOwner = PendingOwner::FirstMessage;

impl PendingOwner {
    /// Returns `true` if this owner is a live client connection (not [`FIRST_MESSAGE_OWNER`]).
    #[must_use]
    pub const fn is_client(self) -> bool {
        matches!(self, Self::Client(_))
    }

    /// Returns the underlying [`ClientId`] when `self` is [`PendingOwner::Client`].
    #[must_use]
    pub const fn as_client(self) -> Option<ClientId> {
        match self {
            Self::Client(id) => Some(id),
            Self::FirstMessage => None,
        }
    }
}

/// Terminal sighting + authority token captured when a pending message is leased (`PendingLease`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLease {
    pub sighting_id: SightingId,
    pub authority_id: u64,
    pub cols: Option<usize>,
    pub windows: bool,
}

/// Queue item type stored in [`pending_input::PendingInputs`] (`PendingItem`).
pub type PendingItem = PendingRecord<PendingOwner, Option<PendingLease>>;

/// Draft refusal details carried on a failed [`SubmitReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftRefusal {
    pub draft: Option<String>,
    pub box_content: Option<String>,
    pub identity: PendingIdentity,
}

/// Reply returned by `dispatch_pending_text`, `dispatch_pending`, and submit handlers (`SubmitReply`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sending_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<DraftRefusal>,
    #[serde(default)]
    pub unannounced: bool,
    #[serde(default)]
    pub keep_turn_gate: bool,
}

impl SubmitReply {
    /// Constructs a successful [`SubmitReply`].
    #[must_use]
    pub fn ok() -> Self {
        Self {
            ok: true,
            pending: None,
            sending_at: None,
            code: None,
            message: None,
            refusal: None,
            unannounced: false,
            keep_turn_gate: false,
        }
    }

    /// Constructs a failed [`SubmitReply`] with `code` and `message`.
    #[must_use]
    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            pending: None,
            sending_at: None,
            code: Some(code.into()),
            message: Some(message.into()),
            refusal: None,
            unannounced: false,
            keep_turn_gate: false,
        }
    }
}

/// Result of resolving the pane's current foreground process and identity (`currentIdentity`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentIdentityResult {
    pub pane: ComposerPane,
    pub identity: PendingIdentity,
    pub shell_pid: Option<i64>,
    pub processes: Option<PaneProcessInfo>,
    /// `true` when the resolved foreground process positively runs the agent's own program.
    pub recognized: bool,
}

/// Result of evaluating the turn-gate and screen safety checks (`pendingContext`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContext {
    pub pane: ComposerPane,
    pub identity: PendingIdentity,
    pub working: bool,
    pub screen: String,
    pub processes: Option<PaneProcessInfo>,
    pub collapsed: bool,
    pub agent_in_front: bool,
    pub card_blocked: bool,
}

/// Result of resolving Pi's transcript path for a pane (`piTranscriptPath`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiTranscriptLookup {
    Existing {
        path: String,
        file_identity: Option<String>,
    },
    Unwritten {
        path: String,
    },
}

impl PiTranscriptLookup {
    /// Returns the transcript path regardless of whether it is written yet.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Existing { path, .. } | Self::Unwritten { path } => path.as_str(),
        }
    }

    /// Returns `true` if the transcript file has not been created yet.
    #[must_use]
    pub const fn is_unwritten(&self) -> bool {
        matches!(self, Self::Unwritten { .. })
    }
}

/// Result of attempting to send plain text to Codex's app-server as a turn (`sendCodexTextAsData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexDataSendResult {
    /// Codex started a turn on its app-server; `turn_token` identifies the turn-completion handle.
    Started { at: u64, turn_token: u64 },
    /// Codex's app-server reports a turn is already running; caller should wait for `turn_token`.
    Busy { turn_token: u64 },
    /// Pane is not served by Codex's app-server; fall back to terminal paste + Enter.
    NotServed,
}

/// Steer target on Codex's app-server (`codexServers.steerTarget`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSteerTarget {
    pub thread_id: String,
}

/// Outcome of a Codex app-server steer request (`target.send`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSteerOutcome {
    Accepted,
    Unknown,
    Changed,
    Fallback,
}

/// Planned OpenCode skill attachments for a submission (`openCodeSkillsToType`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenCodeSkillPlan {
    pub sent: Option<CommandSend>,
    pub skills: Vec<String>,
}

/// Result of typing text with OpenCode skill autocomplete (`typeWithSkills`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenCodeSkillTypeResult {
    pub attached: Vec<String>,
    pub missed: Vec<String>,
    pub prompt: Vec<PromptPiece>,
}

/// FAP turn receipt metadata returned by `chatSentThroughFap`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FapTurnInfo {
    pub turn_id: String,
    pub receipt: Map<String, Value>,
}

/// Configuration knobs for `ovis-pending-queue` (mirroring `createPendingDelivery` options).
#[derive(Debug, Clone)]
pub struct PendingQueueConfig {
    pub pending_start_timeout_ms: i64,
    pub pi_receipt_limit: usize,
    pub submit_deadline_ms: u64,
    pub submit_delay_ms: u64,
    pub typed_settle_ms: u64,
    pub omp_report_poll_ms: u64,
    pub omp_startup_ms: u64,
    pub claude_dialog_poll_ms: u64,
    pub platform: Option<String>,
    pub state_dir: Option<String>,
    pub codex_home: Option<String>,
    pub opencode_state_dir: Option<String>,
}

impl Default for PendingQueueConfig {
    fn default() -> Self {
        Self {
            pending_start_timeout_ms: pending_input::PENDING_START_TIMEOUT_MS,
            pi_receipt_limit: 256,
            submit_deadline_ms: 45_000,
            submit_delay_ms: 120,
            typed_settle_ms: 150,
            omp_report_poll_ms: OMP_REPORT_POLL_MS,
            omp_startup_ms: OMP_STARTUP_MS,
            claude_dialog_poll_ms: CLAUDE_DIALOG_POLL_MS,
            platform: None,
            state_dir: None,
            codex_home: None,
            opencode_state_dir: None,
        }
    }
}

/// Injectable I/O, clock, authorization, and agent-runtime boundary for `ovis-pending-queue`.
///
/// Downstream `ovis-pending-leases` implements or wraps this trait with live connection/lease
/// state and herdr RPC clients.
pub trait PendingQueueHost {
    /// Current wall-clock timestamp in milliseconds (`Date.now()`).
    fn now_ms(&self) -> u64;

    /// Monotonic clock in milliseconds (`performance.now()`).
    fn elapsed_ms(&self) -> u64 {
        self.now_ms()
    }

    /// Sleeps for `ms` milliseconds (`Bun.sleep`).
    fn sleep_ms(&mut self, ms: u64);

    /// Runtime platform string (`"linux"`, `"darwin"`, `"win32"`).
    fn platform(&self) -> &str {
        pending_input::identity::current_platform()
    }

    /// Generates a fresh UUID string (`crypto.randomUUID()`).
    fn next_uuid(&mut self) -> String;

    /// Returns the current pane snapshot (`clientSnapshot().panes`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the snapshot cannot be fetched.
    fn client_snapshot(&mut self) -> Result<Vec<ComposerPane>, HerdrError>;

    /// Fetches a single pane (`paneGet`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the pane is not found or RPC fails.
    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.client_snapshot()?
            .into_iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("pane {pane_id} not found")))
    }

    /// Reads foreground process info for `pane_id` (`paneProcessInfo`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails.
    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError>;

    /// Reads terminal screen content (`paneRead`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails.
    fn pane_read(
        &mut self,
        pane_id: &str,
        source: PaneReadSource,
        format: PaneReadFormat,
        lines: Option<usize>,
    ) -> Result<String, HerdrError>;

    /// Sends raw text to the pane with a pre-write guard (`paneSendText`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or `guard` returns `false` (`code == "cancelled"`).
    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError>;

    /// Sends key names to the pane with a pre-write guard (`paneSendKeys`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or `guard` returns `false` (`code == "cancelled"`).
    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError>;

    /// Reads the OS start timestamp for `pid` (`processStartedAtAsync`).
    fn process_started_at(&mut self, pid: i64) -> Option<i64>;

    /// Verifies that `owner` still holds a valid lease and authority for `pane_id`
    /// (`authorizePending`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] (`disconnected`, `pending_lease_lost`, `attach_held`,
    /// `input_not_ready`, etc.) when authorization fails.
    fn authorize_pending(
        &mut self,
        owner: ClientId,
        pane_id: &str,
        lease: &PendingLease,
    ) -> Result<(), PendingQueueError>;

    /// Returns the active ACP child view for `pane_id`, if any (`options.acp?.forPane`).
    fn acp_for_pane(&self, _pane_id: &str) -> Option<PendingAcpChild> {
        None
    }

    /// Submits `text` directly to the ACP child on `pane_id` (`child.client.submit`).
    ///
    /// # Errors
    /// Returns [`HerdrError`] when ACP submission fails.
    fn acp_submit(&mut self, _pane_id: &str, _text: &str) -> Result<(), HerdrError> {
        Err(HerdrError::new(
            "agent_not_ready",
            "The ACP agent is not ready",
        ))
    }

    /// Reads Claude's active foreground session ID from PID records (`claudeForegroundSession`).
    fn claude_foreground_session(
        &mut self,
        _foreground: &[PaneProcessInfoProcess],
    ) -> Option<String> {
        None
    }

    /// Returns the candidate held-message text for Claude on `pane_id` (`heldCandidate`).
    fn claude_held_candidate(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Returns `true` if a parsed Claude held prompt is actually grey placeholder text
    /// (`claudeHeldIsGrey`).
    fn claude_held_is_grey(&mut self, _pane_id: &str, _prompt: &ParsedPrompt) -> bool {
        false
    }

    /// Checks that Claude's input box is free (`freeClaudeBox`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError::InputDraft`] or [`PendingQueueError::ClaudeDialogRefusal`]
    /// or [`PendingQueueError::Herdr`] when blocked.
    fn free_claude_box(
        &mut self,
        _pane_id: &str,
        _working: bool,
        _deadline_ms: u64,
        _queued: bool,
    ) -> Result<(), PendingQueueError> {
        Ok(())
    }

    /// Checks that a non-Claude agent's input box is free (`freeAgentInput`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError::InputDraft`] when a terminal draft is present.
    fn free_agent_input(
        &mut self,
        _pane_id: &str,
        _agent: Option<&str>,
        _identity: &PendingIdentity,
    ) -> Result<(), PendingQueueError> {
        Ok(())
    }

    /// Returns `true` if the pane's queue is held by a background/resumed turn (`queueHeld`).
    fn queue_held(&mut self, _pane_id: &str, _fresh: bool) -> bool {
        false
    }

    /// Returns `true` if a waiting interactive card is open for `pane_id` (`cardWaiting`).
    fn card_waiting(&self, _pane_id: &str) -> bool {
        false
    }

    /// Last timestamp (ms) when a user typed into `pane_id` (`lastTyped.get(paneId)`).
    fn last_typed_ms(&self, _pane_id: &str) -> u64 {
        0
    }

    /// Count of raw terminal inputs typed into `pane_id` (`typedInto(paneId)`).
    fn typed_into(&self, _pane_id: &str) -> u64 {
        0
    }

    /// Returns `true` if `capabilities().agents === "reported"`.
    fn agents_reported_capability(&self) -> bool {
        false
    }

    /// Cached Pi slash commands/templates for `pane_id` (used by `pi_runs_command` / `pi_lists_template`).
    fn pi_commands(&self, _pane_id: &str) -> Option<Vec<SlashCommand>> {
        None
    }

    /// Checks whether `omp` is still starting and returns the deadline ms (`ompStartingUntil`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if the startup check fails.
    fn omp_starting_until(
        &mut self,
        _pane_id: &str,
        _pane: &ComposerPane,
    ) -> Result<Option<u64>, PendingQueueError> {
        Ok(None)
    }

    /// Waits for `omp` to report its session (`untilOmpReported`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if authorization, withdrawal, or deadline fails.
    fn until_omp_reported(
        &mut self,
        _pane_id: &str,
        pane: &ComposerPane,
        _on_waiting: &mut dyn FnMut(),
        _check: &mut dyn FnMut() -> Result<(), PendingQueueError>,
    ) -> Result<ComposerPane, PendingQueueError> {
        Ok(pane.clone())
    }

    /// Resolves Pi's transcript path (`piTranscriptPath`).
    fn pi_transcript_path(
        &mut self,
        _pane_id: &str,
        _confirm_extension_session: bool,
    ) -> Option<PiTranscriptLookup> {
        None
    }

    /// Captures a Pi delivery anchor (`capturePiDeliveryAnchorRetrying`).
    fn capture_pi_delivery_anchor(
        &mut self,
        _path: &str,
        _unwritten: bool,
        _expected_id: Option<&str>,
    ) -> Option<PiDeliveryAnchor> {
        None
    }

    /// Resolves Codex's open rollout path when `paneCodexHomePlaced` is true (`codexOpenRollout`).
    fn codex_open_rollout(&mut self, _pane_id: &str, _cwd: Option<&str>) -> Option<String> {
        None
    }

    /// Returns the served Codex app-server thread ID for `pane_id`, if any (`servedStatus(paneId)?.threadId`).
    fn served_codex_thread_id(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Attempts to send plain text to Codex's app-server (`sendCodexTextAsData`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] when the app-server RPC fails after/before sending.
    fn send_codex_text_as_data(
        &mut self,
        _pane: &ComposerPane,
        _text: &str,
        _client_id: &str,
        _before_send: &mut dyn FnMut() -> Result<bool, PendingQueueError>,
    ) -> Result<CodexDataSendResult, PendingQueueError> {
        Ok(CodexDataSendResult::NotServed)
    }

    /// Returns a Codex app-server steer target if available (`codexServers?.steerTarget`).
    fn codex_steer_target(&self, _pane_id: &str, _argv: &[String]) -> Option<CodexSteerTarget> {
        None
    }

    /// Executes a Codex app-server steer RPC (`target.send`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if `check_pane`, `writing`, or the RPC fails.
    fn codex_steer_send(
        &mut self,
        _pane_id: &str,
        _target: &CodexSteerTarget,
        _text: &str,
        _client_id: &str,
        _check_pane: &mut dyn FnMut() -> Result<(), PendingQueueError>,
        _writing: &mut dyn FnMut() -> Result<(), PendingQueueError>,
    ) -> Result<CodexSteerOutcome, PendingQueueError> {
        Ok(CodexSteerOutcome::Fallback)
    }

    /// Plans OpenCode v2 skill autocomplete attachments (`openCodeSkillsToType`).
    fn opencode_skills_to_type(
        &mut self,
        _pane: &ComposerPane,
        command: Option<CommandSend>,
        _text: &str,
        _screen: &str,
    ) -> OpenCodeSkillPlan {
        OpenCodeSkillPlan {
            sent: command,
            skills: Vec::new(),
        }
    }

    /// Types `text` with OpenCode skill autocomplete (`typeWithSkills`).
    ///
    /// # Errors
    /// Returns [`PendingQueueError`] if any guard, `revalidate`, `before_key`, or write fails.
    #[allow(clippy::too_many_arguments)]
    fn opencode_type_with_skills(
        &mut self,
        _pane_id: &str,
        text: &str,
        _skills: &[String],
        _typing: &mut dyn FnMut() -> bool,
        _on_wrote: &mut dyn FnMut(),
        _revalidate: &mut dyn FnMut() -> Result<(), PendingQueueError>,
        _before_key: &mut dyn FnMut(&str) -> Result<(), PendingQueueError>,
    ) -> Result<OpenCodeSkillTypeResult, PendingQueueError> {
        Ok(OpenCodeSkillTypeResult {
            attached: Vec::new(),
            missed: Vec::new(),
            prompt: vec![PromptPiece::Pasted {
                pasted: text.to_owned(),
            }],
        })
    }

    /// Starts an OpenCode watch handle for `command`, returning an opaque watch ID if started.
    fn start_opencode_watch(
        &mut self,
        _pane: &ComposerPane,
        _command: Option<&CommandSend>,
    ) -> Option<u64> {
        None
    }

    /// Commits a started OpenCode watch (`watch.commit`).
    fn commit_opencode_watch(
        &mut self,
        _watch_id: u64,
        _command: &CommandSend,
        _prompt: &[PromptPiece],
        _attached: &[String],
    ) {
    }

    /// Cancels a started OpenCode watch (`watch.cancel`).
    fn cancel_opencode_watch(&mut self, _watch_id: u64) {}

    /// Records a submitted prompt for prompt-detection heuristics (`noteSubmitted`).
    fn note_submitted(
        &mut self,
        _pane_id: &str,
        _text: &str,
        _command: Option<&CommandSend>,
        _at: u64,
    ) {
    }

    /// Records a chat message sent through FAP (`chatSentThroughFap`).
    fn chat_sent_through_fap(
        &mut self,
        _pane_id: &str,
        _agent: &str,
        _text: &str,
        _device_id: &str,
        _at: u64,
    ) -> Option<FapTurnInfo> {
        None
    }

    /// Registers a Codex server turn-wait token so the caller can invoke `turn_over` when it ends.
    fn register_codex_turn_wait(
        &mut self,
        _pane_id: &str,
        _turn_token: u64,
        _wait: pending_input::TurnWait,
    ) {
    }
}
