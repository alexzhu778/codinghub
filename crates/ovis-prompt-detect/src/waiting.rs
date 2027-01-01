//! Waiting-state determination, approval hub binding, plan file binding, and step predicates.
//!
//! Strictly scoped to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`).

use std::fmt::Write as _;

use ovis_agent_rules::agent_identity::{title_status, TitleStatus};
use ovis_approvals_hub::{held_body, ApprovalDialog, ApprovalHub, SocketAction};
use ovis_claude_history_artifacts::stubs::slice_utf16;
use ovis_conversation_and_ledgers::claude_question::{
    shows_held_question, HeldQuestion as LedgerHeldQuestion,
};
use ovis_conversation_and_ledgers::protocol::InteractivePrompt as LedgerInteractivePrompt;
use ovis_dialogs_core::shared::{InteractivePrompt, ParsedPrompt, PromptKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum UTF-16 code units of a Claude plan file included in the card body (`12_000`).
pub const PLAN_BODY_MAX_UTF16: usize = 12_000;

/// Responders whose card means the agent is actively waiting on the user (pruned to 9 engines).
///
/// Mirrors `WAITING_RESPONDERS` in Ovis `server/prompt.ts` with all unsupported engines removed
/// (`cmd-question`, `devin-trust`, `hermes-*`, `kiro-approval`, `omo-*`).
pub const WAITING_RESPONDERS: &[&str] = &[
    "claude-approval",
    "claude-confirm",
    "claude-plan",
    "claude-question",
    "claude-submit",
    "codex-approval",
    "codex-question",
    "codex-async-question",
    "codex-queued-question",
    "codex-menu",
    "agy-question",
    "agy-approval",
    "agy-trust",
    "devin-trust",
    "omp-approval",
    "omp-form",
    "omp-question",
    "omp-submit",
    "opencode-v1-question",
    "opencode-question",
    "opencode-permission",
];

/// Classification of what a waiting card asks the user for (`"permission" | "question" | null`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitingKind {
    Permission,
    Question,
    /// Card is in [`WAITING_RESPONDERS`] (e.g. a menu/confirmation), without a specific kind.
    Other,
}

impl WaitingKind {
    /// Returns the JSON string representation (`Some("permission")`, `Some("question")`, or `None` for `null`).
    #[must_use]
    pub fn as_json_str(self) -> Option<&'static str> {
        match self {
            Self::Permission => Some("permission"),
            Self::Question => Some("question"),
            Self::Other => None,
        }
    }
}

/// How an answer from a card was delivered to its agent (`AnswerWay` in `server/prompt.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnswerWay {
    Native,
    Record,
    Screen,
}

/// Returns `true` if `responder` is in [`WAITING_RESPONDERS`].
#[must_use]
pub fn is_waiting_responder(responder: &str) -> bool {
    WAITING_RESPONDERS.contains(&responder)
}

/// Determines the waiting classification of `parsed`, or `None` if it is not a waiting card
/// (e.g. user-opened picker, held message, or fallback card).
///
/// Mirrors `waitingKindOf` in Ovis `server/prompt.ts`.
#[must_use]
pub fn waiting_kind_of(parsed: &ParsedPrompt) -> Option<WaitingKind> {
    if !is_waiting_responder(&parsed.responder) {
        return None;
    }
    Some(match parsed.prompt.kind {
        PromptKind::Approval | PromptKind::Plan => WaitingKind::Permission,
        PromptKind::Question => WaitingKind::Question,
        _ => WaitingKind::Other,
    })
}

/// Computes the pane's effective wait status, respecting terminal-title status overrides.
///
/// Mirrors `waitStatus` in Ovis `server/prompt.ts`.
#[must_use]
pub fn wait_status<'a>(
    agent: &str,
    agent_status: &'a str,
    terminal_title: Option<&str>,
) -> &'a str {
    if matches!(
        title_status(Some(agent), terminal_title),
        Some(TitleStatus::Blocked)
    ) {
        "blocked"
    } else {
        agent_status
    }
}

/// Returns the [`ApprovalDialog`] descriptor for a command/question approval card that binds to
/// [`ApprovalHub`], or `None` for any other dialog (`approvalDialog` in `prompt.ts`).
#[must_use]
pub fn approval_dialog_of(parsed: &ParsedPrompt) -> Option<ApprovalDialog> {
    let command = parsed.approval_command.as_ref()?;
    Some(ApprovalDialog {
        command: command.clone(),
        kind: parsed.approval_kind.clone(),
    })
}

/// Returns `true` when `parsed` is a dialog that may only be surfaced while the approval hub
/// holds a matching request (`heldOnly` in `prompt.ts`).
#[must_use]
pub fn held_only(parsed: &ParsedPrompt) -> bool {
    parsed.approval_held_only == Some(true)
}

/// Returns `true` when `parsed`'s text was read from the agent's session record rather than off
/// the terminal screen alone (`readFromRecord` in `prompt.ts`, pruned of `omoQuestion` & `copilotAsk`).
#[must_use]
pub fn read_from_record(parsed: &ParsedPrompt) -> bool {
    parsed.omp_call.is_some()
        || parsed.record.is_some()
        || parsed.responder.starts_with("pi-questionnaire-")
}

