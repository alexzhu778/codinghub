#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod commands;
pub mod detect;
pub mod error;
pub mod opencode_card;
pub mod registry;
pub mod state;
pub mod suggestions;
pub mod waiting;

// Re-exports for downstream crates (`ovis-prompt-answer`) and external callers.
pub use commands::{
    command_send_from, has_command_trigger, hook_ran, idle_shell_holds_input_from_info,
    omp_owns_input_from_info, outcome_identity, outcome_process, pi_lists_template,
    pi_owns_input_from_info, pi_runs_command, same_process, BoundProcess, PaneCommandSend,
    PaneCommandVisibility, PaneSessionChange,
};
pub use detect::{
    current_prompt, default_parsed_meta, fallback_card, read_known_prompt, read_prompt,
    shown_prompt_text, to_public_prompt, waiting_card, CurrentPromptResult, FallbackResult,
    KnownPromptResult, OmpTranscriptResult, OpenCodePendingResult, PromptDetectHost,
    ReadKnownOptions, ReadPromptResult, SettleMode, WaitingCardInfo, WaitingCardOutcome,
};
pub use error::PromptDetectError;
pub use opencode_card::{build_opencode_form_parsed, opencode_form_identity, OpenCodeFormMeta};
pub use registry::{
    claude_input_box_ends_screen, codex_questions_collapsed, default_registry, full_registry,
    has_claude_tabs_bar, has_omp_tabs_hint, has_pi_tabs_bar, is_allowed_agent_or_unlabelled,
    is_supported_engine, normalize_pane_id, parse_interactive_prompt, parse_prompt_full,
    plain_screen, strip_ansi_and_osc, validate_supported_engine, SUPPORTED_ENGINES,
};
pub use state::{
    hash_asking_id, prompt_asking_id, same_asking_card, AnsweredAsking, Asking, AskingSnapshot,
    ChatSentEntry, HeardCommand, HeldCandidate, ManualPromptClock, OmpLookupEntry, OmpLookups,
    OpenCodeClosed, PromptClock, PromptTracker, QueueRollout, StampedPrompt, StoredQueueFront,
    SystemPromptClock, TrustAnswered, AGY_DRAW_MS, BINDING_WAIT_MS, CHAT_SENT_MAX,
    FALLBACK_LOGGED_MAX, FORM_SETTLE_MS, HELD_WINDOW_MS, HOOK_HEARD_MAX, HOOK_HEARD_MS,
    OMP_LOOKUP_FAILURES, QUEUE_ROLLOUT_MS, SMALL_LRU_MAX, STALE_SESSION_LAG_MS,
};
pub use suggestions::{
    claude_box_rows, claude_clearable_draft, claude_grey_input, claude_held_is_grey,
    claude_held_is_grey_parsed, claude_input_box_content, claude_input_box_text,
    claude_input_draft, claude_input_empty, claude_input_stub, claude_restored_draft,
    claude_rewind_open, claude_send_anyway_box, folded_placeholder, history_end_shows_live,
    is_claude_held, is_resting_for_suggestion, parse_agent_suggestion, parse_claude_suggestion,
    parse_omp_suggestion, shown_input_box, supports_suggestions, viewport_shows_live, ScrollOffset,
    CLAUDE_CLEAR_INPUT_KEYS, INPUT_BOX_SHOWN_CHARS, SUGGESTION_READ_MS,
};
pub use waiting::{
    approval_dialog_of, claude_step_still, held_only, held_request_of, is_waiting_responder,
    plan_file_revision, read_from_record, wait_status, waiting_kind_of, with_held_permission,
    with_plan_file, AnswerWay, WaitingKind, PLAN_BODY_MAX_UTF16, WAITING_RESPONDERS,
};

// Re-export key baseline dialog & OpenCode types used by Crate 4 (`ovis-prompt-answer`).
pub use ovis_dialogs_core::claude::removed_invisible;
pub use ovis_dialogs_core::fallback::parse_fallback_prompt;
pub use ovis_dialogs_core::shared::{
    public_prompt, AnswerStep, DialogReader, DialogReaderKind, InteractivePrompt,
    InteractivePromptOption, InteractivePromptStep, ParsedPrompt, PromptAnswer, PromptKind,
};
pub use ovis_opencode_core::opencode_prompt::OpenCodePromptState;
