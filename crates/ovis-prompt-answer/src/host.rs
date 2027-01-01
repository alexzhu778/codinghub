//! Injectable host trait (`PromptAnswerHost`) abstracting all terminal I/O, HTTP/OpenCode
//! service replies, clock/sleep, approval hub, ACP, Codex server, and Pi ask-user backends.
//!
//! Extends [`PromptDetectHost`] from `ovis-prompt-detect` so every answer path runs 100%
//! deterministically offline with zero real network calls or subprocess spawns.

use indexmap::IndexMap;
use ovis_approvals_hub::{AcpClient, ApprovalHub};
use ovis_dialogs_core::shared::{OpenCodePermissionDecision, ParsedPrompt, PromptAnswer};
use ovis_opencode_core::opencode_prompt::OpenCodeFormAnswerValue;
use ovis_opencode_runtime::service::OpenCodeReplyResult;
use ovis_pi_codex_readers::codex_question::AnswerServedOutcome;
use ovis_prompt_detect::{AnswerWay, PromptDetectHost};

use crate::error::PromptAnswerError;

/// Resolved Claude plan file payload returned by [`PromptAnswerHost::claude_plan_file`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudePlanInfo {
    pub path: String,
    pub text: String,
}

/// Result of answering a `pi-ask-user` card through the Pi extension bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAskUserAnswerOutcome {
    /// Whether the HTTP-level action succeeded (including intermediate step navigation).
    pub ok: bool,
    /// HTTP status code when `!ok` (e.g. `400`, `409`, `502`, `504`).
    pub status: u16,
    /// Optional error code when `!ok`.
    pub error_code: Option<String>,
    /// Optional error message when `!ok`.
    pub error_message: Option<String>,
    /// Whether the final form answer was actually delivered to Pi (triggers `delivered = Native`
    /// and `form_answered`).
    pub answered: bool,
}

impl PiAskUserAnswerOutcome {
    /// Intermediate step saved or navigated without yet submitting the final form.
    #[must_use]
    pub fn step_ok() -> Self {
        Self {
            ok: true,
            status: 200,
            error_code: None,
            error_message: None,
            answered: false,
        }
    }

    /// Final form answer delivered to the Pi extension.
    #[must_use]
    pub fn submitted() -> Self {
        Self {
            ok: true,
            status: 200,
            error_code: None,
            error_message: None,
            answered: true,
        }
    }

    /// Rejection / error from the Pi extension bridge.
    #[must_use]
    pub fn error(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            status,
            error_code: Some(code.into()),
            error_message: Some(message.into()),
            answered: false,
        }
    }
}

/// Structured audit entry emitted once per answer attempt that reached the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerLogEntry {
    pub pane_id: String,
    pub matched: bool,
    pub outcome: String,
    pub record: Option<String>,
}

/// Injectable backend trait for 9-engine prompt answering (`ovis-prompt-answer`).
pub trait PromptAnswerHost: PromptDetectHost {
    /// Sends terminal key names (`paneSendKeys`) to `pane_id`.
    ///
    /// When `skip_draft_hold` is `true`, herdr-core skips holding the next chat message behind
    /// card keys.
    fn send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError>;

    /// Sends literal text (`paneSendText`) to `pane_id`.
    fn send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError>;

    /// Current monotonic/wall timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Deterministic sleep hook (in tests, advances the fake clock without blocking).
    fn sleep_ms(&mut self, _ms: u64) {}

    /// Optional custom `beforeKey` guard override (mirrors `PromptRequestOptions.beforeKey`).
    ///
    /// Return `Some(Ok(()))` or `Some(Err(...))` to override the default guard, or `None` to run
    /// the standard 9-engine `before_key` check (`pi` ask-form refusal & `omp` foreground check).
    fn before_key_override(
        &mut self,
        _pane_id: &str,
        _agent: &str,
    ) -> Option<Result<(), PromptAnswerError>> {
        None
    }

