//! Port of `server/agent-tasks.ts` with strict 9-engine pruning.
//!
//! Only the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`,
//! `pi`, `zcode`) are recognized. Among task-tracker agents, `agy`, `grok`, `pi` (turn-holding)
//! and `kimi` (list-only) are supported; `muse`, `copilot`, `letta`, `gjc`, and any other
//! unsupported engines are pruned and fall through to generic non-task handling.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use ovis_claude_subagents::HerdrPane;
use ovis_conversation_and_ledgers::agent_task_lines::{
    NonPiTaskAgent, START_SLACK_MS, SessionTasks, TaskCount, agy_tasks, read_task_line, task_count,
};
use ovis_conversation_and_ledgers::protocol::{OmoTask, TaskStatus};
use ovis_conversation_and_ledgers::recorded_task_ledger::{RecordedTaskEntry, recorded_rows};
use ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine};
use serde::{Deserialize, Serialize};

pub use ovis_conversation_and_ledgers::agent_task_lines::{
    START_SLACK_MS as AGENT_TASK_START_SLACK_MS, SessionTasks as AgentSessionTasks,
    TaskCount as AgentTaskCount, agy_tasks as agy_task_rows,
    read_task_line as read_agent_task_line, task_count as compute_task_count,
};

/// Polling interval in milliseconds (`POLL_MS` in TS).
pub const POLL_MS: i64 = 2_000;
/// Session re-resolution interval in milliseconds (`RESOLVE_MS` in TS).
pub const RESOLVE_MS: i64 = 30_000;
/// Cooldown after a failed lookup before re-querying (`RETRY_MS` in TS).
pub const RETRY_MS: i64 = 10_000;
/// Chunk size for incremental transcript reads (`READ_CHUNK` in TS, 1 MiB).
pub const READ_CHUNK: u64 = 1024 * 1024;

/// Supported background-task agents within the retained D-083 allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskAgent {
    Agy,
    Grok,
    Pi,
    Kimi,
    Muse,
}

impl TaskAgent {
    /// Parses an engine string into a supported [`TaskAgent`].
    ///
    /// Returns `None` for non-task engines (`claude`, `codex`, `copilot`, `devin`, `omp`,
    /// `opencode`, `zcode`, `gemini`) and for all pruned/unsupported engines (`letta`, `gjc`, etc.).
    #[must_use]
    pub fn parse(agent: &str) -> Option<Self> {
        if !is_supported_engine(agent) {
            return None;
        }
        match agent {
            "agy" => Some(Self::Agy),
            "grok" => Some(Self::Grok),
            "pi" => Some(Self::Pi),
            "kimi" => Some(Self::Kimi),
            "muse" => Some(Self::Muse),
            _ => None,
        }
    }

    /// Canonical lowercase engine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::Pi => "pi",
            Self::Kimi => "kimi",
            Self::Muse => "muse",
        }
    }

    /// Returns `true` if this agent is list-only (`kimi`, `muse`).
    #[must_use]
    pub const fn is_list_only(self) -> bool {
        matches!(self, Self::Kimi | Self::Muse)
    }

    /// Returns `true` if this agent holds the parent turn (`agy`, `grok`, `pi`).
    #[must_use]
    pub const fn holds_turn(self) -> bool {
        matches!(self, Self::Agy | Self::Grok | Self::Pi)
    }

    /// Maps non-`pi` task agents to `ovis_conversation_and_ledgers::agent_task_lines::NonPiTaskAgent`.
    #[must_use]
    pub const fn as_non_pi(self) -> Option<NonPiTaskAgent> {
        match self {
            Self::Agy => Some(NonPiTaskAgent::Agy),
            Self::Grok => Some(NonPiTaskAgent::Grok),
            Self::Kimi => Some(NonPiTaskAgent::Kimi),
            Self::Muse => Some(NonPiTaskAgent::Muse),
            Self::Pi => None,
        }
    }
}

/// Returns `true` if `agent` is a list-only task agent (`kimi`, `muse`).
#[must_use]
pub fn list_only_agent(agent: Option<&str>) -> bool {
    agent
        .and_then(TaskAgent::parse)
        .is_some_and(TaskAgent::is_list_only)
}

