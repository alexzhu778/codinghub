//! Strongly typed errors for composer submission and terminal input lanes.

use std::fmt;

use ovis_herdr_client::{FailureViewOutput, HerdrError, fault_of};
use pending_input::{PendingIdentity, PendingInputError, submit_not_typed};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default refusal message when Claude Code's input box is non-empty or unreadable.
pub const CLAUDE_INPUT_DRAFT_MESSAGE: &str = "Claude Code's input box is not empty (a draft, bash mode, or a box that could not be read); send or clear it in the terminal, then send this message";

/// Refusal error carrying a terminal input box draft snapshot (`InputDraftError`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDraftError {
    pub code: String,
    pub message: String,
    pub draft: Option<String>,
    pub identity: Option<PendingIdentity>,
    pub box_content: Option<String>,
    /// Distinguishes internal `ClaudeBoxMovedError` from ordinary `InputDraftError`.
    pub box_moved: bool,
}

impl InputDraftError {
    /// Creates an `input_draft` error with the default Claude draft message.
    #[must_use]
    pub fn new(
        draft: Option<String>,
        identity: Option<PendingIdentity>,
        box_content: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: "input_draft".to_owned(),
            message: message.into(),
            draft,
            identity,
            box_content,
            box_moved: false,
        }
    }

    /// Creates an `input_draft` error with the default [`CLAUDE_INPUT_DRAFT_MESSAGE`].
    #[must_use]
    pub fn claude_default(
        draft: Option<String>,
        identity: Option<PendingIdentity>,
        box_content: Option<String>,
    ) -> Self {
        Self::new(draft, identity, box_content, CLAUDE_INPUT_DRAFT_MESSAGE)
    }

    /// Creates a `ClaudeBoxMovedError` variant of `InputDraftError`.
    #[must_use]
    pub fn box_moved(box_content: Option<String>, message: impl Into<String>) -> Self {
        Self {
            code: "input_draft".to_owned(),
            message: message.into(),
            draft: None,
            identity: None,
            box_content,
            box_moved: true,
        }
    }

    /// Converts into a [`HerdrError`] with code `"input_draft"`.
    #[must_use]
    pub fn to_herdr_error(&self) -> HerdrError {
        HerdrError::new(self.code.clone(), self.message.clone())
    }
}

impl fmt::Display for InputDraftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InputDraftError {}

/// `agent_blocked` refusal for a dialog named in Claude's PID record (`ClaudeDialogRefusal`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeDialogRefusal {
    pub code: String,
    pub message: String,
}

impl ClaudeDialogRefusal {
    /// Creates a new `ClaudeDialogRefusal` (`code == "agent_blocked"`).
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: "agent_blocked".to_owned(),
            message: message.into(),
        }
    }

    /// Converts into a [`HerdrError`] with code `"agent_blocked"`.
    #[must_use]
    pub fn to_herdr_error(&self) -> HerdrError {
        HerdrError::new(self.code.clone(), self.message.clone())
    }
}

impl fmt::Display for ClaudeDialogRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClaudeDialogRefusal {}

/// Unified error type for `ovis-core-composer-input` operations.
#[derive(Debug, Error)]
pub enum ComposerError {
    #[error("{0}")]
    Herdr(#[from] HerdrError),
    #[error("{0}")]
    InputDraft(#[from] Box<InputDraftError>),
    #[error("{0}")]
    ClaudeDialogRefusal(#[from] ClaudeDialogRefusal),
    #[error("{0}")]
    PendingInput(#[from] PendingInputError),
    #[error("{0}")]
    Other(String),
}

impl From<InputDraftError> for ComposerError {
    fn from(err: InputDraftError) -> Self {
        Self::InputDraft(Box::new(err))
    }
}

impl ComposerError {
    /// Constructs a [`ComposerError::InputDraft`] with a boxed [`InputDraftError`].
    #[must_use]
    pub fn input_draft(err: InputDraftError) -> Self {
        Self::InputDraft(Box::new(err))
    }

    /// Constructs a [`ComposerError::Herdr`] with `code` and `message`.
    #[must_use]
    pub fn herdr(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Herdr(HerdrError::new(code, message))
    }

    /// Returns the error code if this is a structured Herdr/composer/pending error.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Herdr(err) => Some(err.code.as_str()),
            Self::InputDraft(err) => Some(err.code.as_str()),
            Self::ClaudeDialogRefusal(err) => Some(err.code.as_str()),
            Self::PendingInput(err) => Some(err.code.as_str()),
            Self::Other(_) => None,
        }
    }

    /// Returns the human-readable error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Herdr(err) => err.message.as_str(),
            Self::InputDraft(err) => err.message.as_str(),
            Self::ClaudeDialogRefusal(err) => err.message.as_str(),
            Self::PendingInput(err) => err.message.as_str(),
            Self::Other(msg) => msg.as_str(),
        }
    }

    /// Returns `true` if this is a Herdr-family error (`Herdr`, `InputDraft`, or `ClaudeDialogRefusal`)
    /// matching `code`.
    #[must_use]
    pub fn is_herdr_code(&self, code: &str) -> bool {
        match self {
            Self::Herdr(err) => err.code == code,
            Self::InputDraft(err) => err.code == code,
            Self::ClaudeDialogRefusal(err) => err.code == code,
            Self::PendingInput(_) | Self::Other(_) => false,
        }
    }

    /// Returns `true` if this error is a `HerdrError` (including `InputDraftError` and `ClaudeDialogRefusal`).
    #[must_use]
    pub fn is_herdr_like(&self) -> bool {
        matches!(
            self,
            Self::Herdr(_) | Self::InputDraft(_) | Self::ClaudeDialogRefusal(_)
        )
    }

    /// Returns `true` if this is an internal `ClaudeBoxMovedError`.
    #[must_use]
    pub fn is_claude_box_moved(&self) -> bool {
        matches!(self, Self::InputDraft(err) if err.box_moved)
    }
}

/// A reply from herdr refusing the first input, not a missing reply or a refusal after a paste
/// (`refusedFirstWrite`).
#[must_use]
pub fn refused_first_write_herdr(error: &HerdrError) -> bool {
    error.from_reply && (error.code == "agent_not_found" || submit_not_typed(&error.code))
}

/// Checks whether a [`ComposerError`] represents a first-write refusal from herdr (`refusedFirstWrite`).
#[must_use]
pub fn refused_first_write(error: &ComposerError) -> bool {
    match error {
        ComposerError::Herdr(err) => refused_first_write_herdr(err),
        _ => false,
    }
}

/// Maps a pending-queue error into a user-facing `{ code, message }` fault (`pendingFault`).
#[must_use]
pub fn pending_fault(
    error: &ComposerError,
    view: Option<&dyn Fn(&HerdrError) -> FailureViewOutput>,
) -> FailureViewOutput {
    match error {
        ComposerError::PendingInput(err) => FailureViewOutput {
            code: err.code.clone(),
            message: err.message.clone(),
        },
        ComposerError::Herdr(err) => fault_of(Ok(err), "submit_failed", view),
        ComposerError::InputDraft(err) => {
            let herdr = err.to_herdr_error();
            fault_of(Ok(&herdr), "submit_failed", view)
        }
        ComposerError::ClaudeDialogRefusal(err) => {
            let herdr = err.to_herdr_error();
            fault_of(Ok(&herdr), "submit_failed", view)
        }
        ComposerError::Other(msg) => fault_of(Err(msg.as_str()), "submit_failed", view),
    }
}
