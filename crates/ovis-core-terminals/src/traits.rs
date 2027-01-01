//! Injectable traits for clock, process probing, command execution, timers,
//! conversation watching, and stream compression.

use std::collections::BTreeMap;

use crate::error::{Fault, TerminalError};
use crate::output::ZstdCompressor;
use crate::protocol::{ClientId, EndReason, Geometry, PaneId, SessionSnapshot};

/// Injectable monotonic/wall clock returning milliseconds since epoch.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Deterministic in-memory virtual clock for tests and differential testing.
#[derive(Debug, Clone)]
pub struct VirtualClock {
    now_ms: u64,
}

impl VirtualClock {
    #[must_use]
    pub const fn new(start_ms: u64) -> Self {
        Self { now_ms: start_ms }
    }

    pub fn set(&mut self, ms: u64) {
        self.now_ms = ms;
    }

    pub fn advance(&mut self, delta_ms: u64) -> u64 {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
        self.now_ms
    }
}

impl Clock for VirtualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }
}

/// Unique identifier for a scheduled timer.
pub type TimerId = u64;

/// Kind of timer scheduled by the terminal registry or attach process state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerKind {
    /// Initial hold timer (`holdTimer` -> `holdEnded` / `took`).
    AttachHold { pane_id: PaneId, session_id: u64 },
    /// Bounded wait for takeover diagnostic exit (`tailTimer` -> `flushTail`).
    OutputTail { pane_id: PaneId, session_id: u64 },
    /// Post-early-release refusal line guard (`guardTimer` -> `flushGuard`).
    RefusalGuard { pane_id: PaneId, session_id: u64 },
    /// Retry timer after read-race or `attach_held` (`attachment.retry`).
    AttachRetry { pane_id: PaneId },
    /// Relookup timer after attach exit (`attachment.relookup`).
    AttachRelookup { pane_id: PaneId },
    /// Recovery stability window timer (`attachment.recovery`).
    RecoveryClear { pane_id: PaneId, session_id: u64 },
    /// Coalesced SIGWINCH repaint timer (`attachment.repaint`).
    Repaint { pane_id: PaneId },
    /// herdr-core initial paint batch deadline (`AttachBatch.deadline`).
    CoreBatchDeadline { pane_id: PaneId, session_id: u64 },
    /// herdr-core live stream coalesce timer (`AttachBatch.gathering`).
    CoreBatchGather { pane_id: PaneId, session_id: u64 },
    /// Windows fit retry timer (`a.retry` on mirror attachment).
    FitRetry { pane_id: PaneId },
}

/// Deterministic in-memory timer queue driven by virtual time advances.
#[derive(Debug, Default, Clone)]
pub struct TimerQueue {
    next_id: TimerId,
    entries: BTreeMap<TimerId, (u64, TimerKind)>,
}

impl TimerQueue {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Schedules a timer to fire at `fire_at_ms`.
    pub fn schedule(&mut self, fire_at_ms: u64, kind: TimerKind) -> TimerId {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.entries.insert(id, (fire_at_ms, kind));
        id
    }

    /// Cancels a previously scheduled timer by ID.
    pub fn cancel(&mut self, id: Option<TimerId>) {
        if let Some(tid) = id {
            self.entries.remove(&tid);
        }
    }

    /// Cancels all timers associated with `pane_id`.
    pub fn cancel_for_pane(&mut self, pane_id: &str) {
        self.entries.retain(|_, (_, kind)| match kind {
            TimerKind::AttachHold { pane_id: p, .. }
            | TimerKind::OutputTail { pane_id: p, .. }
            | TimerKind::RefusalGuard { pane_id: p, .. }
            | TimerKind::AttachRetry { pane_id: p }
            | TimerKind::AttachRelookup { pane_id: p }
            | TimerKind::RecoveryClear { pane_id: p, .. }
            | TimerKind::Repaint { pane_id: p }
            | TimerKind::CoreBatchDeadline { pane_id: p, .. }
            | TimerKind::CoreBatchGather { pane_id: p, .. }
            | TimerKind::FitRetry { pane_id: p } => p != pane_id,
        });
    }