/// Returns `true` if `agent` holds the parent turn (`agy`, `grok`, `pi`).
#[must_use]
pub fn holds_task_turn(agent: Option<&str>) -> bool {
    agent
        .and_then(TaskAgent::parse)
        .is_some_and(TaskAgent::holds_turn)
}

/// Returns `true` if `agent` is backed by [`AgentTaskStatus`] (`agy`, `grok`, `pi`, `kimi`, `muse`).
#[must_use]
pub fn is_task_agent(agent: Option<&str>) -> bool {
    agent.and_then(TaskAgent::parse).is_some()
}

/// Re-exported retained-engine allowlist from `ovis_core_connections`.
pub const ALLOWED_ENGINES: &[&str] = SUPPORTED_ENGINES;

/// Resolved session store returned by a task-session resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAgentTasks {
    pub path: PathBuf,
    pub started: Option<i64>,
    pub owner: Option<String>,
    pub runs: Option<PathBuf>,
}

/// Lightweight representation of a `pi-subagents` run for [`PiRunProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiRunInfo {
    pub id: String,
    pub started_at: Option<i64>,
    pub live: bool,
    pub task: OmoTask,
}

/// Injectable reader for `pi-subagents` runs (decouples `AgentTaskStatus` from `/tmp` scanning).
pub trait PiRunProvider {
    fn read_session_runs(
        &mut self,
        runs_dir: &Path,
        session_path: &Path,
        now_ms: i64,
        include_ended: bool,
    ) -> Vec<PiRunInfo>;
}

/// Default no-op [`PiRunProvider`] returning no runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPiRunProvider;

impl PiRunProvider for NoopPiRunProvider {
    fn read_session_runs(
        &mut self,
        _runs_dir: &Path,
        _session_path: &Path,
        _now_ms: i64,
        _include_ended: bool,
    ) -> Vec<PiRunInfo> {
        Vec::new()
    }
}

/// Event emitted by [`AgentTaskStatus`] when a pane's count changes or its tracked session resets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTaskEvent {
    Change {
        pane_id: String,
        count: TaskCount,
        baseline: bool,
        agent: TaskAgent,
    },
    Reset {
        pane_id: String,
        agent: TaskAgent,
    },
}

/// Token representing an in-flight `resolve` call for a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackLookup {
    pub pane: HerdrPane,
    pub agent: TaskAgent,
    pub session: Option<String>,
    pub spaced: bool,
    pub lifetime: Option<u64>,
}

/// Result of calling [`AgentTaskStatus::begin_track`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackStart {
    /// No lookup needed (not a task agent, stopped, recent, or queued behind an in-flight lookup).
    Skipped,
    /// Caller should resolve `lookup.pane` and pass the result back to
    /// [`AgentTaskStatus::finish_track`].
    Resolve(TrackLookup),
}

struct Tracked {
    pane: HerdrPane,
    agent: TaskAgent,
    path: PathBuf,
    started: Option<i64>,
    owner: Option<String>,
    runs: Option<PathBuf>,
    resolved_at: i64,
    ino: Option<u64>,
    offset: u64,
    pending_bytes: Vec<u8>,
    partial: String,
    state: SessionTasks,
    told: Option<String>,
    running: usize,
    before_replay: Option<Vec<OmoTask>>,
}

struct InFlight {
    agent: TaskAgent,
    session: Option<String>,
}

struct FailedMisses {
    agent: TaskAgent,
    at: IndexMap<Option<String>, i64>,
}

/// Session identifier used for lookup deduplication (`sessionOf` in TS).
///
/// An `agy` session is found by process, never by `agent_session`.
#[must_use]
pub fn session_of(pane: &HerdrPane) -> Option<String> {
    if pane.agent.as_deref() == Some("agy") {
        None
    } else {
        pane.agent_session.as_ref().map(|s| s.value.clone())
    }
}

/// Returns `true` if `reported` runs another agent or session than `(agent, session)` (`outran` in
/// TS). A `grok` pane with `agent_session == None` does not outrun a known `grok` session.
#[must_use]
pub fn outran(reported: &HerdrPane, agent: TaskAgent, session: Option<&str>) -> bool {
    if reported.agent.as_deref() != Some(agent.as_str()) {
        return true;
    }
    let reported_session = session_of(reported);
    reported_session.as_deref() != session
        && !(agent == TaskAgent::Grok && reported.agent_session.is_none())
}

