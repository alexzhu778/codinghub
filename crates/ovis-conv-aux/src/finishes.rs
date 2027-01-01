use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use js_blank::js_trim;
use ovis_herdr_core_proto::pipe::{Platform, is_named_pipe, pipe_identity};
use ovis_pane_state::{AgentInfo, AgentStatus, HerdrPane, SessionSnapshot};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::completion::{CompletionTracker, ResyncPane};

/// Identity of a running `herdr-core` process (socket path + pid).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreIdentity {
    pub socket: String,
    pub pid: u64,
}

/// Finish epoch and monotonic per-pane finish counter returned by [`Finishes::status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishStatus {
    pub finish_epoch: String,
    pub finish_id: u64,
}

/// Pane entry annotated with `finish_id` and optional `turn_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedPane {
    #[serde(flatten)]
    pub pane: HerdrPane,
    pub finish_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_failed: Option<bool>,
}

/// Session snapshot annotated with `finish_epoch` and per-pane `finish_id`/`turn_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedSnapshot {
    pub panes: Vec<FinishedPane>,
    pub agents: Vec<AgentInfo>,
    pub finish_epoch: String,
}

/// Renumbering function returned by [`Finishes::moved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MovedRenumber {
    threshold_and_latest: Option<(u64, u64)>,
}

impl MovedRenumber {
    /// Maps a finish ID read under the old pane ID to its equivalent under the new pane ID.
    #[must_use]
    pub fn apply(&self, id: u64) -> u64 {
        match self.threshold_and_latest {
            Some((before_id, latest)) if id >= before_id => latest,
            _ => id,
        }
    }
}

/// Computes the socket/marker identity used to detect a restarted herdr daemon.
#[must_use]
pub fn finish_herdr_identity(
    path: Option<&str>,
    platform: Platform,
    core: Option<&CoreIdentity>,
) -> Option<String> {
    if path.is_none()
        && let Some(c) = core
    {
        let file = socket_identity(&c.socket, platform)?;
        return Some(format!("{file}:{}", c.pid));
    }
    let target = path?;
    socket_identity(target, platform)
}

