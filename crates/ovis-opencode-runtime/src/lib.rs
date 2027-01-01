#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod service;
pub mod subagents;

pub use error::OpenCodeRuntimeError;
pub use service::*;
pub use subagents::*;
