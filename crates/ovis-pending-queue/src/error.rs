//! Strongly typed errors, fault constants, and refusal types for `ovis-pending-queue`.

use std::fmt;

use ovis_core_composer_input::{
    AGENT_PICKER_MESSAGE, ClaudeDialogRefusal, ComposerError, InputDraftError, NO_AGENT_MESSAGE,
    PASTED_NOT_SENT_MESSAGE, pending_fault,
};
use ovis_dialogs_core::codex::CODEX_OWN_SCREEN_MESSAGE;
use ovis_herdr_client::{FailureViewOutput, HerdrError};
use pending_input::{Fault, PendingInputError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Pane-gone error code (`PANE_GONE`).
pub const PANE_GONE: &str = "pane_not_found";

/// Message when Agy accepted Enter while working and kept the message in its own queue.
pub const AGY_SEND_NOW_QUEUED_MESSAGE: &str =
    "Agy did not show this message to send now. If Agy queued it, it sends it when it is ready.";

/// Message when a pane's terminal is held by another web bridge (`ATTACH_HELD_MESSAGE`).
pub const ATTACH_HELD_MESSAGE: &str = "This pane's terminal is held by another session";

/// Win32-input-mode Ctrl+Enter sequence for native Windows panes (`WINDOWS_CTRL_ENTER`).
pub const WINDOWS_CTRL_ENTER: &str = "\u{001b}[13;28;10;1;8;1_\u{001b}[13;28;10;0;8;1_";

/// Maximum retained first-message receipts per pane (`FIRST_MESSAGE_RECEIPTS`).
pub const FIRST_MESSAGE_RECEIPTS: usize = 8;

/// Fault when the page that sent a first message disconnected or left the pane.
#[must_use]
pub fn first_message_unattended_fault() -> Fault {
    Fault::new(
        "first_message_unattended",
        "The page that sent this first message is gone; send it now or discard it",
    )
}

/// Fault when an agent-only message cannot find the agent in front.
#[must_use]
pub fn agent_not_ready_fault() -> Fault {
    Fault::new("agent_not_ready", NO_AGENT_MESSAGE)
}

/// Fault when the pane's terminal, PID, birth timestamp, or session changed.
#[must_use]
pub fn target_changed_fault() -> Fault {
    Fault::new(
        "pending_target_changed",
        "The pane's terminal or agent session changed; review the message before sending it again",
    )
}

/// Fault when Pi's session could not be confirmed before queuing/sending.
#[must_use]
pub fn pi_session_unknown_fault() -> Fault {
    Fault::new(
        "input_not_ready",
        "Pi's session could not be confirmed; review the saved message before sending it",
    )
}

/// Fault when the agent launched for a first message has ended.
#[must_use]
pub fn launch_gone_fault() -> Fault {
    Fault::new(
        "first_message_launch_ended",
        "The agent started for this message has ended; review the message before sending it",
    )
}

/// Fault when something was typed into the terminal while omp was starting.
#[must_use]
pub fn typed_while_waiting_fault() -> Fault {
    Fault::new(
        "typed_while_waiting",
        "Something was typed in this terminal while omp was starting. Check its input line there, then send this message",
    )
}

/// Fault when an agent-only message was pasted but its Enter was withheld.
#[must_use]
pub fn pasted_not_sent_fault() -> Fault {
    Fault::new("pasted_not_sent", PASTED_NOT_SENT_MESSAGE)
}

/// Returns `true` if `code` is in `FIRST_MESSAGE_RETRY_CODES`.
#[must_use]
pub fn is_first_message_retry_code(code: &str) -> bool {
    matches!(
        code,
        "input_not_ready" | "pending_lease_lost" | "disconnected" | "read_only"
    )
}

/// `agent_blocked` refusal for one of Codex's own screens or an unannounced agent picker
/// (`CodexOwnScreenRefusal`).
///
/// Herdr reports the agent at rest under it and emits no event when it closes, so a queued
/// message refused for it is held (and messages behind it are held in the same step).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexOwnScreenRefusal {
    pub code: String,
    pub message: String,
}

impl CodexOwnScreenRefusal {
    /// Creates a new `CodexOwnScreenRefusal` with the default Codex own-screen message.
    #[must_use]
    pub fn codex_default() -> Self {
        Self::new(CODEX_OWN_SCREEN_MESSAGE)
    }

    /// Creates a new `CodexOwnScreenRefusal` with a custom message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: "agent_blocked".to_owned(),
            message: message.into(),
        }
    }

    /// Creates a refusal for an unannounced agent picker (e.g., Devin's or Copilot's folder trust).
    #[must_use]
    pub fn agent_picker() -> Self {
        Self::new(AGENT_PICKER_MESSAGE)
    }

    /// Converts into a [`HerdrError`] with code `"agent_blocked"`.
    #[must_use]
    pub fn to_herdr_error(&self) -> HerdrError {
        HerdrError::new(self.code.clone(), self.message.clone())
    }
}

