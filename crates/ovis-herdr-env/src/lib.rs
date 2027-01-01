#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! `ovis-herdr-env`: 1:1 Rust port of Ovis `v0.5.16` `herdr-core` environment discovery,
//! remote machine file access, and Git worktree construction.
//!
//! # Minimal Runnable Example
//!
//! ```rust
//! use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner, EnvMap};
//! use ovis_herdr_env::error::CommandError;
//! use ovis_herdr_env::worktrees::{checkout_holding, facts_of, repository_of};
//!
//! struct StubGit;
//! impl CommandRunner for StubGit {
//!     fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
//!         let stdout = if req.args.iter().any(|a| a == "rev-parse") {
//!             "/srv/lab/wt\n/srv/lab/.git\n/srv/lab/.git/worktrees/wt\n"
//!         } else {
//!             "worktree /srv/lab\0HEAD abc\0branch refs/heads/main\0\0worktree /srv/lab/wt\0HEAD def\0branch refs/heads/fix\0\0"
//!         };
//!         Ok(CommandOutput {
//!             code: Some(0),
//!             stdout: stdout.as_bytes().to_vec(),
//!             stderr: Vec::new(),
//!             timed_out: false,
//!             truncated: false,
//!         })
//!     }
//! }
//!
//! let repo = repository_of("/srv/lab/wt/src", &StubGit, &EnvMap::new(), &|p| p.to_owned())
//!     .expect("worktree discovery succeeds");
//! assert_eq!(repo.repo_name, "lab");
//! assert_eq!(checkout_holding(&repo.checkouts, "/srv/lab/wt/src").as_deref(), Some("/srv/lab/wt"));
//! assert!(facts_of(&repo, "/srv/lab/wt").is_linked_worktree);
//! ```

pub mod discovery;
pub mod env_traits;
pub mod error;
pub mod js_blank;
pub mod machine_files;
pub mod worktrees;
