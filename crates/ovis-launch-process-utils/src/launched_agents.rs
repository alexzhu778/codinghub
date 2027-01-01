//! Newly launched agent startup tracking (1:1 port of `server/launched-agents.ts`).
//!
//! Reuses [`ovis_agent_rules::agent_identity::AgentStatus`].

use std::collections::{HashMap, HashSet};

use ovis_agent_rules::agent_identity::AgentStatus;
use serde::{Deserialize, Serialize};

/// Startup grace window during which `working` / `blocked` status does not mark a pane as begun.
pub const STARTUP_MS: u64 = 30_000;

/// Transcript source identifier for agents that do not write a session file until the first turn.
#[must_use]
pub fn transcript_source_for_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "agy" => Some("agy-transcript"),
        "claude" => Some("claude-transcript"),
        "codex" => Some("codex-transcript"),
        "devin" => Some("devin-transcript"),
        "grok" => Some("grok-transcript"),
        "omp" => Some("omp-transcript"),
        "opencode" => Some("opencode-transcript"),
        "pi" => Some("pi-transcript"),
        _ => None,
    }
}

/// Unwritten conversation placeholder returned by [`LaunchedAgents::not_begun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwrittenLaunch {
    pub source: String,
    #[serde(rename = "historyId")]
    pub history_id: String,
}

/// Pane entry inspected by [`LaunchedAgents::started_panes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentEntry {
    pub pane_id: String,
    pub agent: Option<String>,
}

#[derive(Debug, Clone)]
struct Launch {
    source: &'static str,
    serial: u64,
    at: u64,
    rested: bool,
}

/// Tracks panes where this server recently started an agent, handling startup settling and
/// ownership accounting.
#[derive(Debug, Default, Clone)]
pub struct LaunchedAgents {
    panes: HashMap<String, Launch>,
    started: HashMap<String, String>,
    serial: u64,
}

impl LaunchedAgents {
    /// Creates an empty [`LaunchedAgents`] registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `kind` was launched in `pane_id` at `now_ms`.
    pub fn launched(&mut self, pane_id: &str, kind: &str, now_ms: u64) {
        self.started.insert(pane_id.to_string(), kind.to_string());
        let Some(source) = transcript_source_for_kind(kind) else {
            self.panes.remove(pane_id);
            return;
        };
        self.serial = self.serial.saturating_add(1);
        self.panes.insert(
            pane_id.to_string(),
            Launch {
                source,
                serial: self.serial,
                at: now_ms,
                rested: false,
            },
        );
    }

    /// Returns the synthetic unwritten launch record while the pane has not begun its first turn,
    /// or `None` once the agent becomes busy after resting or past [`STARTUP_MS`].
    pub fn not_begun(
        &mut self,
        pane_id: &str,
        status: Option<AgentStatus>,
        now_ms: u64,
    ) -> Option<UnwrittenLaunch> {
        let launch = self.panes.get_mut(pane_id)?;
        let busy = matches!(status, Some(AgentStatus::Working | AgentStatus::Blocked));
        if !busy && matches!(status, Some(AgentStatus::Idle | AgentStatus::Done)) {
            launch.rested = true;
        }
        let elapsed_past_startup = now_ms.saturating_sub(launch.at) > STARTUP_MS;
        if busy && (launch.rested || elapsed_past_startup) {
            self.panes.remove(pane_id);
            return None;
        }
        Some(UnwrittenLaunch {
            source: launch.source.to_string(),
            history_id: format!("unwritten:launch:{pane_id}:{}", launch.serial),
        })
    }

    /// Settles startup-phase `Working` and `Done` states to `Idle` while the pane is still unbegun.
    pub fn settle(&mut self, pane_id: &str, status: AgentStatus, now_ms: u64) -> AgentStatus {
        let unbegun = self.not_begun(pane_id, Some(status), now_ms).is_some();
        if unbegun && matches!(status, AgentStatus::Working | AgentStatus::Done) {
            AgentStatus::Idle
        } else {
            status
        }
    }

    /// Returns the subset of `panes` whose agent was started by this server, forgetting panes that
    /// disappeared, have no agent, or switched to an unrelated kind.
    pub fn started_panes(
        &mut self,
        panes: &[PaneAgentEntry],
        aliases: &HashMap<String, Vec<String>>,
    ) -> HashSet<String> {
        let listed: HashMap<&str, Option<&str>> = panes
            .iter()
            .map(|pane| (pane.pane_id.as_str(), pane.agent.as_deref()))
            .collect();

        self.started.retain(|pane_id, kind| {
            let Some(Some(agent)) = listed.get(pane_id.as_str()) else {
                return false;
            };
            if agent.is_empty() {
                return false;
            }
            *agent == kind.as_str()
                || aliases
                    .get(kind.as_str())
                    .is_some_and(|list| list.iter().any(|a| a == agent))
        });

        panes
            .iter()
            .filter(|pane| self.started.contains_key(&pane.pane_id))
            .map(|pane| pane.pane_id.clone())
            .collect()
    }

    /// Forgets the unbegun launch entry for `pane_id`.
    pub fn forget(&mut self, pane_id: &str) {
        self.panes.remove(pane_id);
    }

    /// Clears all tracked launches and started panes.
    pub fn clear(&mut self) {
        self.panes.clear();
        self.started.clear();
    }
}