    /// Checks whether OMP's open ask tool call `call` is still the pane's open call.
    fn omp_call_still_open(
        &mut self,
        _pane_id: &str,
        _cwd: &str,
        _call: &str,
    ) -> Result<bool, PromptAnswerError> {
        Ok(true)
    }

    /// Returns `true` if a Codex served question is already closed/answered on the Codex server.
    fn codex_question_closed(&mut self, _pane_id: &str, _parsed: &ParsedPrompt) -> bool {
        false
    }

    /// Attempts to answer a Codex served question natively via the Codex server (`answerServed`).
    fn codex_answer_served(
        &mut self,
        _pane_id: &str,
        _parsed: &ParsedPrompt,
        _answer: &PromptAnswer,
    ) -> Option<AnswerServedOutcome> {
        None
    }

    /// Checks whether a session-record request (`agy`, `grok`, etc.) settled after key delivery.
    fn record_settled(&mut self, _pane_id: &str, _agent: &str, _record_id: &str) -> Option<String> {
        None
    }

    /// Returns the verified OpenCode service version if currently reachable.
    fn opencode_service_version(&mut self) -> Result<Option<String>, PromptAnswerError> {
        Ok(None)
    }

    /// Replies to an OpenCode permission request (`replyOpenCodePermission`).
    fn reply_opencode_permission(
        &mut self,
        _session_id: &str,
        _request_id: &str,
        _decision: OpenCodePermissionDecision,
    ) -> Result<OpenCodeReplyResult, PromptAnswerError> {
        Ok(OpenCodeReplyResult {
            ok: false,
            status: 502,
        })
    }

    /// Replies to an OpenCode question form (`replyOpenCodeForm`).
    fn reply_opencode_form(
        &mut self,
        _session_id: &str,
        _form_id: &str,
        _answers: &IndexMap<String, OpenCodeFormAnswerValue>,
    ) -> Result<OpenCodeReplyResult, PromptAnswerError> {
        Ok(OpenCodeReplyResult {
            ok: false,
            status: 502,
        })
    }

    /// Answers a `pi-ask-user` card via the Pi extension bridge (`answerPiAskUser`).
    fn answer_pi_ask_user(
        &mut self,
        _pane_id: &str,
        _parsed: &ParsedPrompt,
        _answer: &PromptAnswer,
    ) -> Result<PiAskUserAnswerOutcome, PromptAnswerError> {
        Ok(PiAskUserAnswerOutcome::error(
            409,
            "prompt_changed",
            "The interactive prompt changed; reopen it and try again.",
        ))
    }

    /// Resolves the Claude plan file (`path` and full `text`) for `pane_id`, if any.
    fn claude_plan_file(
        &mut self,
        _pane_id: &str,
    ) -> Result<Option<ClaudePlanInfo>, PromptAnswerError> {
        Ok(None)
    }

    /// Mutable access to an ACP child client owning `pane_id`, paired with its harness name.
    fn acp_client_for_pane(&mut self, _pane_id: &str) -> Option<(String, &mut dyn AcpClient)> {
        None
    }

    /// Mutable access to the [`ApprovalHub`] holding hook requests for this server.
    fn approval_hub_mut(&mut self) -> Option<&mut ApprovalHub> {
        None
    }

    /// Read-only access to the [`ApprovalHub`] holding hook requests for this server.
    fn approval_hub(&self) -> Option<&ApprovalHub> {
        None
    }

    /// Called right as an answer begins on `pane_id` (mirrors `onAnswering` / `onPromptAnswering`).
    fn on_answering_begin(&mut self, _pane_id: &str) {}

    /// Called once when an answer ends on `pane_id`.
    fn on_answering_end(
        &mut self,
        _pane_id: &str,
        _way: Option<AnswerWay>,
        _waited_on: bool,
        _asking: Option<&str>,
    ) {
    }

    /// Called with the structured answer log entry (`logAnswer`).
    fn on_answer_log(&mut self, _entry: &AnswerLogEntry) {}
}
