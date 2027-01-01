#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! 1:1 Rust port of Ovis `server/claude-store.ts` (`v0.5.16`).
//!
//! Provides Claude Code local session directory indexing, path safety and ownership verification,
//! injectable process/environment/clock abstractions, `claude attach` and `--resume` CLI parsers,
//! transcript continuation / `/branch` / background-job resolution, and restored-paste verification.
//!
//! # Example
//!
//! ```
//! use ovis_claude_store::{
//!     claude_attach_args, claude_project_dir, claude_resume_argv, ClaudeStore, LocalRuntime,
//! };
//!
//! // Encode a working directory into Claude Code's project folder name
//! assert_eq!(claude_project_dir("/home/u/my_project"), "-home-u-my-project");
//!
//! // Parse `claude attach` CLI arguments
//! let argv: Vec<String> = ["claude", "--model", "opus", "attach", "dc5643bd"]
//!     .into_iter()
//!     .map(String::from)
//!     .collect();
//! let attach = claude_attach_args(Some(&argv)).expect("valid attach invocation");
//! assert_eq!(attach.r#ref, "dc5643bd");
//! assert!(attach.behind_options);
//!
//! // Build a `--resume` command preserving safe flags
//! let resume = claude_resume_argv(
//!     &["claude".into(), "--model".into(), "opus".into()],
//!     "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42",
//!     |_| true,
//! )
//! .expect("resumable argv");
//! assert_eq!(
//!     resume,
//!     vec![
//!         "claude",
//!         "--model",
//!         "opus",
//!         "--resume",
//!         "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42"
//!     ]
//! );
//!
//! // Construct a store backed by the local runtime
//! let store = ClaudeStore::new(LocalRuntime::new());
//! store.forget_claude_sessions();
//! ```

pub mod cli;
pub mod error;
pub mod paths;
pub mod runtime;
pub mod store;
pub mod types;

pub use cli::{
    claude_attach_args, claude_resume_argv, config_dir_in_ps_line, descendant_processes,
    is_claude_process, proc_args_environment, proc_start_time, windows_argv,
};
pub use error::ClaudeStoreError;
pub use paths::{
    claude_project_dir, claude_project_dir_name, claude_store_key, claude_temp_bases,
    default_claude_config_dir_with_env, default_claude_temp_roots, directory_key, is_job_id,
    is_job_id_start, is_session_id, without_verbatim_prefix,
};
pub use runtime::{ClaudeStoreRuntime, FileMeta, LocalRuntime, current_process_uid};
pub use store::ClaudeStore;
pub use types::{
    AttachSession, ClaudeAttach, ClaudeLaunchEnv, ClaudeSource, ClaudeStoreInfo, FileId,
    HintedSource, HintedSourceOptions, JobProcess, LaunchedProcess, PaneProcess, PathFlavor,
    ProcessCandidate, ProcessRecord, ProcessRow, RecordKind, SourceRead, UnreadablePolicy,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctests {}
