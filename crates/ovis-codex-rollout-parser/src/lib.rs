#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 1 Codex rollout JSONL parser, path/store boundary checks, queued question scanner,
//! paginated history chain resolver, and turn-end detector.
//!
//! Port of `ovis/server/codex.ts` Part 1 (lines 1–1450) and `ovis/shared/patch.ts`.

pub mod error;
pub mod history;
pub mod parser;
pub mod patch;
pub mod paths;
pub mod turn_end;

pub use error::{CodexRolloutError, Result};
pub use history::{
    HistorySegment, QueuedQuestion, chain_complete, codex_history_limits, codex_history_segments,
    codex_history_tail, forget_all_codex_state, forget_codex_state_for, forget_history_chain,
    forget_history_chains, limit_codex_history_for_tests, unanswered_codex_questions,
};
pub use parser::{
    CodexParseState, CodexTranscriptParser, codex_call_failed, codex_output_text,
    create_codex_transcript_parser, parse_codex_transcript, without_memory_citations,
};
pub use patch::{patch_files, patch_text};
pub use paths::{
    PathStyle, StoredCwdCondition, codex_home_in_ps_line, codex_peers_in, codex_rollout_path,
    compressed_rollout, default_codex_home, default_codex_home_with, directory_key,
    interactive_codex_rollout, read_range, rollout_header, rollout_inside_store,
    rollout_inside_store_with_style, rollout_meta_line, rollout_thread, same_directory,
    store_rollout_path, stored_cwd_condition, stored_cwds, without_verbatim_prefix,
};
pub use turn_end::{
    CodexTurnEnd, DEFAULT_TURN_END_TAIL_BYTES, codex_last_turn_end, codex_turn_end,
    last_finished_answer, turn_under_way,
};

// Re-export key baseline types so Layer 2/3 crates can depend cleanly on this crate.
pub use ovis_claude_transcript::stubs::{
    ConversationPart, ConversationTurn, SkillActivity, SkillEvidence, SkillStatus, TextPhase,
    ToolImage, ToolPart, ToolState, TurnRole,
};
pub use ovis_claude_transcript::transcript_records::TranscriptParser;
pub use ovis_conversation_and_ledgers::conversation_shared::{FileIdValue, FileIdentity};
pub use ovis_pane_state::HerdrPane;