    /// Returns the number of currently active timers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no timers are scheduled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Pops the earliest timer due at or before `now_ms` (breaking ties by `TimerId`).
    pub fn pop_due(&mut self, now_ms: u64) -> Option<(TimerId, u64, TimerKind)> {
        let best = self
            .entries
            .iter()
            .filter(|(_, (fire_at, _))| *fire_at <= now_ms)
            .min_by_key(|(id, (fire_at, _))| (*fire_at, **id))
            .map(|(id, (fire_at, _))| (*id, *fire_at));
        let (id, fire_at) = best?;
        let (_, kind) = self.entries.remove(&id)?;
        Some((id, fire_at, kind))
    }
}

/// Configuration for the pruned 9-engine conversation monitor.
///
/// Only paths belonging to the 9 supported engines (`agy`, `claude`, `codex`,
/// `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`) are retained; unsupported
/// engine options (`devinDbPath`, `hermesHome`, `museData`) are pruned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationMonitorConfig {
    pub codex_home: Option<String>,
    pub opencode_db: Option<String>,
    pub grok_home: Option<String>,
}

/// Injectable probe for herdr/hc runtime discovery, executable resolution, and session snapshots.
pub trait ProcessProbe: Send {
    /// Checks whether direct `terminal attach` is supported (when `false`, falls back to mirror mode).
    fn terminal_attach_supported(&mut self) -> Result<bool, TerminalError>;

    /// Fetches the current herdr session snapshot (`sessionSnapshot`).
    fn session_snapshot(
        &mut self,
        timeout_ms: Option<u64>,
    ) -> Result<SessionSnapshot, TerminalError>;

    /// Resolves whether `command` is executable on `path_env` / `cwd` (`Bun.which`).
    fn which(
        &mut self,
        command: &str,
        path_env: &str,
        cwd: &str,
    ) -> Result<Option<String>, TerminalError>;

    /// Checks whether a native Windows control binary is available for `socket`.
    fn native_control(&mut self, socket: &str) -> Result<Option<String>, TerminalError>;

    /// Returns `true` when the active runtime capability uses herdr-core (`capabilities().attach === "hc"`).
    fn is_core_runtime(&self) -> bool;

    /// Returns `true` when running on Windows (`process.platform === "win32"`).
    fn is_windows(&self) -> bool {
        false
    }

    /// Returns the configured herdr CLI binary name/path (`OVIS_HERDR_BIN || "herdr"`).
    fn herdr_bin(&self) -> String {
        "herdr".to_string()
    }

    /// Returns the configured hc CLI binary name/path (`hcBin()`).
    fn hc_bin(&self) -> String {
        "hc".to_string()
    }

    /// Returns the validated herdr socket path (`checkedHerdrSocket(herdrSocketPath())`).
    fn herdr_socket_path(&self) -> Result<String, TerminalError> {
        Ok("/tmp/herdr.sock".to_string())
    }

    /// Returns the `PATH` and `HOME` strings used for executable lookup.
    fn lookup_env(&self) -> (String, String) {
        ("/usr/local/bin:/usr/bin".to_string(), "/".to_string())
    }
}

/// Descriptor for a spawned PTY attach command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySpawnSpec {
    pub pane_id: PaneId,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    pub leave_chord: Option<String>,
}

/// Descriptor for a spawned herdr-core attach channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreSpawnSpec {
    pub pane_id: PaneId,
    pub terminal_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Descriptor for a spawned mirror session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSpawnSpec {
    pub pane_id: PaneId,
    pub terminal_id: String,
    pub cols: u16,
    pub rows: u16,
}

/// Descriptor for a spawned Windows native control session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsControlSpec {
    pub pane_id: PaneId,
    pub command: String,
    pub socket: String,
    pub target: String,
    pub takeover: bool,
    pub cols: u16,
    pub rows: u16,
}

/// Commands issued to a running session handle (recorded by test doubles or forwarded to real transports).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Write { data: String, automatic: bool },
    Resize(Geometry),
    Winch,
    Pause,
    Resume,
    Leave,
    Kill,
    Poke,
    SuspendScreen(bool),
}

/// Injectable command runner for spawning and controlling PTY, Core, Mirror, and WindowsControl sessions.
pub trait CommandRunner: Send {
    /// Spawns a PTY attach process; returns a unique session ID.
    fn spawn_pty(&mut self, spec: PtySpawnSpec) -> Result<u64, TerminalError>;

    /// Opens a herdr-core attach channel; returns a unique session ID.
    fn spawn_core(&mut self, spec: CoreSpawnSpec) -> Result<u64, TerminalError>;

