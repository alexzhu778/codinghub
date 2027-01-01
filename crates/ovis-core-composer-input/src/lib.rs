#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Composer submission, framing, input-box safety checks, and terminal input lane
//! (`server/core/composer.ts` and `server/core/input.ts`).
//!
//! Strictly scoped to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`,
//! `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini` exception.
//!
//! # Example
//!
//! ```
//! use ovis_core_composer_input::{
//!     close_backslash, close_mention, codex_takes_as_data, model_switch_text, pending_text,
//!     submit_framing,
//! };
//!
//! assert_eq!(close_mention("check @src/lib.rs"), "check @src/lib.rs ");
//! assert_eq!(close_backslash(Some("pi"), "line\\"), "line\\ ");
//! assert_eq!(model_switch_text(Some("omp"), " /model "), "/switch");
//! assert!(codex_takes_as_data("explain this diff", "explain this diff"));
//! assert!(!codex_takes_as_data("see shot.png", "see shot.png"));
//!
//! let framed = submit_framing("hello\r\nworld\n\n", "hello\rworld", false).unwrap();
//! assert_eq!(framed.text, "hello\nworld");
//! assert_eq!(pending_text("hello\r\n").unwrap(), "hello");
//! ```

pub mod composer;
pub mod error;
pub mod input;
pub mod input_row;
pub mod text_rules;

// Re-export all symbols imported by downstream Task 016 crates (`ovis-pending-queue`, `ovis-pending-leases`).
pub use composer::{
    CLAUDE_DIALOG_POLL_MS, CLAUDE_DIALOG_WAIT_MS, CodexDataOutcome, CommandDataOutcome,
    ComposerHost, ComposerPane, MAX_CHAT_SUBMIT_CHARS, MAX_TYPED_SUBMIT_CHARS, OMP_REPORT_POLL_MS,
    OMP_STARTUP_MS, OmpWaitOptions, OpenCodeSkillTypeOutcome, PaneReadFormat, PaneReadSource,
    ProcessRoots, RESTORED_CLEAR_GAP_MS, RESTORED_CLEAR_RESERVE_MS, RESTORED_CLEAR_SETTLE_MS,
    SubmitConfirmation, SubmitFramed, SubmitOutcome, SubmitRequest, SubmitTextConfig,
    SubmitTextOptions, Submitter, TYPED_LINE_MAX, blocked_only_by_codex_queue, claude_box_reads,
    claude_dialog_closed, close_backslash, close_mention, codex_takes_as_data, create_submit_text,
    free_agent_input, free_claude_box, free_codex_input, model_switch_text, omp_starting_until,
    pending_identity, pending_text, shows_live, submit_framing, until_omp_reported,
};
pub use error::{
    CLAUDE_INPUT_DRAFT_MESSAGE, ClaudeDialogRefusal, ComposerError, InputDraftError, pending_fault,
    refused_first_write, refused_first_write_herdr,
};
pub use input::{
    AcpChildView, CapturedSighting, ClientId, ClientSnapshot, INSERT_DEADLINE_MS, InputFrame,
    InputLane, InputLaneConfig, InputLaneHost, InsertFrame, KeysFrame, LAST_TYPED_PRUNE_THRESHOLD,
    MAX_WAITING_KEYS, OutgoingFrame, PtyKind, SecretFrame, SightingId, TYPED_INTO_CAP,
    create_input_lane, is_single_terminal_reply,
};
pub use input_row::{
    InputRowState, ScreenCell, ScreenRow, ScreenSnapshot, agy_input_row, claude_input_row,
    codex_input_row, devin_input_row, draws_colour, grok_input_row, input_row_state,
    is_powerline_working_rule, omp_input_row, pi_input_row, powerline_working_rule_re,
    reads_input_row, reads_typed_draft, screen_from_ansi, typed_draft,
};
pub use text_rules::{
    AGENT_INPUT_DRAFT_MESSAGE, AGENT_PICKER_MESSAGE, CLAUDE_FOLDED_DRAFT_MESSAGE,
    FALLBACK_ENTER_WITHHELD_MESSAGE, INSERT_MAX_BYTES, INSERT_MAX_UNITS, InsertRefusal,
    NO_AGENT_MESSAGE, PASTED_NOT_SENT_MESSAGE, PromptSet, has_message_control_chars,
    insert_text_problem, masked_prompt_at_any_width, normalize_line_breaks, secret_prompt,
    utf16_len, valid_secret, without_trailing_breaks,
};
