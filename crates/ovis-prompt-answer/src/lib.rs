#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod answer;
pub mod codex_queue;
pub mod error;
pub mod handler;
pub mod host;
pub mod keys;
pub mod navigation;
pub mod opencode;

// ---------------------------------------------------------------------------
// Public `ovis-prompt-answer` API
// ---------------------------------------------------------------------------

pub use answer::{
    answer_prompt, before_key, confirm_claude_model_switch, read_request_card,
    restored_on_live_screen, AnswerPromptOutcome, ClaudeModelSwitchOutcome, PromptAnswerOptions,
    DEFAULT_ANSWER_DEADLINE_MS, FORM_MOVED_ON_MS, SETTLE_MS,
};
pub use codex_queue::{close_open_question, close_queue, open_queued_question};
pub use error::{KeyRefusalReason, PromptAnswerError};
pub use handler::{
    format_answer_log_line, handle_prompt_request, PanePromptResponse, PromptHttpRequest,
    PromptHttpResponse,
};
pub use host::{AnswerLogEntry, ClaudePlanInfo, PiAskUserAnswerOutcome, PromptAnswerHost};
pub use keys::{answer_keys, single_line_inline_editor};
pub use navigation::{handle_native_step_navigation, handle_tab_navigation};
pub use opencode::{
    answer_opencode_form, answer_opencode_permission, open_code_pane_on, OpenCodeAnswerOutcome,
    OPENCODE_CUSTOM_TEXT_MAX, OPENCODE_FORM_ANSWERS_MAX_BYTES,
};

// ---------------------------------------------------------------------------
// Complete `prompt.ts` facade aggregating `ovis-prompt-detect`
// ---------------------------------------------------------------------------

pub use ovis_prompt_detect::{
    // Commands & process helpers
    approval_dialog_of,
    build_opencode_form_parsed,
    claude_box_rows,
    claude_clearable_draft,
    claude_grey_input,
    claude_held_is_grey,
    claude_held_is_grey_parsed,
    claude_input_box_content,
    claude_input_box_ends_screen,
    claude_input_box_text,
    claude_input_draft,
    claude_input_empty,
    claude_input_stub,
    claude_restored_draft,
    claude_rewind_open,
    claude_send_anyway_box,
    claude_step_still,
    codex_questions_collapsed,
    command_send_from,
    current_prompt,
    default_parsed_meta,
    default_registry,
    fallback_card,
    folded_placeholder,
    full_registry,
    has_claude_tabs_bar,
    has_command_trigger,
    has_omp_tabs_hint,
    has_pi_tabs_bar,
    hash_asking_id,
    held_only,
    held_request_of,
    history_end_shows_live,
    hook_ran,
    idle_shell_holds_input_from_info,
    is_allowed_agent_or_unlabelled,
    is_claude_held,
    is_resting_for_suggestion,
    is_supported_engine,
    is_waiting_responder,
    normalize_pane_id,
    omp_owns_input_from_info,
    opencode_form_identity,
    outcome_identity,
    outcome_process,
    parse_agent_suggestion,
    parse_claude_suggestion,
    parse_fallback_prompt,
    parse_interactive_prompt,
    parse_omp_suggestion,
    parse_prompt_full,
    pi_lists_template,
    pi_owns_input_from_info,
    pi_runs_command,
    plain_screen,
    plan_file_revision,
    prompt_asking_id,
    public_prompt,
    read_from_record,
    read_known_prompt,
    read_prompt,
    removed_invisible,
    same_asking_card,
    same_process,
    shown_input_box,
    shown_prompt_text,
    strip_ansi_and_osc,
    supports_suggestions,
    to_public_prompt,
    validate_supported_engine,
    viewport_shows_live,
    wait_status,
    waiting_card,
    waiting_kind_of,
    with_held_permission,
    with_plan_file,
    // Types & constants
    AnswerStep,
    AnswerWay,
    AnsweredAsking,
    Asking,
    AskingSnapshot,
    BoundProcess,
    ChatSentEntry,
    CurrentPromptResult,
    DialogReader,
    DialogReaderKind,
    FallbackResult,
    HeardCommand,
    HeldCandidate,
    InteractivePrompt,
    InteractivePromptOption,
    InteractivePromptStep,
    KnownPromptResult,
    ManualPromptClock,
    OmpLookupEntry,
    OmpLookups,
    OmpTranscriptResult,
    OpenCodeClosed,
    OpenCodeFormMeta,
    OpenCodePendingResult,
    OpenCodePromptState,
    PaneCommandSend,
    PaneCommandVisibility,
    PaneSessionChange,
    ParsedPrompt,
    PromptAnswer,
    PromptClock,
    PromptDetectError,
    PromptDetectHost,
    PromptKind,
    PromptTracker,
    QueueRollout,
    ReadKnownOptions,
    ReadPromptResult,
    ScrollOffset,
    SettleMode,
    StampedPrompt,
    StoredQueueFront,
    SystemPromptClock,
    TrustAnswered,
    WaitingCardInfo,
    WaitingCardOutcome,
    WaitingKind,
    AGY_DRAW_MS,
    BINDING_WAIT_MS,
    CHAT_SENT_MAX,
    CLAUDE_CLEAR_INPUT_KEYS,
    FALLBACK_LOGGED_MAX,
    FORM_SETTLE_MS,
    HELD_WINDOW_MS,
    HOOK_HEARD_MAX,
    HOOK_HEARD_MS,
    INPUT_BOX_SHOWN_CHARS,
    OMP_LOOKUP_FAILURES,
    PLAN_BODY_MAX_UTF16,
    QUEUE_ROLLOUT_MS,
    SMALL_LRU_MAX,
    STALE_SESSION_LAG_MS,
    SUGGESTION_READ_MS,
    SUPPORTED_ENGINES,
    WAITING_RESPONDERS,
};

// Re-export key baseline interaction & navigation primitives used by callers.
pub use ovis_approvals_hub::{acp_prompt, answer_acp_prompt, AcpClient, ApprovalHub};
pub use ovis_dialogs_core::interaction_plan::{
    execute_interaction_plan, ExecutionOutcome, InteractionIo, InteractionPlan,
};
pub use ovis_dialogs_core::shared::{key, key_steps, navigation_keys, PromptAnswerDraft};
pub use ovis_dialogs_pi::pi_ask_navigate::{
    navigate_pi_ask, navigate_pi_ask_with_tabs, NavigateIo,
};
pub use ovis_dialogs_pi::step_navigate::{draft_kept, native_step_target, navigate_native_steps};
