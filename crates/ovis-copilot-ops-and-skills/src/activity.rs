//! Display-only Copilot CLI activity sampler (1:1 port of `server/copilot-activity.ts`).
//!
//! Reuses [`ovis_launch_process_utils::agent_process::agent_processes`],
//! [`ovis_herdr_client::PaneProcessInfo`], and [`crate::foreground`].

use std::collections::{HashMap, HashSet};

use ovis_herdr_client::PaneProcessInfo;
use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::agent_process::agent_processes;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::OpsError;
use crate::foreground::{
    CopilotForeground, ForegroundClientPool, ForegroundProcHost, RpcConnector,
    collapse_copilot_launcher,
};

/// Maximum concurrent in-flight activity reads per tick.
pub const MAX_CONCURRENT_ACTIVITY_READS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Sample {
    processing: bool,
    terminal: String,
    herdr: String,
}

/// Minimal pane record exposed by a [`CopilotRoster`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterPane {
    pub pane_id: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub agent: Option<String>,
}

/// Injectable roster abstraction matching `CopilotRoster` in `copilot-activity.ts`.
pub trait CopilotRoster {
    fn all(&self) -> Vec<RosterPane>;
    fn pane(&self, id: &str) -> Option<RosterPane>;
    fn lifetime(&self, id: &str) -> Option<u64>;
    fn herdr_lifetime(&self) -> Option<String>;
}