fn transcript_rows(tracked: &Tracked, now_ms: i64) -> Vec<OmoTask> {
    if tracked.agent == TaskAgent::Agy {
        agy_tasks(&tracked.state, tracked.started, now_ms, START_SLACK_MS)
    } else {
        let since = tracked.started.unwrap_or(i64::MIN);
        recorded_rows(&tracked.state.recorded, since, now_ms)
    }
}

fn decode_utf8_stream(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    pending.extend_from_slice(chunk);
    let mut out = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                out.push_str(valid);
                pending.clear();
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    if let Ok(valid) = std::str::from_utf8(&pending[..valid_len]) {
                        out.push_str(valid);
                    }
                    pending.drain(..valid_len);
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        pending.drain(..bad_len);
                    }
                    None => {
                        // Incomplete multi-byte sequence at end of chunk: wait for next chunk.
                        break;
                    }
                }
            }
        }
    }
    out
}

fn read_pi(
    tracked: &mut Tracked,
    pi_provider: &mut dyn PiRunProvider,
    now_ms: i64,
    include_ended: bool,
) -> Vec<PiRunInfo> {
    let runs = match &tracked.runs {
        Some(runs_dir) => {
            pi_provider.read_session_runs(runs_dir, &tracked.path, now_ms, include_ended)
        }
        None => Vec::new(),
    };
    tracked.state.recorded.tasks.clear();
    for run in &runs {
        if run.live {
            tracked.state.recorded.tasks.insert(
                run.id.clone(),
                RecordedTaskEntry {
                    at: run.started_at.unwrap_or(now_ms),
                    due: None,
                    row: None,
                },
            );
        }
    }
    runs
}

fn read_on(tracked: &mut Tracked, pi_provider: &mut dyn PiRunProvider, now_ms: i64) {
    if tracked.agent == TaskAgent::Pi {
        let _ = read_pi(tracked, pi_provider, now_ms, false);
        return;
    }
    let Some(non_pi) = tracked.agent.as_non_pi() else {
        return;
    };

    // Refuse symlinks, FIFOs, directories, and sockets before opening so a FIFO never blocks.
    let Ok(sym_meta) = fs::symlink_metadata(&tracked.path) else {
        return;
    };
    if !sym_meta.is_file() {
        return;
    }

    let Ok(mut file) = File::open(&tracked.path) else {
        return;
    };
    let Ok(stat) = file.metadata() else {
        return;
    };
    if !stat.is_file() {
        return;
    }

    #[cfg(unix)]
    let ino = Some(stat.ino());
    #[cfg(not(unix))]
    let ino = Some(0u64);

    let size = stat.len();
    if tracked.ino != ino || size < tracked.offset {
        tracked.before_replay = None;
        tracked.state = SessionTasks::default();
        tracked.ino = ino;
        tracked.offset = 0;
        tracked.told = None;
        tracked.running = 0;
        tracked.pending_bytes.clear();
        tracked.partial.clear();
    }

    let end = if tracked.agent.is_list_only() {
        size.min(tracked.offset.saturating_add(READ_CHUNK))
    } else {
        size
    };
    if end < size && tracked.before_replay.is_none() {
        tracked.before_replay = Some(transcript_rows(tracked, now_ms));
    }

    if tracked.offset < end {
        if file.seek(SeekFrom::Start(tracked.offset)).is_err() {
            return;
        }
        let buf_len = usize::try_from(READ_CHUNK.min(end - tracked.offset)).unwrap_or(0);
        let mut buf = vec![0u8; buf_len];
        while tracked.offset < end {
            let remaining = usize::try_from(end - tracked.offset).unwrap_or(buf.len());
            let want = buf.len().min(remaining);
            if want == 0 {
                break;
            }
            let Ok(read) = file.read(&mut buf[..want]) else {
                break;
            };
            if read == 0 {
                break;
            }
            tracked.offset = tracked.offset.saturating_add(read as u64);
            let decoded = decode_utf8_stream(&mut tracked.pending_bytes, &buf[..read]);
            let combined = if tracked.partial.is_empty() {
                decoded
            } else {
                let mut s = std::mem::take(&mut tracked.partial);
                s.push_str(&decoded);
                s
            };
            let mut parts = combined.split('\n').peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() {
                    tracked.partial = part.to_owned();
                } else {
                    read_task_line(non_pi, &mut tracked.state, part);
                }
            }
        }
    }

    if tracked.offset == size {
        tracked.before_replay = None;
    }
}

