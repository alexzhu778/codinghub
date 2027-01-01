#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod files;
pub mod repo_log;
pub mod session_plan;
pub mod session_plan_reader;
pub mod shell_agent;
pub(crate) mod unicode_nfc;
