#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod conversation_delta;

pub use conversation_delta::{
    ConversationDeltaCoalescer, ConversationDeltaEvent, ConversationDeltaHub,
    ConversationDeltaMessage, DeltaKind, ListenerId, CONVERSATION_DELTA_COALESCE_MS,
    CONVERSATION_DELTA_MAX_BYTES,
};
