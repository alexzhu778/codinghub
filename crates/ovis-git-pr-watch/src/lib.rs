#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod command;
pub mod directories;
pub mod js_blank;
pub mod pull_request;
pub mod repo_diff;
pub mod watch;
