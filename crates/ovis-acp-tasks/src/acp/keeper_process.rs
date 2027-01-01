//! Port of `server/acp/keeper-process.ts` with injectable [`ProcessProbe`].
//!
//! Zero host process spawning or OS signal calls are performed directly; callers inject a
//! [`ProcessProbe`] implementation to query process liveness.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use ovis_acp_protocol::messages::record;
use ovis_core_connections::acp::client::KeeperLiveness;
use serde_json::Value;

use crate::error::AcpTasksError;

/// Injectable process liveness probe (`processAlive` abstraction).
pub trait ProcessProbe {
    /// Returns `true` if `pid` is alive.
    fn is_process_alive(&self, pid: i64) -> bool;
}

/// Deterministic in-memory [`ProcessProbe`] backed by a set of live PIDs.
#[derive(Debug, Clone, Default)]
pub struct StaticProcessProbe {
    live_pids: HashSet<i64>,
}

impl StaticProcessProbe {
    /// Creates an empty probe where no PID is alive.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a probe from an iterator of live PIDs.
    #[must_use]
    pub fn from_pids(pids: impl IntoIterator<Item = i64>) -> Self {
        Self {
            live_pids: pids.into_iter().collect(),
        }
    }

    /// Marks `pid` as alive.
    pub fn insert(&mut self, pid: i64) {
        self.live_pids.insert(pid);
    }

    /// Marks `pid` as dead.
    pub fn remove(&mut self, pid: i64) {
        self.live_pids.remove(&pid);
    }
}

impl ProcessProbe for StaticProcessProbe {
    fn is_process_alive(&self, pid: i64) -> bool {
        pid > 0 && self.live_pids.contains(&pid)
    }
}

/// Reads and parses the numeric `keeper` PID from `<root>/process.json`.
///
/// # Errors
/// Returns [`AcpTasksError::Io`] if the file cannot be read or [`AcpTasksError::InvalidJson`] if
/// its contents are not valid JSON.
pub fn read_keeper_pid(root: &Path) -> Result<Option<i64>, AcpTasksError> {
    let path = root.join("process.json");
    let raw = fs::read_to_string(&path).map_err(|source| AcpTasksError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| AcpTasksError::InvalidJson {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    let Some(obj) = record(&parsed) else {
        return Ok(None);
    };
    let Some(val) = obj.get("keeper") else {
        return Ok(None);
    };
    if let Some(pid) = val.as_i64() {
        return Ok(Some(pid));
    }
    if let Some(pid) = val.as_u64() {
        return Ok(i64::try_from(pid).ok());
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
    {
        return Ok(Some(f as i64));
    }
    Ok(None)
}

/// Returns `true` if the keeper PID recorded in `<root>/process.json` is still alive according to
/// `probe` (`keeperRunning(root)` in TS).
#[must_use]
pub fn keeper_running(root: &Path, probe: &dyn ProcessProbe) -> bool {
    match read_keeper_pid(root) {
        Ok(Some(pid)) => probe.is_process_alive(pid),
        Ok(None) | Err(_) => false,
    }
}

/// Adapter bridging any [`ProcessProbe`] to [`ovis_core_connections::acp::client::KeeperLiveness`].
#[derive(Debug, Clone)]
pub struct ProbeKeeperLiveness<P: ProcessProbe> {
    probe: P,
}

impl<P: ProcessProbe> ProbeKeeperLiveness<P> {
    #[must_use]
    pub const fn new(probe: P) -> Self {
        Self { probe }
    }

    #[must_use]
    pub const fn probe(&self) -> &P {
        &self.probe
    }

    pub fn probe_mut(&mut self) -> &mut P {
        &mut self.probe
    }
}

impl<P: ProcessProbe> KeeperLiveness for ProbeKeeperLiveness<P> {
    fn is_keeper_running(&self, root: &str) -> bool {
        keeper_running(Path::new(root), &self.probe)
    }
}
