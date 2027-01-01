#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 2 (`ovis-conv-pagination`) of Ovis's conversation aggregator (`server/conversation.ts`).
//!
//! Builds directly on Layer 1 (`ovis-conv-normalize`) and `ovis-conversation-delta` to provide:
//! - Pagination window & cursor state machine ([`page_before`], [`paginate_turns_window`],
//!   [`parse_stream_cursor`], [`format_stream_cursor`])
//! - Logical multi-segment transcript streams ([`TranscriptStream`], [`build_transcript_stream`],
//!   [`read_stream`], [`read_stream_into`], [`bytes_before`], [`build_agy_projection`])
//! - Incremental transcript reading, reset state machine, and live-turn / Pi cache budgets
//!   ([`TranscriptState`], [`pi_page_cache_usage`], [`live_turn_cache_usage`],
//!   [`forget_transcript_state`], [`forget_pane_transcript_state`])
//! - Top-level transcript page readers ([`transcript_page`], [`agy_transcript_page`])
//! - Incremental delta computation & coalescing ([`compute_turn_deltas`],
//!   [`ConversationDeltaCoalescer`], [`ConversationDeltaHub`])

pub mod delta;
pub mod error;
pub mod page;
pub mod state;
pub mod stream;
pub mod window;

pub use delta::{
    CONVERSATION_DELTA_COALESCE_MS, CONVERSATION_DELTA_MAX_BYTES, ConversationDeltaCoalescer,
    ConversationDeltaEvent, ConversationDeltaHub, ConversationDeltaMessage, DeltaKind, ListenerId,
    compute_turn_deltas,
};
pub use error::ConvPaginationError;
pub use page::{AuthorizedIdentity, agy_transcript_page, transcript_page};
pub use state::{
    LiveTurnCacheUsage, PaneBinding, PaneReads, PiPageCacheUsage, TranscriptState,
    forget_pane_transcript_state, forget_transcript_state, global_state, live_turn_cache_usage,
    pi_page_cache_usage,
};
pub use stream::{
    AgyActivity, AgyProjection, AgySegment, StreamSegment, TranscriptStream, build_agy_projection,
    build_transcript_stream, bytes_before, read_stream, read_stream_into, turn_blobs,
};
pub use window::{
    IMAGE_SEARCH_WINDOW, PageBeforeOptions, PageSlice, PaginatedTurnsWindow, TurnWindowRequest,
    format_stream_cursor, page_before, paginate_turns_window, parse_stream_cursor,
    stream_turn_starts,
};

// Re-export key Layer 1 & baseline pagination types for Layer 3 (`ovis-conv-dispatcher`).
pub use ovis_conv_normalize::{
    AbandonedBranches, ConversationMetadata, ConversationPage, ConversationSource,
    ConversationTurn, DEFAULT_PAGE_PROMPTS, IncrementalSource, LIVE_TURN_BYTES, LIVE_TURN_ENTRIES,
    LiveTurnBudgetBucket, MAX_PAGE_BYTES, MAX_PAGE_PROMPTS, PI_PAGE_CACHE_BYTES,
    RecognizedConversation, StreamSource, SupportedEngine, TRANSCRIPT_WINDOW_BYTES, TurnRole,
    format_cursor, page_prompts, parse_cursor,
};
pub use ovis_conversation_and_ledgers::conversation_shared::{
    PaginateTurnsOptions, paginate_turns,
};
