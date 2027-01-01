#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Ovis `v0.5.16` Grok, OpenCode, OMP, Skills, Commands, and ACP readers.
//!
//! This crate is a 1:1 Rust port of 9 read-layer modules from Ovis `v0.5.16`, strictly scoped to
//! the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`,
//! `zcode`).
//!
//! # Minimal Example
//!
//! ```
//! use ovis_grok_omp_acp_readers::commands::builtin_commands;
//! use ovis_grok_omp_acp_readers::omp_status::omp_status_context;
//!
//! let ctx = omp_status_context("⠋ 46s · ◒ deepseek-flash · ◫ 48.1%/1M ⟲ · $105.66")
//!     .expect("status bar should parse");
//! assert_eq!(ctx.used, 481_000);
//! assert_eq!(ctx.window, 1_000_000);
//!
//! let grok_cmds = builtin_commands("grok", Some("1.0.62")).expect("grok is supported");
//! assert!(grok_cmds.iter().any(|c| c.name == "model"));
//! assert!(builtin_commands("hermes", None).is_err());
//! ```

pub mod acp;
pub mod commands;
pub mod core;
pub mod error;
pub mod grok;
pub mod js_blank;
pub mod json_order;
pub mod omp_status;
pub mod opencode_skill_attach;
pub mod protocol;
pub mod skills;

pub use error::ReaderError;
pub use protocol::SupportedEngine;
