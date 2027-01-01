//! Draft, suggestion, and viewport detection helpers for the 9 supported engines.
//!
//! Re-exports Claude input/suggestion/viewport helpers from `ovis-claude-history-artifacts`
//! and OMP suggestion parsing from `ovis-dialogs-omp` (strictly pruning `gjc` and `hermes`).

use ovis_claude_history_artifacts::stubs::ClaudeInputPromptStub;
use ovis_dialogs_core::shared::ParsedPrompt;

pub use ovis_claude_history_artifacts::claude_input::{
    claude_box_rows, claude_clearable_draft, claude_grey_input, claude_held_is_grey,
    claude_input_box_content, claude_input_box_text, claude_input_draft, claude_input_empty,
    claude_restored_draft, claude_rewind_open, claude_send_anyway_box, folded_placeholder,
    history_end_shows_live, is_claude_held, parse_claude_suggestion, shown_input_box,
    viewport_shows_live, ScrollOffset, CLAUDE_CLEAR_INPUT_KEYS, INPUT_BOX_SHOWN_CHARS,
    SUGGESTION_READ_MS,
};
pub use ovis_dialogs_omp::omp_input::parse_omp_suggestion;

/// Parses the agent's inline prompt suggestion from an ANSI viewport capture.
///
/// Supports `claude` and `omp` (pruned: `gjc`).
#[must_use]
pub fn parse_agent_suggestion(agent: &str, ansi: &str) -> Option<String> {
    match agent {
        "claude" => parse_claude_suggestion(ansi),
        "omp" => parse_omp_suggestion(ansi),
        _ => None,
    }
}

/// Returns `true` when `agent` supports inline suggestion parsing.
#[must_use]
pub fn supports_suggestions(agent: &str) -> bool {
    matches!(agent, "claude" | "omp")
}

/// Returns `true` when `status` indicates the agent is resting and may display a suggestion.
#[must_use]
pub fn is_resting_for_suggestion(status: Option<&str>) -> bool {
    matches!(status, Some("idle") | Some("done"))
}

/// Converts a [`ParsedPrompt`] into a [`ClaudeInputPromptStub`] for `claude_input` checks.
#[must_use]
pub fn claude_input_stub(parsed: &ParsedPrompt) -> ClaudeInputPromptStub {
    ClaudeInputPromptStub {
        body: parsed.prompt.body.clone(),
        responder: Some(parsed.responder.clone()),
    }
}

/// Checks whether a parsed Claude held-message card is actually grey placeholder text on the
/// visible ANSI viewport.
#[must_use]
pub fn claude_held_is_grey_parsed(parsed: &ParsedPrompt, viewport_ansi: Option<&str>) -> bool {
    let stub = claude_input_stub(parsed);
    claude_held_is_grey(&stub, viewport_ansi)
}