/// Deterministic background-task tracker (`AgentTaskStatus` in `server/agent-tasks.ts`).
///
/// Time is supplied explicitly via `now_ms`, and session lookups can be driven either
/// synchronously via [`Self::track_with`] / [`Self::refresh_with`] or two-phase via
/// [`Self::begin_track`] / [`Self::finish_track`] to model concurrent/interleaved lookups.
pub struct AgentTaskStatus<P: PiRunProvider = NoopPiRunProvider> {
    panes: IndexMap<String, Tracked>,
    resolving: IndexMap<String, InFlight>,
    asked: IndexMap<String, HerdrPane>,
    lifetimes: IndexMap<String, u64>,
    failed: IndexMap<String, FailedMisses>,
    stopped: bool,
    pi_provider: P,
    events: Vec<AgentTaskEvent>,
    pending_retracks: Vec<HerdrPane>,
}

impl Default for AgentTaskStatus<NoopPiRunProvider> {
    fn default() -> Self {
        Self::new(NoopPiRunProvider)
    }
}

impl<P: PiRunProvider> AgentTaskStatus<P> {
    /// Creates a new tracker with an injected [`PiRunProvider`].
    #[must_use]
    pub fn new(pi_provider: P) -> Self {
        Self {
            panes: IndexMap::new(),
            resolving: IndexMap::new(),
            asked: IndexMap::new(),
            lifetimes: IndexMap::new(),
            failed: IndexMap::new(),
            stopped: false,
            pi_provider,
            events: Vec::new(),
            pending_retracks: Vec::new(),
        }
    }

    /// Marks the tracker as started (`start()` in TS).
    pub fn start(&mut self) {
        self.stopped = false;
    }

    /// Marks the tracker as stopped (`stop()` in TS).
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    /// Drains emitted [`AgentTaskEvent`]s.
    pub fn take_events(&mut self) -> Vec<AgentTaskEvent> {
        std::mem::take(&mut self.events)
    }

    /// Drains any panes scheduled for background re-resolution by [`Self::poll`].
    pub fn take_pending_retracks(&mut self) -> Vec<HerdrPane> {
        std::mem::take(&mut self.pending_retracks)
    }

    /// Returns the currently known running task count for `pane_id` (`countOf` in TS).
    #[must_use]
    pub fn count_of(&self, pane_id: &str, agent: Option<TaskAgent>) -> usize {
        self.panes
            .get(pane_id)
            .filter(|t| agent.is_none_or(|a| t.agent == a))
            .map_or(0, |t| t.running)
    }

    /// Returns the task list for `pane_id`, or `None` if this tracker does not own the pane
    /// (`tasksOf` in TS).
    pub fn tasks_of(
        &mut self,
        pane_id: &str,
        expected: Option<TaskAgent>,
        now_ms: i64,
    ) -> Option<Vec<OmoTask>> {
        let agent = self.panes.get(pane_id)?.agent;
        if expected.is_some_and(|exp| exp != agent) {
            return None;
        }
        if agent == TaskAgent::Pi {
            let tracked = self.panes.get_mut(pane_id)?;
            let runs = read_pi(tracked, &mut self.pi_provider, now_ms, true);
            let tasks = runs.into_iter().map(|r| r.task).collect();
            return Some(tasks);
        }
        self.poll(Some(pane_id), now_ms);
        let tracked = self.panes.get(pane_id)?;
        Some(
            tracked
                .before_replay
                .clone()
                .unwrap_or_else(|| transcript_rows(tracked, now_ms)),
        )
    }

    /// Returns a `pi` pane's subagent tasks, or `None` if not tracked as `pi` (`piTasksOf` in TS).
    pub fn pi_tasks_of(&mut self, pane_id: &str, now_ms: i64) -> Option<Vec<OmoTask>> {
        if self
            .panes
            .get(pane_id)
            .is_some_and(|t| t.agent == TaskAgent::Pi)
        {
            self.tasks_of(pane_id, None, now_ms)
        } else {
            None
        }
    }

