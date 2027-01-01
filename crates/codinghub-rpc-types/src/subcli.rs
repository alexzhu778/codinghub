//! Subcli job records and DTOs, modelled on the real
//! `work/subcli/jobs/<job>/meta.json` store (311 files scanned for
//! Stage 185) and `scripts/subcli.mjs` / `scripts/subcli/worktree.mjs` /
//! `initializer/src/subcli-status.mjs`.
//!
//! [`SubcliJobMeta`] covers every field observed across the real store;
//! fields that are absent or explicit `null` in some jobs use
//! `double_option`, and anything unforeseen lands in `extra`.

use crate::common::{ExtraFields, ScalarValue, double_option};
use crate::extensible_string_enum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

extensible_string_enum! {
    /// Subcli job roles (`scripts/subcli.mjs` `--role read|write`). Unknown
    /// roles are preserved as `Other`.
    pub enum SubcliRole {
        Read => "read",
        Write => "write"
    }
}

/// Merge checkpoint recorded in job meta (`checkpoint` object observed in
/// 19 real meta files: `{baseHead, branch, createdAt, mergedSha, subject}`;
/// `subcli.mjs:1422,1470`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliCheckpoint {
    /// Base commit the checkpoint branch was cut from.
    pub base_head: String,
    /// Checkpoint branch name.
    pub branch: String,
    /// Checkpoint creation timestamp (ISO string).
    pub created_at: String,
    /// Merged commit sha, when merged.
    pub merged_sha: String,
    /// Checkpoint commit subject line.
    pub subject: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Herdr labels attached to a subcli job pane (`herdrLabels` object in real
/// meta files: `{job, kind, project}`; `scripts/subcli.mjs` herdr spawn).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliHerdrLabels {
    /// Job id label value.
    pub job: String,
    /// Label kind (`subcli`).
    pub kind: String,
    /// Project basename.
    pub project: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Token/cost usage counters in job meta (`usage` object, present in all
/// 311 real meta files; counts are integers, `cost` may be int or float
/// depending on the engine report, hence `ScalarValue`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliUsage {
    /// Input tokens.
    pub input: i64,
    /// Output tokens.
    pub output: i64,
    /// Cache-read tokens.
    pub cache_read: i64,
    /// Cache-write tokens.
    pub cache_write: i64,
    /// Reasoning tokens.
    pub reasoning: i64,
    /// Total tokens.
    pub total_tokens: i64,
    /// Reported cost (integer or floating point, preserved as-is).
    #[serde(default)]
    pub cost: ScalarValue,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One verification command outcome in `verifyResults`
/// (`{cmd, durationMs, exitCode, timedOut}`; `scripts/subcli.mjs` runner).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliVerifyResult {
    /// Verification command string.
    pub cmd: String,
    /// Duration in ms.
    pub duration_ms: i64,
    /// Process exit code.
    pub exit_code: i64,
    /// Whether the command timed out.
    pub timed_out: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One parent-adoption record appended by `adopt`
/// (`scripts/subcli.mjs:1977-1980`: `{from, to, by, at}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliAdoption {
    /// Previous parent name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub from: Option<Option<String>>,
    /// New parent name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub to: Option<Option<String>>,
    /// Caller who performed the adoption.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub by: Option<Option<String>>,
    /// Adoption timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub at: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// A subcli job's `work/subcli/jobs/<job>/meta.json` record
/// (`scripts/subcli.mjs` meta initialization and lifecycle writes; field
/// inventory from all 311 real meta files).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliJobMeta {
    /// Job id.
    pub job: String,
    /// Subcli seat/config name.
    pub subcli: String,
    /// Parent seat name.
    pub parent_name: String,
    /// Parent herdr terminal.
    pub parent_term: String,
    /// Parent native session id.
    pub parent_native_id: String,
    /// Terminal backend (`herdr` observed; older tmux jobs may omit it).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub backend: Option<Option<String>>,
    /// Backend resolution reason.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub backend_reason: Option<Option<String>>,
    /// Parent roster position.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_position: Option<Option<String>>,
    /// Requested network policy (opaque, normally explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub network: Option<Option<Value>>,
    /// Resolved effective network policy.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub effective_network: Option<Option<bool>>,
    /// CLI/engine id.
    pub cli: String,
    /// Model id.
    pub model: String,
    /// Thinking effort.
    pub effort: String,
    /// Job role (`read`/`write`, unknown values preserved).
    #[serde(default)]
    pub role: SubcliRole,
    /// Task title.
    pub title: String,
    /// Whether the repo is a Rust workspace.
    #[serde(default)]
    pub rust: bool,
    /// Rust-detection reason (explicit `null` when determined silently).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rust_reason: Option<Option<String>>,
    /// Working directory (worktree dir for write jobs).
    pub cwd: String,
    /// Repo path relative to the project root.
    pub repo: String,
    /// Worktree directory (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree: Option<Option<String>>,
    /// Job branch (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<Option<String>>,
    /// Base commit sha (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_sha: Option<Option<String>>,
    /// Base branch (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_branch: Option<Option<String>>,
    /// Paths seeded into the worktree.
    #[serde(default)]
    pub seeded_paths: Vec<String>,
    /// Whether the base worktree was dirty at spawn.
    #[serde(default)]
    pub dirty_base: bool,
    /// Allocated worktree dev port (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_port: Option<Option<i64>>,
    /// Worktree setup hook (opaque, normally explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_setup: Option<Option<Value>>,
    /// Worktree teardown hook (opaque, normally explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_teardown: Option<Option<Value>>,
    /// Job status (`pending`/`running`/`done`/`merged`/future values kept
    /// verbatim as a plain string).
    pub status: String,
    /// Failure/blocking reason (explicit `null` while healthy).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<Option<String>>,
    /// Attempts used.
    pub attempts: i64,
    /// Max attempts allowed.
    pub max_attempts: i64,
    /// Timeout budget (minutes; explicit `null` on native copy jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_minutes: Option<Option<i64>>,
    /// Stall detection window (minutes; explicit `null` on native
    /// copy jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stall_minutes: Option<Option<i64>>,
    /// Verification commands configured for this job (explicit
    /// `null` on native copy jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub verify: Option<Option<Vec<String>>>,
    /// Allowed file scope for write jobs.
    #[serde(default)]
    pub files: Vec<String>,
    /// Runner native session id (explicit `null` before spawn).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub session_id: Option<Option<String>>,
    /// Runner pid (explicit `null` when not running).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub runner_pid: Option<Option<i64>>,
    /// Child (agent) pid (explicit `null` when not running).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub child_pid: Option<Option<i64>>,
    /// tmux socket (legacy backend; explicit `null` on herdr).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tmux_socket: Option<Option<String>>,
    /// tmux session (legacy backend).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tmux_session: Option<Option<String>>,
    /// tmux window (legacy backend).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tmux_window: Option<Option<String>>,
    /// tmux pane id (legacy backend).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tmux_pane_id: Option<Option<String>>,
    /// tmux target (legacy backend).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tmux_target: Option<Option<String>>,
    /// Herdr pane address.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub herdr_address: Option<Option<String>>,
    /// Herdr pane name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub herdr_name: Option<Option<String>>,
    /// Herdr parent terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub herdr_parent: Option<Option<String>>,
    /// Herdr labels applied at spawn.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub herdr_labels: Option<Option<SubcliHerdrLabels>>,
    /// Creation timestamp (ISO string).
    pub created_at: String,
    /// Start timestamp (ISO string; explicit `null` before start).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub started_at: Option<Option<String>>,
    /// End timestamp (ISO string; explicit `null` while active).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub ended_at: Option<Option<String>>,
    /// Completion notification channel (`mail`/`none`/`waiter`).
    pub notify: String,
    /// Completion mail id (explicit `null` until notified).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mail_id: Option<Option<String>>,
    /// Token/cost usage counters.
    #[serde(default)]
    pub usage: SubcliUsage,
    /// Verification outcomes.
    #[serde(default)]
    pub verify_results: Vec<SubcliVerifyResult>,
    /// Out-of-scope files touched.
    #[serde(default)]
    pub out_of_scope_files: Vec<String>,
    /// Changed files reported by the worker.
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Diff stat summary text.
    pub diff_stat: String,
    /// Last error message (explicit `null` when healthy).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_message: Option<Option<String>>,
    /// Pending resume message (explicit `null` when none).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_message: Option<Option<String>>,
    /// Merge checkpoint (only present on merged write jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub checkpoint: Option<Option<SubcliCheckpoint>>,
    /// Merge timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub merged_at: Option<Option<String>>,
    /// Merged commit sha.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub merged_sha: Option<Option<String>>,
    /// Discarded timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub discarded_at: Option<Option<String>>,
    /// Cancelled timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub cancelled_at: Option<Option<String>>,
    /// Last resume timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resumed_at: Option<Option<String>>,
    /// Review-resume count.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub review_resumes: Option<Option<i64>>,
    /// Parent adoption trail (present only after an `adopt`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub adoptions: Option<Option<Vec<SubcliAdoption>>>,
    /// Rollback commit sha (present after a rollback).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rollback_sha: Option<Option<String>>,
    /// Rollback timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rolled_back_at: Option<Option<String>>,
    /// Rollback actor.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rolled_back_by: Option<Option<String>>,
    /// Rollback revert diff stat.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rollback_diff_stat: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Job meta enriched with live liveness probes (`scripts/subcli.mjs`
/// `handleStatus` enrich step: the stored meta flattened together with
/// `tmuxPaneMatched`/`tmuxPaneAlive`/`runnerAlive`/`paneAlive`/
/// `windowAlive`/`orphaned`/`displayStatus`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliEnrichedJobMeta {
    /// Stored job meta (flattened).
    #[serde(flatten)]
    pub meta: SubcliJobMeta,
    /// Whether the tmux pane locator matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_pane_matched: Option<bool>,
    /// Whether the tmux pane is alive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_pane_alive: Option<bool>,
    /// Whether the runner pid is alive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_alive: Option<bool>,
    /// Whether the backend pane is alive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_alive: Option<bool>,
    /// Whether the pane window is alive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_alive: Option<bool>,
    /// Whether the job is running without any live process/pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphaned: Option<bool>,
    /// Display status text (may differ from stored `status` for text output).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_status: Option<Option<String>>,
}

/// One kickoff-registered member (`work/runtime/subcli-kickoff.json`
/// members values; `scripts/subcli.mjs` `handleKickoff`:
/// `{at, by, id}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliKickoffMember {
    /// Kickoff registration timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub at: Option<Option<String>>,
    /// Registering caller (leader or host human).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub by: Option<Option<String>>,
    /// Coordination id of the kickoff letter (explicit `null` when absent).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `work/runtime/subcli-kickoff.json` leader kickoff record
/// (`{stage, members}`; `scripts/subcli.mjs` `readKickoffRecord`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliKickoffFile {
    /// Active stage directory name the kickoff applies to.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stage: Option<Option<String>>,
    /// Registered supervisors keyed by member name.
    #[serde(default)]
    pub members: indexmap::IndexMap<String, SubcliKickoffMember>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.spawn` / `subcli.run` params (task-file CLI surface of
/// `scripts/subcli.mjs`: `--task`, `--subcli`, `--role`, `--parent`,
/// `--allow-dirty-base`, `--wait`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliTaskParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Inline task file text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub task: Option<Option<String>>,
    /// Task file path.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub file: Option<Option<String>>,
    /// Task file path alias.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_file: Option<Option<String>>,
    /// Target subcli config name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subcli: Option<String>,
    /// Job role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<SubcliRole>,
    /// Parent seat override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Task title.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<Option<String>>,
    /// Inline task message.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<Option<String>>,
    /// Allow spawning from a dirty base worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_dirty_base: Option<bool>,
    /// Wait-for-completion knob (seconds; opaque passthrough).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait: Option<Value>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.status` params (`scripts/subcli.mjs` `handleStatus`:
/// optional job + `--all`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliStatusParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Single job id to inspect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// List all jobs instead of managed ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.status` result: single-job shape `{job, cargoTargetBytes}` and
/// list shape `{jobs, cargoTargetBytes}` (`scripts/subcli.mjs`
/// `handleStatus` JSON output).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliStatusResult {
    /// Single enriched job (single-job shape).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<SubcliEnrichedJobMeta>,
    /// Enriched jobs (list shape).
    #[serde(default)]
    pub jobs: Vec<SubcliEnrichedJobMeta>,
    /// Shared cargo-target directory size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cargo_target_bytes: Option<i64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.rollback` params (`scripts/subcli.mjs` `handleRollback`:
/// `--dry-run`, `--message`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliRollbackParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to roll back (must be `merged`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub job: Option<Option<String>>,
    /// Preview the revert without applying it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
    /// Rollback commit message.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.rollback` result (`scripts/subcli.mjs` rollback JSON:
/// `{ok, job, mergedSha, rollbackSha, cleanRevert, files, diffStat}` plus
/// the post-write `status`/`rolledBackAt`/`rolledBackBy`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliRollbackResult {
    /// Whether the rollback succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Job id rolled back.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub job: Option<Option<String>>,
    /// Commit that was reverted.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub merged_sha: Option<Option<String>>,
    /// New revert commit sha (absent on dry-run).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rollback_sha: Option<Option<String>>,
    /// Whether the revert applied cleanly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean_revert: Option<bool>,
    /// Files touched by the revert.
    #[serde(default)]
    pub files: Vec<String>,
    /// Revert diff stat summary.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff_stat: Option<Option<String>>,
    /// Job status after the rollback (`rolled_back`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<Option<String>>,
    /// Rollback timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rolled_back_at: Option<Option<String>>,
    /// Rollback actor.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rolled_back_by: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.resume` params (`scripts/subcli.mjs`:
/// `resume <job> (--message <text> | --message-file <f>)`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliResumeParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to resume.
    pub job: String,
    /// Inline resume message text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Path to a resume message file (`--message-file`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_file: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.resume` result (`scripts/subcli.mjs` `handleResume`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliResumeResult {
    /// Whether the resume succeeded.
    pub ok: bool,
    /// Resumed job id.
    pub job: String,
    /// Job status after resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Resume timestamp (ISO string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_at: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.cancel` params (`scripts/subcli.mjs`: `cancel <job>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliCancelParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to cancel.
    pub job: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.cancel` result (`scripts/subcli.mjs` `handleCancel`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliCancelResult {
    /// Whether the cancellation succeeded.
    pub ok: bool,
    /// Cancelled job id.
    pub job: String,
    /// Job status after cancel (`cancelled`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Cancellation timestamp (ISO string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled_at: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.merge` params (`scripts/subcli.mjs`:
/// `merge <job> [--message <m>] [--force]`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliMergeParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to merge.
    pub job: String,
    /// Optional squash commit message (`--message`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Force merge past soft checks (`--force`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.merge` result (`scripts/subcli.mjs` `handleMerge`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliMergeResult {
    /// Whether the merge succeeded.
    pub ok: bool,
    /// Merged job id.
    pub job: String,
    /// Resulting merged commit sha.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub merged_sha: Option<Option<String>>,
    /// Merge timestamp (ISO string).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub merged_at: Option<Option<String>>,
    /// Recorded rollback checkpoint, when created.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub checkpoint: Option<Option<SubcliCheckpoint>>,
    /// Job status after merge (`merged`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.discard` params (`scripts/subcli.mjs`: `discard <job>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliDiscardParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to discard.
    pub job: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.discard` result (`scripts/subcli.mjs` `handleDiscard`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliDiscardResult {
    /// Whether the discard succeeded.
    pub ok: bool,
    /// Discarded job id.
    pub job: String,
    /// Job status after discard (`discarded`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Discard timestamp (ISO string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discarded_at: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.reap` params (`scripts/subcli.mjs`: `reap [--json]`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliReapParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One reaped orphan job entry (`scripts/subcli/runner.mjs:1154-1259`:
/// `{job, subcli, parentName, reason, notify, mailId}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliReapedItem {
    /// Reaped job id.
    pub job: String,
    /// Subcli config name.
    pub subcli: String,
    /// Parent seat name.
    pub parent_name: String,
    /// Reap reason.
    pub reason: String,
    /// Notification mode.
    pub notify: String,
    /// Completion mail id (explicit `null` when not sent).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mail_id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.reap` result (`scripts/subcli/runner.mjs:1154-1259`: `{reaped}`)
/// and GC summary compatibility fields (`scripts/subcli.mjs` `handleGc`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliReapResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Orphan jobs reaped during this pass (`scripts/subcli/runner.mjs:1154-1259`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reaped: Vec<SubcliReapedItem>,
    /// Deleted job ids (opaque entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_jobs: Vec<Value>,
    /// Protected (undeletable) job entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_jobs: Vec<Value>,
    /// Fresh jobs skipped by the age cutoff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_fresh_jobs: Vec<Value>,
    /// Pruned orphan worktrees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_worktrees: Vec<Value>,
    /// Per-item errors (opaque entries).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<Value>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.kickoff` params (`scripts/subcli.mjs`:
/// `kickoff --stage <NNN> --to <name> [--id C###]`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliKickoffParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Stage number or directory slug (`--stage`).
    pub stage: String,
    /// Target supervisor name (`--to`).
    pub to: String,
    /// Optional coordination id (`--id C###`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.kickoff` result (`scripts/subcli.mjs` `handleKickoff`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliKickoffResult {
    /// Whether kickoff registration succeeded.
    pub ok: bool,
    /// Active stage directory name recorded.
    pub stage: String,
    /// Supervisor name granted kickoff.
    pub to: String,
    /// Optional coordination id recorded.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<Option<String>>,
    /// Registration timestamp (ISO string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.adopt` params (`scripts/subcli.mjs:1920-1987`:
/// `adopt <job> --to <name>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliAdoptParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Job id to transfer.
    pub job: String,
    /// New parent seat name (`--to`).
    pub to: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.adopt` result (`scripts/subcli.mjs:1920-1987`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliAdoptResult {
    /// Whether adoption succeeded.
    pub ok: bool,
    /// Adopted job id.
    pub job: String,
    /// Previous parent seat name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// New parent seat name.
    pub to: String,
    /// Caller who performed the adoption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Adoption timestamp (ISO string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Output message line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.worktree` params (`scripts/subcli.mjs:18,1743-1912` & `C1400` #4:
/// `worktree --title <title> [--repo <rel>] [--allow-dirty-base]`).
/// Distinct from `subcli.worktrees` (which lists worktrees).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreeCreateParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Worktree copy title (`--title`).
    pub title: String,
    /// Optional repo path relative to project root (`--repo`, enabled per `C1400` #4).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<Option<String>>,
    /// Allow creating the copy from a dirty base worktree (`--allow-dirty-base`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_dirty_base: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.worktree` result (`scripts/subcli.mjs:1743-1912` `--json`:
/// `{job, worktree, branch, baseSha, baseBranch, worktreePort}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreeCreateResult {
    /// Created copy job id.
    pub job: String,
    /// Created worktree directory path.
    pub worktree: String,
    /// Created branch name.
    pub branch: String,
    /// Base commit sha.
    pub base_sha: String,
    /// Base branch name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_branch: Option<Option<String>>,
    /// Allocated dev port (explicit `null` when none).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_port: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.attachInfo` params (read-only; returns attach coordinates so the
/// local CLI performs the TTY attach itself; `scripts/subcli.mjs:1636-1665`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliAttachInfoParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Target job id.
    pub job: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.attachInfo` result (read-only; `scripts/subcli.mjs:1636-1665`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliAttachInfoResult {
    /// Job id.
    pub job: String,
    /// Backend kind (`"worktree"`, `"herdr"`, or `"tmux"`).
    pub backend: String,
    /// Worktree directory path (for native copy jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Herdr terminal address or name (for herdr jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub herdr_target: Option<String>,
    /// tmux socket name (for tmux jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_socket: Option<String>,
    /// tmux session name (for tmux jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_session: Option<String>,
    /// tmux window name/index (for tmux jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_window: Option<String>,
    /// tmux pane id (for tmux jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux_pane_id: Option<String>,
    /// Human-readable command or guidance text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.worktrees` params (portal `dir` query carrier;
/// `initializer/src/server.mjs` `/api/subcli/worktrees`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreeParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One job row in the worktree inspection snapshot
/// (`initializer/src/subcli-status.mjs` `inspectSubcliWorktrees` items).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreeItem {
    /// Job id.
    pub job: String,
    /// Task title.
    pub title: String,
    /// Job role.
    pub role: String,
    /// Subcli config name.
    pub subcli: String,
    /// Parent seat name.
    pub parent_name: String,
    /// Job status.
    pub status: String,
    /// Job reason.
    pub reason: String,
    /// Job branch.
    pub branch: String,
    /// Worktree dev port (explicit `null` for read jobs).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_port: Option<Option<i64>>,
    /// Whether the worktree directory exists.
    #[serde(default)]
    pub worktree_exists: bool,
    /// Worktree directory size in bytes.
    #[serde(default)]
    pub worktree_bytes: i64,
    /// Changed files reported by the worker.
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Diff stat text (live-probed when missing).
    pub diff_stat: String,
    /// Creation timestamp.
    pub created_at: String,
    /// End timestamp.
    pub ended_at: String,
    /// Whether GC must protect this job.
    #[serde(default)]
    pub protected: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One orphan worktree directory without a job meta
/// (`initializer/src/subcli-status.mjs` `orphanWorktrees` entries).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliOrphanWorktree {
    /// Worktree directory name.
    pub name: String,
    /// Worktree directory path.
    pub path: String,
    /// Directory size in bytes.
    #[serde(default)]
    pub bytes: i64,
    /// Directory mtime (ISO string).
    pub mtime: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Summary counters of the worktree inspection snapshot
/// (`initializer/src/subcli-status.mjs` `summary`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreesSummary {
    /// Total jobs scanned.
    #[serde(default)]
    pub total_jobs: i64,
    /// Running jobs.
    #[serde(default)]
    pub running_count: i64,
    /// Jobs with an existing worktree.
    #[serde(default)]
    pub active_worktree_count: i64,
    /// Orphan worktree count.
    #[serde(default)]
    pub orphan_worktree_count: i64,
    /// GC-protected jobs.
    #[serde(default)]
    pub protected_count: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Storage accounting of the worktree inspection snapshot
/// (`initializer/src/subcli-status.mjs` `storage`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreesStorage {
    /// Total worktree bytes.
    #[serde(default)]
    pub worktrees_bytes: i64,
    /// Shared cargo-target bytes.
    #[serde(default)]
    pub cargo_target_bytes: i64,
    /// Combined bytes.
    #[serde(default)]
    pub total_bytes: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Worktree inspection snapshot (`GET /api/subcli/worktrees` body and the
/// `subcli.worktrees` RPC result; `initializer/src/subcli-status.mjs`
/// `inspectSubcliWorktrees`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliWorktreesHttpResult {
    /// Always `true` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Inspected project root.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_root: Option<Option<String>>,
    /// Job rows.
    #[serde(default)]
    pub jobs: Vec<SubcliWorktreeItem>,
    /// Orphan worktrees.
    #[serde(default)]
    pub orphan_worktrees: Vec<SubcliOrphanWorktree>,
    /// Summary counters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<SubcliWorktreesSummary>,
    /// Storage accounting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<SubcliWorktreesStorage>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.worktrees` RPC result; identical wire shape to
/// [`SubcliWorktreesHttpResult`] (`initializer/src/subcli-status.mjs`).
pub type SubcliWorktreeResult = SubcliWorktreesHttpResult;

/// `subcli.gc` params (`POST /api/subcli/gc` body: `{dir, days}` plus the
/// CLI `--force`; `initializer/src/server.mjs`, `scripts/subcli.mjs`
/// `handleGc`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliGcParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Project directory carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Age cutoff in days for finished jobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<i64>,
    /// Force-delete even protected jobs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `subcli.gc` result (`POST /api/subcli/gc` body:
/// `{ok, exitCode, stdout, stderr, days, snapshot}`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliGcResult {
    /// Whether the GC child process succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// GC child exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Captured stdout.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stdout: Option<Option<String>>,
    /// Captured stderr.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub stderr: Option<Option<String>>,
    /// Age cutoff used (days).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<i64>,
    /// Post-GC worktree inspection snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SubcliWorktreesHttpResult>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `GET /api/subcli/omp-models` result (`{ok, models, source}` plus the
/// degraded `{error}` variant; `initializer/src/server.mjs`
/// `collectOmpSubcliModels`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubcliOmpModelsResult {
    /// Always `true` (degradation is reported via `error`, never HTTP 500).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Normalized omp model entries (opaque passthrough).
    #[serde(default)]
    pub models: Vec<Value>,
    /// Model source label (`omp-cli`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub source: Option<Option<String>>,
    /// Degradation error text when the omp CLI was unavailable.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

#[cfg(test)]
mod tests {
    use super::SubcliJobMeta;

    /// C1410 #5: legacy native-copy metas carry explicit `null` for
    /// `timeoutMinutes`/`stallMinutes`/`verify`; they must
    /// deserialize losslessly and serialize back to `null` (not be
    /// dropped or turned into `0`/`[]`).
    #[test]
    fn native_copy_null_fields_round_trip() {
        let text = r#"{"job":"nativeX-20261224-120000-ab12","timeoutMinutes":null,"stallMinutes":null,"verify":null}"#;
        let meta: SubcliJobMeta = serde_json::from_str(text).expect("null fields parse");
        assert_eq!(meta.timeout_minutes, Some(None));
        assert_eq!(meta.stall_minutes, Some(None));
        assert_eq!(meta.verify, Some(None));
        let out = serde_json::to_value(&meta).expect("serialize");
        assert_eq!(out["timeoutMinutes"], serde_json::Value::Null);
        assert_eq!(out["stallMinutes"], serde_json::Value::Null);
        assert_eq!(out["verify"], serde_json::Value::Null);

        // Present values still round-trip as values.
        let text2 = r#"{"job":"nativeX-20261224-120000-ab12","timeoutMinutes":45,"stallMinutes":7,"verify":["cargo test"]}"#;
        let meta2: SubcliJobMeta = serde_json::from_str(text2).expect("value fields parse");
        assert_eq!(meta2.timeout_minutes, Some(Some(45)));
        assert_eq!(meta2.stall_minutes, Some(Some(7)));
        assert_eq!(
            meta2.verify,
            Some(Some(vec!["cargo test".to_string()]))
        );
        let out2 = serde_json::to_value(&meta2).expect("serialize values");
        assert_eq!(out2["timeoutMinutes"], serde_json::json!(45));
        assert_eq!(out2["verify"], serde_json::json!(["cargo test"]));

        // Absent keys stay absent (outer None).
        let meta3: SubcliJobMeta =
            serde_json::from_str(r#"{"job":"nativeX-20261224-120000-ab12"}"#)
                .expect("absent fields parse");
        assert_eq!(meta3.timeout_minutes, None);
        assert_eq!(meta3.stall_minutes, None);
        assert_eq!(meta3.verify, None);
    }
}
