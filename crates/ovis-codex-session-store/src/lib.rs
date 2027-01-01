#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Layer 2 Codex session store abstraction, screen/transcript matching, footer parsing,
//! turn correlation, and deterministic session binding state.
//!
//! Port of `ovis/server/codex.ts` Part 2 (lines 1036–2906 & binding/store helpers).

pub mod binding;
pub mod error;
pub mod markdown;
pub mod matching;
pub mod store;

pub use binding::{
    BoundRollout, FreshSessionProcess, PeerFirstExchange, PeerScreenObservation,
    SessionBindingState, codex_fresh_session, peers_first_exchanges,
};
pub use error::{CodexSessionStoreError, Result};
pub use markdown::{
    InlineNode, ListItem, MarkdownBlock, codex_shown_text, parse_markdown, shown_text,
};
pub use matching::{
    Candidate, CodexExchange, FirstExchangeCandidate, FootedAnswer, Said, ScreenFooter, ScreenPart,
    ShortCandidate, alnum, as_codex_title, bare_letters, binding_screen, codex_screen_parts,
    collapsed, completed_answer_matches, completed_rows_match, displayed_first_exchange,
    footed_answer, footed_answer_matches, footed_short_transcript, footed_tail_transcript,
    footed_view, idle_turn_footer, marked_display, match_codex_first_exchange,
    match_codex_transcript, match_short_codex_answers, may_show_words, normalize_display,
    prompt_key, resumed_thread, said_text, shown_answers, shown_screen, tail_said, titled_thread,
    without_fences,
};
pub use store::{
    CodexStoreSchema, CodexThreadRecord, CodexThreadStore, MemoryCodexThreadStore,
    StoreSnapshotGuard, is_interactive_source, reported_rollout, thread_created_earliest_ms,
    thread_created_latest_ms, title_text_shows_id, titled_candidate,
};