    /// Returns `true` if `pane_id` is unknown or due for re-resolution (`stale` in TS).
    #[must_use]
    pub fn stale(&self, pane_id: &str, now_ms: i64) -> bool {
        let Some(tracked) = self.panes.get(pane_id) else {
            return true;
        };
        let session = session_of(&tracked.pane);
        now_ms - tracked.resolved_at >= RESOLVE_MS
            && !self.failed_lately(pane_id, tracked.agent, session.as_deref(), now_ms)
    }

    /// Forgets all state for `pane_id` (`forget` in TS).
    pub fn forget(&mut self, pane_id: &str) {
        self.end_lifetime(pane_id);
        self.panes.shift_remove(pane_id);
        self.failed.shift_remove(pane_id);
        self.asked.shift_remove(pane_id);
    }

    /// Prunes panes no longer present in `panes` (first half of `refresh` in TS).
    pub fn prune_absent(&mut self, panes: &[HerdrPane]) {
        if self.stopped {
            return;
        }
        let ids: HashSet<&str> = panes
            .iter()
            .filter(|p| is_task_agent(p.agent.as_deref()))
            .map(|p| p.pane_id.as_str())
            .collect();
        let gone_panes: Vec<String> = self
            .panes
            .keys()
            .filter(|id| !ids.contains(id.as_str()))
            .cloned()
            .collect();
        for pane_id in gone_panes {
            self.let_go(&pane_id);
        }
        self.failed.retain(|id, _| ids.contains(id.as_str()));
        self.asked.retain(|id, _| ids.contains(id.as_str()));
    }

    /// Begins tracking `reported` (`track` before `await deps.resolve` in TS).
    pub fn begin_track(&mut self, reported: &HerdrPane, spaced: bool, now_ms: i64) -> TrackStart {
        if self.stopped {
            return TrackStart::Skipped;
        }
        let Some(agent) = reported.agent.as_deref().and_then(TaskAgent::parse) else {
            return TrackStart::Skipped;
        };
        let pane = match self.panes.get(&reported.pane_id) {
            Some(known)
                if agent == TaskAgent::Grok
                    && reported.agent_session.is_none()
                    && known.agent == agent =>
            {
                let mut merged = reported.clone();
                merged.agent_session = known.pane.agent_session.clone();
                merged
            }
            _ => reported.clone(),
        };
        let session = session_of(&pane);
        let recent = match self.panes.get(&pane.pane_id) {
            None => spaced && self.failed_lately(&pane.pane_id, agent, session.as_deref(), now_ms),
            Some(known) => {
                known.agent == agent
                    && session_of(&known.pane) == session
                    && !self.stale(&pane.pane_id, now_ms)
            }
        };
        if let Some(in_flight) = self.resolving.get(&pane.pane_id) {
            if !spaced || outran(reported, in_flight.agent, in_flight.session.as_deref()) {
                self.asked.insert(pane.pane_id.clone(), reported.clone());
            } else {
                self.asked.shift_remove(&pane.pane_id);
            }
            return TrackStart::Skipped;
        }
        if recent {
            return TrackStart::Skipped;
        }

        self.resolving.insert(
            pane.pane_id.clone(),
            InFlight {
                agent,
                session: session.clone(),
            },
        );
        let lifetime = self.lifetimes.get(&pane.pane_id).copied();
        TrackStart::Resolve(TrackLookup {
            pane,
            agent,
            session,
            spaced,
            lifetime,
        })
    }