impl fmt::Display for CodexOwnScreenRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodexOwnScreenRefusal {}

/// Convenience constructor matching `agentPickerRefusal()` in `server/core/pending.ts`.
#[must_use]
pub fn agent_picker_refusal() -> PendingQueueError {
    PendingQueueError::CodexOwnScreen(CodexOwnScreenRefusal::agent_picker())
}

/// Unified error type for `ovis-pending-queue` and downstream `ovis-pending-leases`.
#[derive(Debug, Error)]
pub enum PendingQueueError {
    #[error("{0}")]
    Herdr(#[from] HerdrError),
    #[error("{0}")]
    Composer(#[from] ComposerError),
    #[error("{0}")]
    InputDraft(#[from] Box<InputDraftError>),
    #[error("{0}")]
    ClaudeDialogRefusal(#[from] ClaudeDialogRefusal),
    #[error("{0}")]
    CodexOwnScreen(#[from] CodexOwnScreenRefusal),
    #[error("{0}")]
    PendingInput(#[from] PendingInputError),
    #[error("{0}")]
    Other(String),
}

impl From<InputDraftError> for PendingQueueError {
    fn from(err: InputDraftError) -> Self {
        Self::InputDraft(Box::new(err))
    }
}

impl PendingQueueError {
    /// Constructs a [`PendingQueueError::Herdr`] with `code` and `message`.
    #[must_use]
    pub fn herdr(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Herdr(HerdrError::new(code, message))
    }

    /// Constructs a [`PendingQueueError::Herdr`] from a [`Fault`].
    #[must_use]
    pub fn from_fault(fault: Fault) -> Self {
        Self::Herdr(HerdrError::new(fault.code, fault.message))
    }

    /// Constructs a [`PendingQueueError::CodexOwnScreen`] with the default Codex own-screen message.
    #[must_use]
    pub fn codex_own_screen() -> Self {
        Self::CodexOwnScreen(CodexOwnScreenRefusal::codex_default())
    }

    /// Returns the structured error code if available.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Herdr(e) => Some(e.code.as_str()),
            Self::Composer(e) => e.code(),
            Self::InputDraft(e) => Some(e.code.as_str()),
            Self::ClaudeDialogRefusal(e) => Some(e.code.as_str()),
            Self::CodexOwnScreen(e) => Some(e.code.as_str()),
            Self::PendingInput(e) => Some(e.code.as_str()),
            Self::Other(_) => None,
        }
    }

    /// Returns `true` when this error is an unannounced screen/picker refusal
    /// (`CodexOwnScreenRefusal`).
    #[must_use]
    pub const fn is_unannounced(&self) -> bool {
        matches!(self, Self::CodexOwnScreen(_))
    }

    /// Returns `true` when this error is a `ClaudeDialogRefusal`.
    #[must_use]
    pub fn is_claude_dialog_refusal(&self) -> bool {
        matches!(
            self,
            Self::ClaudeDialogRefusal(_) | Self::Composer(ComposerError::ClaudeDialogRefusal(_))
        )
    }

    /// Returns the inner [`InputDraftError`] if this error represents an input-draft refusal.
    #[must_use]
    pub fn as_input_draft(&self) -> Option<&InputDraftError> {
        match self {
            Self::InputDraft(e) => Some(e.as_ref()),
            Self::Composer(ComposerError::InputDraft(e)) => Some(e.as_ref()),
            _ => None,
        }
    }

    /// Returns `true` if the error indicates the very first write to Herdr was refused before
    /// bytes reached the terminal (`refusedFirstWrite`).
    #[must_use]
    pub fn is_refused_first_write(&self) -> bool {
        match self {
            Self::Herdr(e) => ovis_core_composer_input::refused_first_write_herdr(e),
            Self::Composer(e) => ovis_core_composer_input::refused_first_write(e),
            _ => false,
        }
    }

    /// Converts this error into a protocol [`Fault`], applying `herdr_failure` when provided.
    #[must_use]
    pub fn to_fault(
        &self,
        herdr_failure: Option<&dyn Fn(&HerdrError) -> FailureViewOutput>,
    ) -> Fault {
        match self {
            Self::Herdr(e) => {
                let composer_err = ComposerError::Herdr(e.clone());
                let out = pending_fault(&composer_err, herdr_failure);
                Fault::new(out.code, out.message)
            }
            Self::Composer(e) => {
                let out = pending_fault(e, herdr_failure);
                Fault::new(out.code, out.message)
            }
            Self::InputDraft(e) => Fault::new(e.code.clone(), e.message.clone()),
            Self::ClaudeDialogRefusal(e) => Fault::new(e.code.clone(), e.message.clone()),
            Self::CodexOwnScreen(e) => Fault::new(e.code.clone(), e.message.clone()),
            Self::PendingInput(e) => Fault::new(e.code.clone(), e.message.clone()),
            Self::Other(msg) => Fault::new("herdr_error", msg.clone()),
        }
    }
}
