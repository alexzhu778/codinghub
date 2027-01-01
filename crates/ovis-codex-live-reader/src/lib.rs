#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 3 Codex live reader, process/pane discovery traits, and unified facade.
//!
//! Port of `ovis/server/codex.ts` Part 3 (lines 2600–3972 plus `processCodexHome`,
//! `paneCodexHome`, `paneCodexHomePlaced`, `windowsShellCodex`, `paneCodexProcess`,
//! `codexProcessesOf`, `codexShownRollout`, `codexOpenRollout`, `codexTranscriptPath`),
//! re-exporting Layer 1 (`ovis-codex-rollout-parser`) and Layer 2 (`ovis-codex-session-store`).

pub mod error;
pub mod executable;
pub mod live;
pub mod runtime;

// --- Layer 3 exports ---
pub use error::{CodexLiveReaderError, Result};
pub use executable::{
    CodexConversationMode, codex_app_server_socket, codex_args_at, codex_conversation_mode,
    env_entry, is_codex_executable, is_codex_interpreter, is_exec_run, is_remote_codex,
    option_value,
};
pub use live::{
    CodexLiveReader, CodexTranscript, CodexTranscriptOptions, CodexTranscriptSource,
    codex_open_rollout, codex_shown_rollout, codex_transcript_path, decoded_escapes, deep_strings,
    entity_form, line_forms, line_texts, question_reply, shown_markup, strings_in,
};
pub use runtime::{
    CodexLiveEnv, CodexProcess, CodexProcessesResult, HeldRollouts, HeldThreadHolder,
    MAX_PROC_FD_SCAN, MockCodexLiveEnv, OwnServerRolloutResult, PROCESS_HOME_CACHE_LIMIT,
    PROCESS_HOME_TTL_MS, PaneAgentInfo, PaneCodexHomePlacement, PaneProbe, ProcessHomeCache,
    ProcessProbe, RolloutDescriptorProof, RuntimePlatform, ServedConversationsResult, ServedProbe,
    ServedThread, WindowsHeldFileResult, certain_process_codex_home, codex_agent_info,
    codex_processes_of, home_in_ps_line, pane_codex_home, pane_codex_home_placed,
    pane_codex_process, parse_lsof_held_rollouts, parse_proc_locks, process_codex_home,
    windows_shell_codex,
};

// --- Layer 1 (`ovis-codex-rollout-parser`) re-exports ---
pub use ovis_codex_rollout_parser::{
    CodexParseState, CodexRolloutError, CodexTranscriptParser, CodexTurnEnd,
    DEFAULT_TURN_END_TAIL_BYTES, HistorySegment, PathStyle, QueuedQuestion, StoredCwdCondition,
    chain_complete, codex_call_failed, codex_history_limits, codex_history_segments,
    codex_history_tail, codex_home_in_ps_line, codex_last_turn_end, codex_output_text,
    codex_peers_in, codex_rollout_path, codex_turn_end, compressed_rollout,
    create_codex_transcript_parser, default_codex_home, default_codex_home_with, directory_key,
    forget_all_codex_state, forget_codex_state_for, forget_history_chain, forget_history_chains,
    interactive_codex_rollout, last_finished_answer, limit_codex_history_for_tests,
    parse_codex_transcript, patch_files, patch_text, read_range, rollout_header,
    rollout_inside_store, rollout_inside_store_with_style, rollout_meta_line, rollout_thread,
    same_directory, store_rollout_path, stored_cwd_condition, stored_cwds, turn_under_way,
    unanswered_codex_questions, without_memory_citations, without_verbatim_prefix,
};

// --- Layer 2 (`ovis-codex-session-store`) re-exports ---
pub use ovis_codex_session_store::{
    BoundRollout, Candidate, CodexExchange, CodexSessionStoreError, CodexStoreSchema,
    CodexThreadRecord, CodexThreadStore, FirstExchangeCandidate, FootedAnswer, FreshSessionProcess,
    InlineNode, ListItem, MarkdownBlock, MemoryCodexThreadStore, PeerFirstExchange,
    PeerScreenObservation, Said, ScreenFooter, ScreenPart, SessionBindingState, ShortCandidate,
    StoreSnapshotGuard, alnum, as_codex_title, bare_letters, binding_screen, codex_fresh_session,
    codex_screen_parts, codex_shown_text, collapsed, completed_answer_matches,
    completed_rows_match, displayed_first_exchange, footed_answer, footed_answer_matches,
    footed_short_transcript, footed_tail_transcript, footed_view, idle_turn_footer,
    is_interactive_source, marked_display, match_codex_first_exchange, match_codex_transcript,
    match_short_codex_answers, may_show_words, normalize_display, parse_markdown,
    peers_first_exchanges, prompt_key, reported_rollout, resumed_thread, said_text, shown_answers,
    shown_screen, shown_text, tail_said, thread_created_earliest_ms, thread_created_latest_ms,
    title_text_shows_id, titled_candidate, titled_thread, without_fences,
};

// --- Key baseline types re-exported for callers ---
pub use ovis_claude_store::{LaunchedProcess, ProcessRow};
pub use ovis_claude_transcript::stubs::{
    ConversationPart, ConversationTurn, SkillActivity, SkillEvidence, SkillStatus, TextPhase,
    ToolImage, ToolPart, ToolState, TurnRole,
};
pub use ovis_conversation_and_ledgers::conversation_shared::{FileIdValue, FileIdentity};
pub use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneProcessInfoProcess};
pub use ovis_pane_state::{AgentSessionInfo, HerdrPane};