    /// Completes an in-flight lookup started by [`Self::begin_track`].
    ///
    /// If another snapshot arrived while the lookup was in flight and needs a follow-up lookup,
    /// returns `Some(follow_up)` (which may itself be `TrackStart::Resolve`).
    pub fn finish_track(
        &mut self,
        lookup: TrackLookup,
        found: Option<ResolvedAgentTasks>,
        now_ms: i64,
    ) -> Option<TrackStart> {
        let pane_id = lookup.pane.pane_id.clone();
        self.resolving.shift_remove(&pane_id);
        let asked = self.asked.shift_remove(&pane_id);
        if self.stopped || self.lifetimes.get(&pane_id).copied() != lookup.lifetime {
            return None;
        }

        let Some(found) = found else {
            let again = self
                .miss_at(&pane_id, lookup.agent, lookup.session.as_deref())
                .is_some();
            let current_exists = self.panes.contains_key(&pane_id);
            let should_let_go = self.panes.get(&pane_id).is_some_and(|current| {
                again
                    || current.agent != lookup.agent
                    || session_of(&current.pane) != lookup.session
            });
            if should_let_go {
                self.let_go(&pane_id);
            } else if let Some(current) = self.panes.get_mut(&pane_id) {
                current.pane = lookup.pane.clone();
            }
            if lookup.spaced || current_exists {
                self.miss(&pane_id, lookup.agent, lookup.session.clone(), now_ms);
            }
            if let Some(next_pane) = asked {
                return Some(self.begin_track(&next_pane, false, now_ms));
            }
            return None;
        };

        if let Some(next_pane) = asked
            && outran(&next_pane, lookup.agent, lookup.session.as_deref())
        {
            return Some(self.begin_track(&next_pane, false, now_ms));
        }

        self.failed.shift_remove(&pane_id);
        let same_target = self.panes.get(&pane_id).is_some_and(|current| {
            current.agent == lookup.agent
                && current.path == found.path
                && current.runs == found.runs
                && (current.owner == found.owner || lookup.agent.is_list_only())
        });
        if same_target {
            let mut needs_poll = false;
            if let Some(current) = self.panes.get_mut(&pane_id) {
                let rebound = current.owner != found.owner || current.started != found.started;
                current.resolved_at = now_ms;
                current.pane = lookup.pane;
                current.started = found.started.or(current.started);
                current.owner = found.owner;
                if rebound && lookup.agent.is_list_only() {
                    if current.before_replay.is_some() {
                        current.before_replay = Some(Vec::new());
                        current.running = 0;
                        current.told = None;
                    }
                    needs_poll = true;
                }
            }
            if needs_poll {
                self.poll(Some(&pane_id), now_ms);
            }
            return None;
        }

        if self.panes.contains_key(&pane_id) {
            self.events.push(AgentTaskEvent::Reset {
                pane_id: pane_id.clone(),
                agent: lookup.agent,
            });
        }
        self.panes.insert(
            pane_id.clone(),
            Tracked {
                pane: lookup.pane,
                agent: lookup.agent,
                path: found.path,
                started: found.started,
                owner: found.owner,
                runs: found.runs,
                resolved_at: now_ms,
                ino: None,
                offset: 0,
                pending_bytes: Vec::new(),
                partial: String::new(),
                state: SessionTasks::default(),
                told: None,
                running: 0,
                before_replay: None,
            },
        );
        self.poll(Some(&pane_id), now_ms);
        None
    }

    /// Synchronous convenience wrapper around [`Self::begin_track`] + [`Self::finish_track`].
    pub fn track_with<F>(
        &mut self,
        reported: &HerdrPane,
        spaced: bool,
        now_ms: i64,
        resolve: &mut F,
    ) where
        F: FnMut(&HerdrPane, TaskAgent) -> Option<ResolvedAgentTasks>,
    {
        let mut step = self.begin_track(reported, spaced, now_ms);
        while let TrackStart::Resolve(lookup) = step {
            let found = resolve(&lookup.pane, lookup.agent);
            match self.finish_track(lookup, found, now_ms) {
                Some(next) => step = next,
                None => break,
            }
        }
    }

    /// Synchronous convenience wrapper around [`Self::prune_absent`] + [`Self::track_with`] for
    /// all panes in a snapshot (`refresh` in TS).
    pub fn refresh_with<F>(&mut self, panes: &[HerdrPane], now_ms: i64, resolve: &mut F)
    where
        F: FnMut(&HerdrPane, TaskAgent) -> Option<ResolvedAgentTasks>,
    {
        if self.stopped {
            return;
        }
        self.prune_absent(panes);
        for pane in panes {
            self.track_with(pane, true, now_ms, resolve);
        }
    }

