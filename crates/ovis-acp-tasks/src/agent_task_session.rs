//! Port of `server/agent-task-session.ts` with 9-engine pruning.
//!
//! Resolves per-engine background-task session stores for the supported task agents (`pi`, `grok`,
//! `agy`, `kimi`). Unsupported `muse` is pruned.

use std::path::PathBuf;

use ovis_claude_subagents::HerdrPane;

use crate::agent_tasks::{ResolvedAgentTasks, TaskAgent};

/// Match returned when resolving a Grok session file and its owning PID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokSessionMatch {
    pub path: PathBuf,
    pub pid: i64,
}

/// Match returned when resolving an Agy store path, PID, and process start stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyStoreMatch {
    pub path: PathBuf,
    pub pid: i64,
    pub started: String,
}

/// Match returned when resolving a Muse binding (`resolveMuseBinding` in TS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuseBindingMatch {
    pub path: PathBuf,
    pub pid: i64,
    pub started_at: Option<i64>,
}

/// Injectable session resolvers and process-start bounds (zero host process spawning).
pub trait AgentTaskSessionResolver {
    /// Resolves a `pi` pane's session and `pi-subagents` runs directory.
    fn resolve_pi_runs(&self, pane: &HerdrPane) -> Option<ResolvedAgentTasks>;

    /// Resolves a `grok` pane's `updates.jsonl` path and process PID.
    fn resolve_grok_session(&self, pane: &HerdrPane) -> Option<GrokSessionMatch>;

    /// Resolves an `agy` pane's `transcript_full.jsonl` path, process PID, and start stamp.
    fn resolve_agy_store(&self, pane: &HerdrPane) -> Option<AgyStoreMatch>;

    /// Resolves a `kimi` pane's background-task ledger path.
    fn resolve_kimi_tasks(&self, pane: &HerdrPane) -> Option<ResolvedAgentTasks>;

    /// Resolves a `muse` pane's recorded task session binding.
    fn resolve_muse_binding(&self, _pane: &HerdrPane) -> Option<MuseBindingMatch> {
        None
    }

    /// Lower bound on `pid`'s start time in epoch milliseconds (`processStartLowerBound` in TS).
    fn process_start_lower_bound(&self, pid: i64) -> Option<i64>;

    /// Upper bound on `pid`'s start time in epoch milliseconds (`processStartUpperBoundAsync` in TS).
    fn process_start_upper_bound(&self, pid: i64) -> Option<i64>;
}

/// Dispatches task-session resolution for the 4 supported task agents (`pi`, `grok`, `agy`, `kimi`).
///
/// Matches `resolveAgentTasks` in `server/agent-task-session.ts` with `muse` pruned.
#[must_use]
pub fn resolve_agent_tasks(
    pane: &HerdrPane,
    agent: TaskAgent,
    resolver: &dyn AgentTaskSessionResolver,
) -> Option<ResolvedAgentTasks> {
    match agent {
        TaskAgent::Pi => resolver.resolve_pi_runs(pane),
        TaskAgent::Grok => {
            // A restart on the same session keeps the turn; the new lower bound drops older jobs.
            let session = resolver.resolve_grok_session(pane)?;
            Some(ResolvedAgentTasks {
                path: session.path,
                started: resolver.process_start_lower_bound(session.pid),
                owner: None,
                runs: None,
            })
        }
        TaskAgent::Agy => {
            let store = resolver.resolve_agy_store(pane)?;
            Some(ResolvedAgentTasks {
                path: store.path,
                started: resolver.process_start_upper_bound(store.pid),
                owner: Some(format!("{}:{}", store.pid, store.started)),
                runs: None,
            })
        }
        TaskAgent::Kimi => resolver.resolve_kimi_tasks(pane),
        TaskAgent::Muse => {
            let session = resolver.resolve_muse_binding(pane)?;
            Some(ResolvedAgentTasks {
                path: session.path,
                started: session.started_at,
                owner: Some(session.pid.to_string()),
                runs: None,
            })
        }
    }
}
