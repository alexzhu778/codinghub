#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod identity;
pub mod protocol;
pub mod queue;
pub mod submit_outcome;
pub mod time;

pub use identity::{same_pending_identity, same_process_birth, PendingIdentity, PiSession};
pub use protocol::{
    AgentStatus, Fault, FirstMessageAsk, HeldCopyReply, PendingMessage, PendingState,
    PendingWaiting, RemovalOutcome, Removed, TurnReceipt,
};
pub use queue::{
    PendingInputError, PendingInputs, PendingRecord, ResendHandle, ResendStart, TurnWait,
    UncertainMode, MAX_PENDING_PER_OWNER, MAX_PENDING_PER_PANE, PENDING_START_TIMEOUT_MS,
};
pub use submit_outcome::submit_not_typed;