fn socket_identity(path: &str, platform: Platform) -> Option<String> {
    if platform.is_win32() && is_named_pipe(path) {
        return Some(pipe_identity(path));
    }
    if platform.is_win32() {
        let raw = std::fs::read_to_string(path).ok()?;
        let trimmed = js_trim(&raw);
        return if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        let birth_ns = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_nanos());
        Some(format!("{}:{}:{birth_ns}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Computes the opaque 32-hex-char `herdr_lifetime` digest for a herdr identity string.
#[must_use]
pub fn herdr_lifetime(identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("herdr-lifetime:{identity}").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn generate_epoch_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(now_ns.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let bytes = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6] & 0x0f,
        bytes[7],
        (bytes[8] & 0x3f) | 0x80,
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[derive(Debug, Clone)]
struct PaneFinishState {
    status: AgentStatus,
    id: u64,
}

/// Tracks per-pane finish counters and server epoch across status events, snapshots, and pane moves.
/// Predicate returning whether a resting pane's last turn failed.
pub type FailedHook = Box<dyn Fn(&HerdrPane) -> bool>;

pub struct Finishes {
    generation: String,
    identity: Option<String>,
    panes: HashMap<String, PaneFinishState>,
    moved_to: HashMap<String, String>,
    herdr: Box<dyn Fn() -> Option<String>>,
    failed: Option<FailedHook>,
}

impl Finishes {
    /// Creates a new `Finishes` tracker bound to the given herdr identity provider.
    #[must_use]
    pub fn new(herdr: Box<dyn Fn() -> Option<String>>) -> Self {
        let identity = herdr();
        Self {
            generation: generate_epoch_id(),
            identity,
            panes: HashMap::new(),
            moved_to: HashMap::new(),
            herdr,
            failed: None,
        }
    }

    /// Sets an optional predicate marking resting panes whose last turn failed (`turn_failed: true`).
    pub fn set_failed_hook(&mut self, hook: Option<FailedHook>) {
        self.failed = hook;
    }

    /// Queries the current herdr identity.
    #[must_use]
    pub fn herdr_identity(&self) -> Option<String> {
        (self.herdr)()
    }

    /// Returns the active finish epoch, rotating and clearing counters if the herdr identity changed.
    pub fn epoch(&mut self) -> String {
        if let Some(identity) = (self.herdr)() {
            if let Some(ref prev) = self.identity
                && *prev != identity
            {
                self.generation = generate_epoch_id();
                self.panes.clear();
            }
            self.identity = Some(identity);
        }
        self.generation.clone()
    }

    /// Records a status observation for `pane_id` and returns its `(finish_epoch, finish_id)`.
    pub fn status(&mut self, pane_id: &str, status: AgentStatus) -> FinishStatus {
        let finish_epoch = self.epoch();
        let finish_id = self.observe(pane_id, status);
        FinishStatus {
            finish_epoch,
            finish_id,
        }
    }

    fn observe(&mut self, pane_id: &str, status: AgentStatus) -> u64 {
        self.moved_to.retain(|_, to| to != pane_id);
        if let Some(moved) = self.moved_to.get(pane_id).cloned()
            && let Some(target) = self.panes.get(&moved).cloned()
            && status != AgentStatus::Done
        {
            self.panes.insert(
                moved,
                PaneFinishState {
                    status: status.clone(),
                    id: target.id,
                },
            );
        }
        let before = self.panes.get(pane_id);
        let inc = u64::from(
            status == AgentStatus::Done && before.is_none_or(|b| b.status != AgentStatus::Done),
        );
        let finish_id = before.map_or(0, |b| b.id) + inc;
        self.panes.insert(
            pane_id.to_string(),
            PaneFinishState {
                status,
                id: finish_id,
            },
        );
        finish_id
    }

    /// Annotates a [`SessionSnapshot`] with `finish_epoch`, per-pane `finish_id`, and `turn_failed`.
    pub fn snapshot(
        &mut self,
        snapshot: &SessionSnapshot,
        completions: &CompletionTracker,
    ) -> FinishedSnapshot {
        let finish_epoch = self.epoch();
        let live: HashSet<&str> = snapshot.panes.iter().map(|p| p.pane_id.as_str()).collect();
        let stale: Vec<String> = self
            .panes
            .keys()
            .filter(|pane_id| {
                !live.contains(pane_id.as_str()) && completions.current(pane_id).is_none()
            })
            .cloned()
            .collect();
        for pane_id in stale {
            self.ended(&pane_id);
        }

        let panes = snapshot
            .panes
            .iter()
            .map(|pane| {
                let finish_id = self.observe(&pane.pane_id, pane.agent_status.clone());
                let turn_failed = self
                    .failed
                    .as_ref()
                    .is_some_and(|f| f(pane))
                    .then_some(true);
                FinishedPane {
                    pane: pane.clone(),
                    finish_id,
                    turn_failed,
                }
            })
            .collect();

        FinishedSnapshot {
            panes,
            agents: snapshot.agents.clone(),
            finish_epoch,
        }
    }

    /// Resyncs `completions` and updates finish counters for non-excluded panes.
    pub fn resync(
        &mut self,
        completions: &mut CompletionTracker,
        panes: &[HerdrPane],
        newer: &HashSet<String>,
    ) {
        let resync_panes: Vec<ResyncPane> = panes
            .iter()
            .map(|p| ResyncPane {
                pane_id: p.pane_id.clone(),
                agent_status: p.agent_status.clone(),
                agent: p.agent.clone(),
            })
            .collect();
        completions.resync(&resync_panes, newer);
        for pane in panes {
            if !newer.contains(&pane.pane_id) {
                let st = completions
                    .current(&pane.pane_id)
                    .unwrap_or_else(|| pane.agent_status.clone());
                self.status(&pane.pane_id, st);
            }
        }
    }

    /// Transfers finish tracking when herdr moves a pane from `from` to `to`.
    pub fn moved(&mut self, from: &str, to: &str) -> MovedRenumber {
        let Some(before) = self.panes.get(from).cloned() else {
            return MovedRenumber {
                threshold_and_latest: None,
            };
        };
        if from == to {
            return MovedRenumber {
                threshold_and_latest: None,
            };
        }
        let after = self.panes.get(to).cloned();
        self.ended(from);
        for next in self.moved_to.values_mut() {
            if next == from {
                *next = to.to_string();
            }
        }
        self.moved_to.insert(from.to_string(), to.to_string());
        match after {
            None => {
                self.panes.insert(to.to_string(), before);
                MovedRenumber {
                    threshold_and_latest: None,
                }
            }
            Some(ref a) if a.id < before.id => {
                self.panes.insert(to.to_string(), before);
                MovedRenumber {
                    threshold_and_latest: None,
                }
            }
            Some(a) => {
                let latest = a.id + 1;
                self.panes.insert(
                    to.to_string(),
                    PaneFinishState {
                        status: before.status,
                        id: latest,
                    },
                );
                MovedRenumber {
                    threshold_and_latest: Some((before.id, latest)),
                }
            }
        }
    }

    /// Marks an ended pane's status as `unknown` while keeping its counter for ID reuse.
    pub fn ended(&mut self, pane_id: &str) {
        if let Some(entry) = self.panes.get_mut(pane_id) {
            entry.status = AgentStatus::Unknown;
        }
    }
}
