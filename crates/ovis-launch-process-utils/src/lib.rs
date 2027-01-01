#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod agent_launch;
pub mod agent_process;
pub mod agent_version;
pub mod codex_consumed;
pub mod codex_executable;
pub mod codex_unix_peer;
pub mod error;
pub mod foreground_job;
pub mod launched_agents;
pub mod process_env;
pub mod process_owner;
pub mod process_start;
pub mod unix_peer;

pub use error::{LaunchProcessError, RequestFault};
pub use ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine};
