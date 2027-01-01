#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Pending-message queue state, turn-gate, birth-guard, agent-only rules, and delivery anchors
//! (`server/core/pending.ts` Part 1).
//!
//! Strictly scoped to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`,
//! `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini` exception.
//!
//! # Example
//!
//! ```
//! use ovis_herdr_client::PaneProcessInfoProcess;
//! use ovis_pending_queue::{
//!     HerdrBlockState, PendingIdentity, agent_runs, codex_screen_refusal, runs_agent_program,
//!     runs_other_program,
//! };
//!
//! let codex = PaneProcessInfoProcess {
//!     pid: 41001,
//!     name: "codex".to_owned(),
//!     argv0: None,
//!     argv: Some(vec!["codex".to_owned()]),
//!     cmdline: None,
//!     cwd: None,
//! };
//! assert!(runs_agent_program(&codex, Some("codex")));
//! assert!(!runs_other_program(&codex, Some("codex")));
//!
//! let shell = PaneProcessInfoProcess {
//!     pid: 41000,
//!     name: "bash".to_owned(),
//!     argv0: None,
//!     argv: Some(vec!["bash".to_owned()]),
//!     cmdline: None,
//!     cwd: None,
//! };
//! assert!(!runs_agent_program(&shell, Some("codex")));
//!
//! let mut id = PendingIdentity::new(Some("codex".to_owned()), "p1", None);
//! id.process_pid = Some(41001);
//! assert!(agent_runs(&id, true));
//! assert!(!agent_runs(&id, false));
//!
//! let rename_screen = "  Name thread\n› Type a name and press Enter\n  enter submit · esc back\n";
//! let err = codex_screen_refusal(rename_screen, None, false, HerdrBlockState::Rest);
//! assert!(err.as_ref().is_some_and(|e| e.code() == Some("agent_blocked") && e.is_unannounced()));
//! ```

pub mod agent_only;
pub mod birth_guard;
pub mod codex_screen;
pub mod delivery_anchors;
pub mod error;
pub mod host;
pub mod turn_gate;

// Re-export pending-input & pending-requests primitives so downstream `ovis-pending-leases`
// can import everything from `ovis-pending-queue` without duplicating types.
pub use ovis_conversation_and_ledgers::pending_requests::{
    BeginOutcome, DEFAULT_PENDING_LIMIT, EntryState, PendingInputError as RequestBookError,
    PendingInputErrorCode, PendingRequestBook,
};
pub use pending_input::{
    AgentStatus, Fault, FirstMessageAsk, HeldCopyReply, MAX_PENDING_PER_OWNER,
    MAX_PENDING_PER_PANE, PENDING_START_TIMEOUT_MS, PendingIdentity, PendingInputError,
    PendingInputs, PendingMessage, PendingRecord, PendingState, PendingWaiting, PiSession,
    RemovalOutcome, Removed, ResendHandle, ResendStart, TurnReceipt, TurnWait, UncertainMode,
    same_pending_identity, same_process_birth, submit_not_typed,
};

pub use agent_only::{
    agent_runs, is_retained_agent, process_name, runs_agent_program, runs_other_program,
    without_escapes,
};
pub use birth_guard::{
    current_identity, launch_gone, learn_identity, no_masked_prompt, pi_session, pin_pi_session,
    same_start, still_in_front, target_changed,
};
pub use codex_screen::{CODEX_UPDATE_MENU_TITLE, HerdrBlockState, codex_screen_refusal};
pub use delivery_anchors::{
    CodexDeliveryTracker, CodexTypedEntry, PI_RESUME_LIMIT, PI_RESUME_MS, PiCompletedEntry,
    PiFailReason, PiReceiptTracker, PiRemovalNotice, PiTypedReceipt,
};
pub use error::{
    AGY_SEND_NOW_QUEUED_MESSAGE, ATTACH_HELD_MESSAGE, CodexOwnScreenRefusal,
    FIRST_MESSAGE_RECEIPTS, PANE_GONE, PendingQueueError, WINDOWS_CTRL_ENTER,
    agent_not_ready_fault, agent_picker_refusal, first_message_unattended_fault,
    is_first_message_retry_code, launch_gone_fault, pasted_not_sent_fault,
    pi_session_unknown_fault, target_changed_fault, typed_while_waiting_fault,
};
pub use host::{
    CodexDataSendResult, CodexSteerOutcome, CodexSteerTarget, CurrentIdentityResult, DraftRefusal,
    FIRST_MESSAGE_OWNER, FapTurnInfo, OpenCodeSkillPlan, OpenCodeSkillTypeResult, PendingAcpChild,
    PendingContext, PendingItem, PendingLease, PendingOwner, PendingQueueConfig, PendingQueueHost,
    PiTranscriptLookup, SubmitReply,
};
pub use turn_gate::{
    DispatchCallbacks, DispatchRequest, NoopDispatchCallbacks, OmpStartEntry, OmpStartTracker,
    PendingContextOptions, dispatch_pending_text, is_claude_held_prompt, pending_context,
    to_pending_status,
};