    /// Starts a mirror polling session; returns a unique session ID.
    fn spawn_mirror(&mut self, spec: MirrorSpawnSpec) -> Result<u64, TerminalError>;

    /// Starts a WindowsControl session; returns a unique session ID.
    fn spawn_windows_control(&mut self, spec: WindowsControlSpec) -> Result<u64, TerminalError>;

    /// Dispatches a control command to an existing session.
    /// Returns `true` if accepted (relevant for `Write`).
    fn control(&mut self, session_id: u64, cmd: SessionCommand) -> Result<bool, TerminalError>;

    /// Reads visible pane text for a mirror session (`paneRead`).
    fn pane_read(&mut self, pane_id: &str) -> Result<String, TerminalError>;

    /// Sends text directly to a pane (`paneSendText`).
    fn pane_send_text(&mut self, pane_id: &str, data: &str) -> Result<(), TerminalError>;

    /// Creates a new stream compressor when a client negotiates `compress: "zstd"`.
    fn create_zstd(&mut self) -> Option<Box<dyn ZstdCompressor>> {
        None
    }
}

/// Injectable conversation watcher (`ConversationMonitor` abstraction).
pub trait ConversationWatcher: Send {
    fn watch(&mut self, pane_id: &str);
    fn unwatch(&mut self, pane_id: &str);
    fn stop(&mut self);
}

/// Injectable registry lifecycle callbacks.
pub trait RegistryCallbacks: Send {
    fn hold_pending(&mut self, client_id: &ClientId, pane_id: Option<&str>);
    fn hold_pending_pane(&mut self, pane_id: &str, fault: &Fault);
    fn attached(&mut self, client_id: &ClientId, pane_id: &str);
    fn transcript_changed(&mut self, pane_id: &str);
    fn input_ready(&mut self, pane_id: &str);
    fn end(&mut self, client_id: &ClientId, reason: EndReason);
}

/// Default no-op conversation watcher recording watched panes in memory.
#[derive(Debug, Default)]
pub struct MemoryConversationWatcher {
    pub config: ConversationMonitorConfig,
    pub watched: Vec<String>,
    pub stopped: bool,
}

impl MemoryConversationWatcher {
    #[must_use]
    pub fn new(config: ConversationMonitorConfig) -> Self {
        Self {
            config,
            watched: Vec::new(),
            stopped: false,
        }
    }
}

impl ConversationWatcher for MemoryConversationWatcher {
    fn watch(&mut self, pane_id: &str) {
        if !self.watched.iter().any(|p| p == pane_id) {
            self.watched.push(pane_id.to_string());
        }
    }

    fn unwatch(&mut self, pane_id: &str) {
        self.watched.retain(|p| p != pane_id);
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.watched.clear();
    }
}

/// Default recording callbacks for deterministic testing.
#[derive(Debug, Default)]
pub struct RecordingCallbacks {
    pub held_pending: Vec<(ClientId, Option<PaneId>)>,
    pub held_pending_panes: Vec<(PaneId, Fault)>,
    pub attached_events: Vec<(ClientId, PaneId)>,
    pub transcript_changes: Vec<PaneId>,
    pub input_ready_panes: Vec<PaneId>,
    pub ended_clients: Vec<(ClientId, EndReason)>,
}

impl RegistryCallbacks for RecordingCallbacks {
    fn hold_pending(&mut self, client_id: &ClientId, pane_id: Option<&str>) {
        self.held_pending
            .push((client_id.clone(), pane_id.map(str::to_string)));
    }

    fn hold_pending_pane(&mut self, pane_id: &str, fault: &Fault) {
        self.held_pending_panes
            .push((pane_id.to_string(), fault.clone()));
    }

    fn attached(&mut self, client_id: &ClientId, pane_id: &str) {
        self.attached_events
            .push((client_id.clone(), pane_id.to_string()));
    }

    fn transcript_changed(&mut self, pane_id: &str) {
        self.transcript_changes.push(pane_id.to_string());
    }

    fn input_ready(&mut self, pane_id: &str) {
        self.input_ready_panes.push(pane_id.to_string());
    }

    fn end(&mut self, client_id: &ClientId, reason: EndReason) {
        self.ended_clients.push((client_id.clone(), reason));
    }
}