    /// Polls all tracked panes (or only `only`) and emits change events (`poll` in TS).
    ///
    /// Any pane needing an asynchronous re-lookup (uncapped timer or prior failed lookup past
    /// `RESOLVE_MS`) is queued into [`Self::take_pending_retracks`].
    pub fn poll(&mut self, only: Option<&str>, now_ms: i64) {
        let pane_ids: Vec<String> = match only {
            Some(id) => {
                if self.panes.contains_key(id) {
                    vec![id.to_owned()]
                } else {
                    Vec::new()
                }
            }
            None => self.panes.keys().cloned().collect(),
        };

        for pane_id in pane_ids {
            let Some(tracked) = self.panes.get_mut(&pane_id) else {
                continue;
            };
            read_on(tracked, &mut self.pi_provider, now_ms);
            if tracked.before_replay.is_some() {
                continue;
            }
            let slack = if matches!(tracked.agent, TaskAgent::Agy | TaskAgent::Pi) {
                START_SLACK_MS
            } else {
                0
            };
            let count = task_count(&tracked.state, tracked.started, now_ms, slack);
            let needs_retrack = (!count.capped || self.failed.contains_key(&pane_id))
                && now_ms - tracked.resolved_at >= RESOLVE_MS
                && !self.resolving.contains_key(&pane_id);
            if needs_retrack {
                self.pending_retracks.push(tracked.pane.clone());
            }
            let prompt_str = match count.prompt_at {
                Some(p) => p.to_string(),
                None => "null".to_owned(),
            };
            let told = format!(
                "{}:{}:{}:{}",
                count.running, count.turn_running, prompt_str, count.capped
            );
            if tracked.told.as_deref() == Some(told.as_str()) {
                continue;
            }
            let baseline = tracked.told.is_none();
            tracked.told = Some(told);
            tracked.running = count.running;
            self.events.push(AgentTaskEvent::Change {
                pane_id,
                count,
                baseline,
                agent: tracked.agent,
            });
        }
    }

    /// Polls and immediately executes any queued re-lookups synchronously using `resolve`.
    pub fn poll_with<F>(&mut self, only: Option<&str>, now_ms: i64, resolve: &mut F)
    where
        F: FnMut(&HerdrPane, TaskAgent) -> Option<ResolvedAgentTasks>,
    {
        self.poll(only, now_ms);
        let retracks = self.take_pending_retracks();
        for pane in retracks {
            self.track_with(&pane, false, now_ms, resolve);
        }
    }

    fn end_lifetime(&mut self, pane_id: &str) {
        if self.resolving.contains_key(pane_id) {
            let next = self.lifetimes.get(pane_id).copied().unwrap_or(0) + 1;
            self.lifetimes.insert(pane_id.to_owned(), next);
        } else {
            self.lifetimes.shift_remove(pane_id);
        }
    }

    fn miss_at(&self, pane_id: &str, agent: TaskAgent, session: Option<&str>) -> Option<i64> {
        let misses = self.failed.get(pane_id)?;
        if misses.agent != agent {
            return None;
        }
        misses.at.get(&session.map(str::to_owned)).copied()
    }

    fn failed_lately(
        &self,
        pane_id: &str,
        agent: TaskAgent,
        session: Option<&str>,
        now_ms: i64,
    ) -> bool {
        self.miss_at(pane_id, agent, session)
            .is_some_and(|at| now_ms - at < RETRY_MS)
    }

    fn miss(&mut self, pane_id: &str, agent: TaskAgent, session: Option<String>, now_ms: i64) {
        if let Some(misses) = self.failed.get_mut(pane_id)
            && misses.agent == agent
        {
            misses.at.insert(session, now_ms);
            return;
        }
        let mut at = IndexMap::new();
        at.insert(session, now_ms);
        self.failed
            .insert(pane_id.to_owned(), FailedMisses { agent, at });
    }

    fn let_go(&mut self, pane_id: &str) {
        self.end_lifetime(pane_id);
        if let Some(tracked) = self.panes.shift_remove(pane_id)
            && tracked.told.is_some()
        {
            self.events.push(AgentTaskEvent::Change {
                pane_id: pane_id.to_owned(),
                count: TaskCount {
                    running: 0,
                    turn_running: 0,
                    prompt_at: None,
                    capped: true,
                },
                baseline: true,
                agent: tracked.agent,
            });
        }
    }
}

/// Helper to build an ended/running [`OmoTask`] status (re-exported for callers).
pub type AgentOmoTask = OmoTask;
pub type AgentTaskStatusKind = TaskStatus;
