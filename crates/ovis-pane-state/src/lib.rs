#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod background_wait;
pub mod card_waits;
pub mod input_guard;
pub mod mirror_input;
pub mod own_status;
pub mod start_screen;
pub mod types;

pub use types::{AgentInfo, AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};