/// Pane representation in [`CopilotSessionSnapshot`], preserving arbitrary extra fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CopilotSnapshotPane {
    pub pane_id: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copilot_processing: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Session snapshot passed to [`CopilotActivity::apply`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CopilotSessionSnapshot {
    #[serde(default)]
    pub panes: Vec<CopilotSnapshotPane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_lifetime: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Injectable provider for `paneProcessInfo(paneId)` in `copilot-activity.ts::processing`.
pub trait PaneProcessProvider {
    fn pane_process_info(&self, pane_id: &str) -> Result<Option<PaneProcessInfo>, OpsError>;
}

/// Resolves the single opted-in `--ui-server` Copilot PID in `pane_id`, collapsing an npm launcher/child pair.
pub fn resolve_copilot_ui_pid(
    pane_id: &str,
    provider: &dyn PaneProcessProvider,
    proc_host: &dyn ForegroundProcHost,
) -> Result<Option<u64>, OpsError> {
    let Some(info) = provider.pane_process_info(pane_id)? else {
        return Ok(None);
    };
    let front = &info.foreground_processes;
    if front.is_empty()
        || front
            .iter()
            .any(|entry| entry.argv.as_deref().is_none_or(<[String]>::is_empty))
    {
        return Ok(None);
    }
    let matched: Vec<_> = agent_processes(front, "copilot")
        .into_iter()
        .cloned()
        .collect();
    let candidates = collapse_copilot_launcher(&matched, proc_host)?;
    if candidates.len() == 1
        && candidates[0]
            .argv
            .as_deref()
            .is_some_and(|argv| argv.iter().any(|a| a == "--ui-server"))
    {
        Ok(Some(candidates[0].pid))
    } else {
        Ok(None)
    }
}

/// Default `processing(paneId)` implementation matching `copilot-activity.ts`.
pub fn sample_pane_processing(
    pane_id: &str,
    provider: &dyn PaneProcessProvider,
    proc_host: &dyn ForegroundProcHost,
    connector: &dyn RpcConnector,
    pool: &mut ForegroundClientPool,
) -> Option<bool> {
    let before = resolve_copilot_ui_pid(pane_id, provider, proc_host).ok()??;
    let sample = pool
        .read_copilot_foreground(before, true, proc_host, connector)
        .ok()?;
    match sample {
        CopilotForeground::Selected { processing, .. } => {
            let after = resolve_copilot_ui_pid(pane_id, provider, proc_host).ok()??;
            if after == before { processing } else { None }
        }
        CopilotForeground::Unavailable { .. } => None,
    }
}

/// Token representing an in-flight activity read started by [`CopilotActivity::begin_tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingActivityRead {
    pub pane_id: String,
    pub terminal_id: String,
    pub herdr_lifetime: String,
    pub pane_lifetime: Option<u64>,
    token: u64,
}

/// A display-only sample: losing a listener or reading `false` is not a successful finish or permission to send.
#[derive(Debug)]
pub struct CopilotActivity {
    samples: HashMap<String, Sample>,
    reads: HashMap<String, u64>,
    next_token: u64,
    stopped: bool,
    cursor: usize,
    platform: Platform,
}

impl Default for CopilotActivity {
    fn default() -> Self {
        Self::new(Platform::current())
    }
}

impl CopilotActivity {
    /// Creates a new [`CopilotActivity`] tracker for the given platform.
    #[must_use]
    pub fn new(platform: Platform) -> Self {
        Self {
            samples: HashMap::new(),
            reads: HashMap::new(),
            next_token: 0,
            stopped: false,
            cursor: 0,
            platform,
        }
    }

    /// Forgets cached sample and invalidates any in-flight read for `id`.
    pub fn forget(&mut self, id: &str) {
        self.samples.remove(id);
        self.reads.remove(id);
    }

    /// Permanently stops sampling and clears all cached samples and in-flight reads.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.samples.clear();
        self.reads.clear();
    }

    /// Returns the cached `copilot_processing` flag for `id`, if present.
    #[must_use]
    pub fn processing_of(&self, id: &str) -> Option<bool> {
        self.samples.get(id).map(|s| s.processing)
    }

    /// Returns the number of cached samples (for diagnostics/testing).
    #[must_use]
    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    /// Returns the number of currently in-flight reads (for diagnostics/testing).
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.reads.len()
    }

    /// Annotates matching Copilot panes in `snapshot` with their cached `copilot_processing` sample.
    #[must_use]
    pub fn apply(&self, mut snapshot: CopilotSessionSnapshot) -> CopilotSessionSnapshot {
        if self.samples.is_empty() {
            return snapshot;
        }
        let snap_herdr = snapshot.herdr_lifetime.as_deref();
        for pane in &mut snapshot.panes {
            if pane.agent.as_deref() == Some("copilot")
                && let Some(sample) = self.samples.get(&pane.pane_id)
                && snap_herdr == Some(sample.herdr.as_str())
                && sample.terminal == pane.terminal_id
            {
                pane.copilot_processing = Some(sample.processing);
            }
        }
        snapshot
    }

    /// Phase 1 of a tick: prunes stale panes, advances the round-robin cursor, and registers up to
    /// `min(4 - in_flight, copilot_panes)` pending reads.
    pub fn begin_tick(
        &mut self,
        roster: &dyn CopilotRoster,
        watched: bool,
    ) -> Vec<PendingActivityRead> {
        if self.stopped || self.platform != Platform::Linux {
            return Vec::new();
        }
        let herdr = if watched {
            roster.herdr_lifetime()
        } else {
            None
        };
        let Some(herdr) = herdr else {
            self.samples.clear();
            self.reads.clear();
            return Vec::new();
        };

        let panes: Vec<RosterPane> = roster
            .all()
            .into_iter()
            .filter(|pane| pane.agent.as_deref() == Some("copilot"))
            .collect();
        let live: HashSet<&str> = panes.iter().map(|p| p.pane_id.as_str()).collect();
        let stale: Vec<String> = self
            .samples
            .keys()
            .filter(|id| !live.contains(id.as_str()))
            .cloned()
            .collect();
        for id in stale {
            self.forget(&id);
        }
        if panes.is_empty() {
            return Vec::new();
        }

        let capacity = MAX_CONCURRENT_ACTIVITY_READS.saturating_sub(self.reads.len());
        let batch = capacity.min(panes.len());
        let start = self.cursor;
        self.cursor = (start + batch) % panes.len();

        let mut pending = Vec::with_capacity(batch);
        for i in 0..batch {
            let pane = &panes[(start + i) % panes.len()];
            if self.reads.contains_key(&pane.pane_id) {
                continue;
            }
            self.next_token += 1;
            let token = self.next_token;
            self.reads.insert(pane.pane_id.clone(), token);
            let pane_lifetime = roster.lifetime(&pane.pane_id);
            pending.push(PendingActivityRead {
                pane_id: pane.pane_id.clone(),
                terminal_id: pane.terminal_id.clone(),
                herdr_lifetime: herdr.clone(),
                pane_lifetime,
                token,
            });
        }
        pending
    }

    /// Phase 2 of a tick: commits the result of a pending read if all liveness/identity guards still hold.
    /// Returns `true` if the effective sample changed.
    pub fn finish_read(
        &mut self,
        pending: PendingActivityRead,
        busy: Option<bool>,
        roster: &dyn CopilotRoster,
    ) -> bool {
        let token_matches = self.reads.get(&pending.pane_id) == Some(&pending.token);
        let result = if self.stopped
            || !token_matches
            || pending.pane_lifetime != roster.lifetime(&pending.pane_id)
            || Some(pending.herdr_lifetime.as_str()) != roster.herdr_lifetime().as_deref()
        {
            false
        } else {
            let pane = roster.pane(&pending.pane_id);
            let same_pane = pane.as_ref().is_some_and(|p| {
                p.agent.as_deref() == Some("copilot") && p.terminal_id == pending.terminal_id
            });
            if !same_pane {
                false
            } else {
                let last = self.samples.get(&pending.pane_id).cloned();
                match busy {
                    None => {
                        self.samples.remove(&pending.pane_id);
                    }
                    Some(processing) => {
                        self.samples.insert(
                            pending.pane_id.clone(),
                            Sample {
                                processing,
                                terminal: pending.terminal_id.clone(),
                                herdr: pending.herdr_lifetime.clone(),
                            },
                        );
                    }
                }
                let prev_effective = last.and_then(|s| {
                    if s.herdr == pending.herdr_lifetime && s.terminal == pending.terminal_id {
                        Some(s.processing)
                    } else {
                        None
                    }
                });
                busy != prev_effective
            }
        };

        if self.reads.get(&pending.pane_id) == Some(&pending.token) {
            self.reads.remove(&pending.pane_id);
        }
        result
    }

    /// Executes a complete synchronous tick over the next batch of Copilot panes.
    pub fn tick<F, C>(
        &mut self,
        roster: &dyn CopilotRoster,
        mut read: F,
        mut changed: C,
        watched: bool,
    ) where
        F: FnMut(&str) -> Option<bool>,
        C: FnMut(),
    {
        let pending = self.begin_tick(roster, watched);
        if pending.is_empty() {
            return;
        }
        let mut any_changed = false;
        for item in pending {
            let busy = read(&item.pane_id);
            if self.finish_read(item, busy, roster) {
                any_changed = true;
            }
        }
        if !self.stopped && any_changed {
            changed();
        }
    }
}
