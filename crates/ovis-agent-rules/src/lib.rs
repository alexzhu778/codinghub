#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod posix_path;

pub mod agent_identity;
pub mod agent_name;
pub mod capabilities;
pub mod claude_code_mode;
pub mod codex_steering;
pub mod entries;
pub mod skill_activity;
pub mod tool_output;
