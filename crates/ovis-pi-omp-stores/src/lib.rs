#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod common;
pub mod error;
pub mod omp;
pub mod omp_process;
pub mod pi;
pub mod pi_ask_bridge;
pub mod pi_session_label;
pub mod pi_session_metadata;
pub mod pi_subagents;

pub use error::{MetadataBusyReason, Result, StoreError};
