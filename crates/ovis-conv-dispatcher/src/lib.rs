#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 3 (`ovis-conv-dispatcher`) of Ovis's conversation aggregator (`server/conversation.ts`).
//!
//! Unified facade over Layer 1 (`ovis-conv-normalize`) and Layer 2 (`ovis-conv-pagination`),
//! strictly scoped to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`,
//! `omp`, `opencode`, `pi`, `zcode`):
//! - Trait-based 9-engine dispatch ([`ConversationDispatcher`], [`EngineReader`], [`PaneRuntime`],
//!   [`InMemoryPaneRuntime`], [`NativeTranscript`])
//! - Process probing & stopped-job detection ([`agent_processes_checked`], [`stopped_agent_job`],
//!   [`hc_attach_word`], [`claude_processes`], [`claude_pane_pid`], [`pane_process_roots`])
//! - OMP store validation & descriptor-pinned authorization ([`omp_session_store`],
//!   [`omp_authorized_transcript`], [`resolve_omp_transcript`])
//! - Windowed command transcript reading ([`CommandTranscript`], [`CommandTranscriptCache`],
//!   [`window_start`])
//! - Tool output & image asset lookups ([`transcript_tool_output`], [`pi_tool_output`],
//!   [`output_in_text`], [`active_history_text`], [`transcript_image`], [`codex_prompt_image`],
//!   [`codex_tool_image`], [`pi_transcript_image`], [`omp_transcript_image`])
//! - Push/watch & live delta contract coordination ([`ConversationWatchCoordinator`],
//!   [`ConversationWatchRequest`], [`PushFrame`])

pub mod assets;
pub mod command_transcript;
pub mod dispatcher;
pub mod error;
pub mod omp_store;
pub mod process;
pub mod push;
pub mod runtime;

pub use assets::{
    PICTURE_TEXT_BYTES, TOOL_OUTPUT_MAX, TranscriptPicture, active_history_text,
    codex_prompt_image, codex_tool_image, is_supported_image_ref, is_valid_tool_ref,
    omp_transcript_image, output_in_text, pi_tool_output, pi_transcript_image, read_authorized,
    transcript_image, transcript_tool_output, trim_tool_output,
};
pub use command_transcript::{
    COMMAND_TRANSCRIPT_CACHE_MAX, CommandTranscript, CommandTranscriptCache, REMEMBERED_BRANCHES,
    WINDOW_CHUNK_BYTES, window_start,
};
pub use dispatcher::{ConversationDispatcher, DispatchOptions};
pub use error::{ConvDispatcherError, Result};
pub use omp_store::{
    OmpAuthorizedTranscript, OmpResolvedTranscript, OmpRouteResolution, omp_authorized_transcript,
    omp_session_store, resolve_omp_transcript,
};
pub use process::{
    ClaudePaneSession, ForegroundCapability, JOB_DEPTH, JOB_PROCESSES, PaneProcessRoots,
    ProcessProbe, agent_processes_checked, claude_pane_pid, claude_processes, hc_attach_word,
    pane_process_roots, parse_proc_stat, select_agent_process_in_front, select_agent_processes,
    stopped_agent_job, supported_agent_process_in_front,
};
pub use push::{
    ClientId, ConversationWatchCoordinator, ConversationWatchRequest, MAX_DETACHED_WATCHES,
    PushFrame,
};
pub use runtime::{
    AcpAsset, AgyStoreRef, EngineReader, EngineResolveContext, InMemoryPaneRuntime,
    NativeTranscript, PaneRuntime, ServedCodexStatus,
};

// Re-export full Layer 1 (`ovis-conv-normalize`) public API.
pub use ovis_conv_normalize::{
    AbandonedBranches, AuthorizedFile, CLAUDE_LONG_WINDOW, CLAUDE_STANDARD_WINDOW, ClaudeSetting,
    ClaudeSettingHistory, ConvNormalizeError, ConversationMetadata, ConversationNotStarted,
    ConversationPage, ConversationReadPending, ConversationSource, ConversationTurn,
    ConversationUnavailable, DEFAULT_MAX_PARTS_PER_TURN, DEFAULT_MAX_TEXT_BYTES,
    DEFAULT_MAX_TOOL_OUTPUT_BYTES, DEFAULT_PAGE_PROMPTS, FileIdentity, HistoryBoundaryScan,
    HistoryChanged, IncrementalSource, LIVE_TURN_BYTES, LIVE_TURN_ENTRIES, LiveTurnBudgetBucket,
    MAX_PAGE_BYTES, MAX_PAGE_PROMPTS, MAX_TURNS, METADATA_HEAD_BYTES, MetadataFold,
    NormalizeLimits, PANE_READS_MAX, PI_PAGE_CACHE_BYTES, PREFIX_BYTES, PaneContext,
    ParseTurnsOptions, RecognizedConversation, RevisionStat, RevisionTracker, ServedThreadSettings,
    StreamSource, SupportedEngine, TRANSCRIPT_WINDOW_BYTES, ToldMode, ToldSession, TrackedSetting,
    TruncatedOutput, TurnRole, agy_user_text, answer_version, answer_version_with_salt,
    apply_part_and_byte_limits, canonicalize_part_field_order, canonicalize_part_map,
    canonicalize_turn, claude_setting, collect_subagent_ids, context_of, count_before, dedup_turns,
    format_cursor, hide_off_branch, is_valid_session_id, merge_tool_call_results, merged_ranges,
    metadata_head_text, normalize_turn_from_claude, normalize_turn_from_grok, normalize_turns,
    omp_reading_options, page_prompts, parse_agy_transcript_text, parse_conversation_metadata,
    parse_cursor, parse_turns, remember_lru, scan_history_boundary, serialize_canonical_part,
    subagents_on_page, to_base36, truncate_tool_output, truncate_utf8_bytes, truncate_utf8_chars,
    unwrap_pastes, validate_session_id, with_served_codex, with_served_codex_with_salt,
    with_told_mode, with_told_mode_with_salt,
};
#[cfg(unix)]
pub use ovis_conv_normalize::{authorized_file, still_authorized};

// Re-export full Layer 2 (`ovis-conv-pagination`) public API.
pub use ovis_conv_pagination::{
    AgyActivity, AgyProjection, AgySegment, AuthorizedIdentity, CONVERSATION_DELTA_COALESCE_MS,
    CONVERSATION_DELTA_MAX_BYTES, ConvPaginationError, ConversationDeltaCoalescer,
    ConversationDeltaEvent, ConversationDeltaHub, ConversationDeltaMessage, DeltaKind,
    IMAGE_SEARCH_WINDOW, ListenerId, LiveTurnCacheUsage, PageBeforeOptions, PageSlice,
    PaginateTurnsOptions, PaginatedTurnsWindow, PaneBinding, PaneReads, PiPageCacheUsage,
    StreamSegment, TranscriptState, TranscriptStream, TurnWindowRequest, agy_transcript_page,
    build_agy_projection, build_transcript_stream, bytes_before, compute_turn_deltas,
    forget_pane_transcript_state, forget_transcript_state, format_stream_cursor, global_state,
    live_turn_cache_usage, page_before, paginate_turns, paginate_turns_window, parse_stream_cursor,
    pi_page_cache_usage, read_stream, read_stream_into, stream_turn_starts, transcript_page,
    turn_blobs,
};
