//! Strongly typed errors for 9-engine prompt answer routing and key execution.

use ovis_approvals_codex::CodexApprovalsError;
use ovis_approvals_hub::ApprovalHubError;
use ovis_prompt_detect::PromptDetectError;
use thiserror::Error;

/// Why a terminal key or step was refused before reaching the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRefusalReason {
    /// A `pi-ask` extension form is active on the pane and refuses terminal key injection.
    PiAskFormOpen,
    /// `omp` is no longer in the pane's foreground process group.
    OmpNotInFront,
    /// `pi` is no longer in the pane's foreground process group.
    PiNotInFront,
    /// The bound OMP ask tool call closed or was replaced.
    OmpCallChanged,
    /// The bound session-record request (`agy`, `grok`, etc.) closed or changed.
    RecordChanged,
    /// A multi-step question navigation lapsed (deadline, cancellation, or asking ended).
    MoveLapsed,
    /// A Codex served question was already closed/answered on the Codex server.
    CodexQuestionClosed,
    /// The screen or card changed before verification passed.
    ScreenChanged,
    /// The answer deadline expired before the guard or screen read finished.
    DeadlineExceeded,
    /// The request was aborted or cancelled before the write reached the pane.
    Cancelled,
}

impl std::fmt::Display for KeyRefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::PiAskFormOpen => "pi-ask form is open and refuses keys",
            Self::OmpNotInFront => "omp is not in the pane foreground",
            Self::PiNotInFront => "pi is not in the pane foreground",
            Self::OmpCallChanged => "omp ask call changed or closed",
            Self::RecordChanged => "session record request changed or closed",
            Self::MoveLapsed => "question navigation lapsed",
            Self::CodexQuestionClosed => "codex question already closed",
            Self::ScreenChanged => "prompt screen changed before key send",
            Self::DeadlineExceeded => "answer deadline exceeded",
            Self::Cancelled => "answer cancelled before key send",
        };
        f.write_str(msg)
    }
}

/// Errors produced by `ovis-prompt-answer`.
#[derive(Debug, Error)]
pub enum PromptAnswerError {
    /// Client supplied an invalid or unsupported answer payload (HTTP 400 `invalid_answer`).
    #[error("{0}")]
    InvalidAnswer(String),

    /// Missing or blank `pane_id` (HTTP 400 `missing_pane_id`).
    #[error("pane_id is required.")]
    MissingPaneId,

    /// Malformed JSON request body (HTTP 400 `invalid_json`).
    #[error("The request body must be valid JSON.")]
    InvalidJson(String),

    /// HTTP method mismatch on `/api/pane/prompt` or `/api/pane/prompt/answer`.
    #[error("{0}")]
    MethodNotAllowed(String),

    /// Unsupported or pruned agent engine.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),

    /// The prompt changed, disappeared, or was already answered (HTTP 409 `prompt_changed`).
    #[error("{0}")]
    PromptChanged(String),

    /// A pre-key guard or verification refused sending a key (maps to HTTP 409 `prompt_changed`).
    #[error("key refused: {0}")]
    KeyRefused(KeyRefusalReason),

    /// Upstream service (e.g. OpenCode) is unavailable (HTTP 502 `service_unavailable`).
    #[error("{0}")]
    ServiceUnavailable(String),

    /// Upstream reply timed out or dropped after send (HTTP 504 `reply_unconfirmed`).
    #[error("{0}")]
    ReplyUnconfirmed(String),

    /// Upstream service returned an unexpected error status (HTTP 502 `reply_failed`).
    #[error("{message}")]
    ReplyFailed { status: u16, message: String },

    /// Terminal I/O (`herdr`) failure preserving error code (`cancelled`, `connect_failed`, etc.).
    #[error("herdr error ({code}): {message}")]
    Herdr { code: String, message: String },

    /// Underlying prompt detection error.
    #[error(transparent)]
    Detect(#[from] PromptDetectError),

    /// Underlying approval hub error.
    #[error(transparent)]
    ApprovalHub(#[from] ApprovalHubError),

    /// Underlying Codex approvals error.
    #[error(transparent)]
    CodexApprovals(#[from] CodexApprovalsError),

    /// Generic backend or transport error.
    #[error("{0}")]
    Backend(String),
}

impl PromptAnswerError {
    /// Standard 409 `prompt_changed` error matching `server/prompt.ts`.
    #[must_use]
    pub fn prompt_changed() -> Self {
        Self::PromptChanged("The interactive prompt changed; reopen it and try again.".to_string())
    }

    /// Returns `true` when the error represents a `herdr` error proven to happen before writing
    /// (`cancelled` or `connect_failed`).
    #[must_use]
    pub fn is_herdr_before_write(&self) -> bool {
        matches!(
            self,
            Self::Herdr { code, .. } if code == "cancelled" || code == "connect_failed"
        )
    }

    /// Returns `true` when the error is a `herdr` cancellation error.
    #[must_use]
    pub fn is_herdr_cancelled(&self) -> bool {
        matches!(self, Self::Herdr { code, .. } if code == "cancelled")
    }

    /// HTTP status code and machine error code matching `server/prompt.ts` & `server/http.ts`.
    #[must_use]
    pub fn http_status_and_code(&self) -> (u16, &'static str) {
        match self {
            Self::InvalidAnswer(_) => (400, "invalid_answer"),
            Self::MissingPaneId => (400, "missing_pane_id"),
            Self::InvalidJson(_) => (400, "invalid_json"),
            Self::MethodNotAllowed(_) => (400, "method_not_allowed"),
            Self::UnsupportedEngine(_) => (400, "unsupported_engine"),
            Self::PromptChanged(_) | Self::KeyRefused(_) => (409, "prompt_changed"),
            Self::ServiceUnavailable(_) => (502, "service_unavailable"),
            Self::ReplyUnconfirmed(_) => (504, "reply_unconfirmed"),
            Self::ReplyFailed { .. } => (502, "reply_failed"),
            Self::Herdr { .. }
            | Self::Detect(_)
            | Self::ApprovalHub(_)
            | Self::CodexApprovals(_)
            | Self::Backend(_) => (500, "internal_error"),
        }
    }
}