/// Extracts the held-request ID suffix from `submitted_prompt_id` when the card was bound via
/// [`with_held_permission`] (`heldRequestOf` in `prompt.ts`).
#[must_use]
pub fn held_request_of(
    prompt_id_base: &str,
    submitted_prompt_id: &str,
    parsed: &ParsedPrompt,
    has_hub: bool,
) -> Option<String> {
    if !has_hub || approval_dialog_of(parsed).is_none() {
        return None;
    }
    let prefix = format!("{prompt_id_base}.");
    submitted_prompt_id
        .strip_prefix(&prefix)
        .map(ToOwned::to_owned)
}

fn to_ledger_prompt(prompt: &InteractivePrompt) -> Option<LedgerInteractivePrompt> {
    let val = serde_json::to_value(prompt).ok()?;
    serde_json::from_value(val).ok()
}

/// Binds a detected prompt to a held request in [`ApprovalHub`] (if present), updating its ID
/// and body to the verbatim held request, or suppressing it when [`held_only`] is set and no
/// matching request is held. Also returns any [`SocketAction`]s produced by `hub.shown(...)`.
///
/// Mirrors `withHeldPermission` in Ovis `server/prompt.ts`.
pub fn with_held_permission(
    pane_id: &str,
    mut prompt: InteractivePrompt,
    parsed: &ParsedPrompt,
    hub: Option<&mut ApprovalHub>,
) -> (Option<InteractivePrompt>, Vec<SocketAction>) {
    let dialog = approval_dialog_of(parsed);
    let (held, actions) = match (hub, dialog.as_ref()) {
        (Some(h), Some(d)) => {
            let (shown_req, actions) = h.shown(pane_id, Some(d));
            if let Some(ref req) = shown_req {
                if let Some(ref q) = req.question {
                    let ledger_q = LedgerHeldQuestion {
                        text: q.text.clone(),
                        options: q.options.clone(),
                        descriptions: q.descriptions.clone(),
                        multiple: q.multiple,
                    };
                    if let Some(ledger_p) = to_ledger_prompt(&prompt) {
                        if shows_held_question(&ledger_p, &ledger_q)
                            && h.only_open(pane_id, d, &req.id)
                        {
                            prompt.id = format!("{}.{}", prompt.id, req.id);
                        }
                    }
                    return (Some(prompt), actions);
                }
            }
            (shown_req, actions)
        }
        (Some(h), None) => {
            let (_, actions) = h.shown(pane_id, None);
            (None, actions)
        }
        (None, _) => (None, Vec::new()),
    };

    let Some(held) = held else {
        let out = if held_only(parsed) {
            None
        } else {
            Some(prompt)
        };
        return (out, actions);
    };

    prompt.id = format!("{}.{}", prompt.id, held.id);
    prompt.body = Some(held_body(&held.command, held.description.as_deref()));
    (Some(prompt), actions)
}

/// Computes the 8-hex-char SHA-256 revision of a Claude plan file's contents.
#[must_use]
pub fn plan_file_revision(plan_text: &str) -> String {
    let digest = Sha256::digest(plan_text.as_bytes());
    let mut hex = String::with_capacity(8);
    for b in &digest[..4] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Attaches the full Claude plan file body (up to 12,000 UTF-16 code units), path, and content
/// revision suffix to a `claude-plan` card (`withPlanFile` in `prompt.ts`).
#[must_use]
pub fn with_plan_file(
    mut prompt: InteractivePrompt,
    parsed: &ParsedPrompt,
    plan_text: &str,
    plan_path: &str,
) -> InteractivePrompt {
    if parsed.responder != "claude-plan" {
        return prompt;
    }
    let revision = plan_file_revision(plan_text);
    prompt.id = format!("{}.{revision}", prompt.id);
    prompt.body = Some(slice_utf16(plan_text, PLAN_BODY_MAX_UTF16).to_owned());
    prompt.plan_file = Some(plan_path.to_owned());
    prompt
}

/// Predicate checking whether an answered Claude dialog is still on screen during settling
/// (`claudeStepStill` in `server/prompt.ts`).
#[must_use]
pub fn claude_step_still(
    answered: &ParsedPrompt,
    shown: Option<&ParsedPrompt>,
    is_fallback: bool,
) -> bool {
    if is_fallback {
        return true;
    }
    let Some(shown) = shown else {
        return false;
    };
    if answered.responder == "claude-submit" {
        return shown.responder == "claude-submit";
    }
    if answered.responder != "claude-question" {
        return shown.responder == answered.responder
            && shown.prompt.title == answered.prompt.title
            && shown.prompt.question == answered.prompt.question
            && shown.prompt.body == answered.prompt.body;
    }
    shown.responder == "claude-question"
        && shown.prompt.question == answered.prompt.question
        && shown.prompt.options == answered.prompt.options
}
