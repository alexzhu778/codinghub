#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 1 (`ovis-conv-normalize`) of Ovis's conversation aggregator (`server/conversation.ts`).
//!
//! Provides:
//! - Strict 9-engine modeling ([`SupportedEngine`], [`ConversationSource`], [`StreamSource`], [`IncrementalSource`])
//! - Pagination & window constants ([`MAX_PAGE_PROMPTS`], [`DEFAULT_PAGE_PROMPTS`], [`page_prompts`])
//! - Hook metadata overlays ([`ToldMode`], [`ToldSession`], [`with_told_mode`], [`with_served_codex`])
//! - Conversation metadata extraction ([`parse_conversation_metadata`], [`claude_setting`], [`context_of`], [`MetadataFold`])
//! - Unified turn normalization, UTF-8 safe truncation, tool-call merging, deduplication, and canonical JSON ordering
//! - Transcript parser dispatch ([`parse_turns`]), history-boundary scanning ([`scan_history_boundary`]), and file revision tracking ([`RevisionTracker`])

pub mod engine;
pub mod error;
pub mod metadata;
pub mod normalize;
pub mod parse;
pub mod revision;
pub mod told;

pub use engine::{
    ConversationSource, DEFAULT_PAGE_PROMPTS, IncrementalSource, LIVE_TURN_BYTES,
    LIVE_TURN_ENTRIES, LiveTurnBudgetBucket, MAX_PAGE_BYTES, MAX_PAGE_PROMPTS, METADATA_HEAD_BYTES,
    PANE_READS_MAX, PI_PAGE_CACHE_BYTES, PREFIX_BYTES, StreamSource, SupportedEngine,
    is_valid_session_id, page_prompts, validate_session_id,
};
pub use error::ConvNormalizeError;
pub use metadata::{
    CLAUDE_LONG_WINDOW, CLAUDE_STANDARD_WINDOW, ClaudeSetting, MetadataFold, claude_setting,
    context_of, parse_conversation_metadata,
};
pub use normalize::{
    DEFAULT_MAX_PARTS_PER_TURN, DEFAULT_MAX_TEXT_BYTES, DEFAULT_MAX_TOOL_OUTPUT_BYTES,
    NormalizeLimits, TruncatedOutput, apply_part_and_byte_limits, canonicalize_part_field_order,
    canonicalize_part_map, canonicalize_turn, dedup_turns, merge_tool_call_results,
    normalize_turn_from_claude, normalize_turn_from_grok, normalize_turns,
    serialize_canonical_part, truncate_tool_output, truncate_utf8_bytes, truncate_utf8_chars,
};
pub use parse::{
    ClaudeSettingHistory, HistoryBoundaryScan, ParseTurnsOptions, TrackedSetting, agy_user_text,
    collect_subagent_ids, count_before, format_cursor, hide_off_branch, merged_ranges,
    metadata_head_text, omp_reading_options, parse_agy_transcript_text, parse_cursor, parse_turns,
    scan_history_boundary, subagents_on_page,
};
pub use revision::{AuthorizedFile, RevisionStat, RevisionTracker, remember_lru, to_base36};
#[cfg(unix)]
pub use revision::{authorized_file, still_authorized};
pub use told::{
    ToldMode, ToldSession, with_served_codex, with_served_codex_with_salt, with_told_mode,
    with_told_mode_with_salt,
};

// Re-export shared baseline protocol & transcript primitives for Layer 2 & Layer 3 callers.
pub use ovis_approvals_ext::codex_status::ServedThreadSettings;
pub use ovis_claude_transcript::claude_transcript::unwrap_pastes;
pub use ovis_claude_transcript::transcript_records::MAX_TURNS;
pub use ovis_conversation_and_ledgers::conversation_shared::{
    AbandonedBranches, ConversationNotStarted, ConversationPage, ConversationReadPending,
    ConversationUnavailable, FileIdentity, HistoryChanged, RecognizedConversation,
    TRANSCRIPT_WINDOW_BYTES, answer_version, answer_version_with_salt,
};
pub use ovis_conversation_and_ledgers::protocol::{
    ConversationMetadata, ConversationTurn, PaneContext, TurnRole,
};
