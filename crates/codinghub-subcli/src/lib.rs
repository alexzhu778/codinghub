//! CodingHub subcli job runner crate (Stage 185 M3b, waves 1-2).
//!
//! Wave-1 surface (pure/gate/worktree APIs):
//! - [`error`]: `SubcliError` with legacy exit-code alignment and
//!   erratum-9 codes (`SUBCLI_FORBIDDEN`/2, `FORBIDDEN_VERIFIER_SUBCLI`/4).
//! - [`redact`]: secret redaction + strict merge-gate scanning ported
//!   from `scripts/redact-secrets.mjs`.
//! - [`policy`]: single-source `config/subcli-policy.toml` loading and
//!   seat x role x adapter resolution (same file the JS reads).
//! - [`taskfile`]: strict YAML-frontmatter task parsing.
//! - [`card`]: `result.md` / `card.md` generation (redacted).
//! - [`jobs`]: job meta store, roster parsing, unified entry gates
//!   (nested/verifier/kickoff/concurrency), `status` and worktree
//!   inspection with legacy-exact shapes.
//! - [`worktree`]: git worktree create/commit/merge/rollback/discard/GC
//!   with the four fail-closed red lines.
//! - [`adapters`]: argv/env construction and event parsing for
//!   opencode/pi/omp/claude/codex/agy.
//! - [`cli_spec`]: subcommand table (spawn/run/resume/status/cancel/
//!   merge/rollback/discard/gc/attach/reap/kickoff/adopt/worktree/_pane)
//!   and argument parsing, including the `--repo` fix.
//!
//! Wave-2 surface (terminal backends + runner + RPC facade):
//! - [`backends`]: `tmux`/`herdr` pane backends behind one trait
//!   (isolated `tmux -L <socket>` servers for tests, injectable
//!   `hc` binary for herdr).
//! - [`runner`]: the `_pane` execution loop (child streaming,
//!   timeout/stall, verify suite, worktree auto-commit, outputs)
//!   plus cancel/reap settlement.
//! - [`rpc`]: [`rpc::SubcliService`] covering all 15 frozen
//!   `subcli.*` methods with unified entry gates and legacy text
//!   formatting. In production `codinghub-core subcli-pane` is the
//!   `_pane` entry launched inside panes.

pub mod adapters;
pub mod backends;
pub mod card;
pub mod cli_spec;
pub mod error;
pub mod jobs;
pub mod policy;
pub mod redact;
pub mod rpc;
pub mod runner;
pub mod taskfile;
pub mod worktree;

pub use cli_spec::{SUBCOMMANDS, SubcommandSpec};
pub use error::{SubcliError, SubcliResult};
pub use jobs::handle_status;
pub use jobs::inspect_subcli_worktrees;
pub use jobs::VerifiedCaller;
pub use runner::MailNotifier;
pub use rpc::{SubcliRunResult, SubcliService, SubcliServiceConfig, SubcliSpawnResult};

/// Re-exported core protocol version from `codinghub-rpc-types`.
pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;

/// Returns this crate's name.
pub fn crate_name() -> &'static str {
    "codinghub-subcli"
}
