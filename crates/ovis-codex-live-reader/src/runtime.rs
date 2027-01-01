//! Runtime environment traits, process/pane discovery, and Codex home resolution.
//!
//! Port of `processCodexHome`, `certainProcessCodexHome`, `paneCodexHome`,
//! `paneCodexHomePlaced`, `windowsShellCodex`, `paneCodexProcess`, `codexProcessesOf`,
//! `codexAgentInfo`, and held-file inspection helpers from `ovis/server/codex.ts`.

use crate::error::{CodexLiveReaderError, Result};
use crate::executable::{CodexConversationMode, env_entry, is_codex_executable};
use indexmap::IndexMap;
use ovis_claude_store::{LaunchedProcess, ProcessRow, descendant_processes};
use ovis_codex_rollout_parser::{codex_home_in_ps_line, codex_rollout_path, default_codex_home};
use ovis_codex_session_store::{CodexThreadStore, MemoryCodexThreadStore};
use ovis_herdr_client::{HerdrError, PaneProcessInfo};
use ovis_pane_state::{AgentSessionInfo, HerdrPane};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// TTL for cached `processCodexHome` lookups (30 seconds, matching `PROCESS_HOME_TTL_MS`).
pub const PROCESS_HOME_TTL_MS: u64 = 30_000;
/// Maximum entries kept in [`ProcessHomeCache`].
pub const PROCESS_HOME_CACHE_LIMIT: usize = 256;
/// Maximum file descriptors inspected per process in `/proc/<pid>/fd`.
pub const MAX_PROC_FD_SCAN: usize = 512;

/// Target platform model used for platform-dependent process discovery branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimePlatform {
    /// Linux (`/proc/<pid>/environ`, `/proc/<pid>/cmdline`, `/proc/<pid>/fd`, `/proc/locks`).
    Linux,
    /// macOS (`ps -E`, `lsof -FfnDi`).
    Darwin,
    /// Windows (process table descendants, Restart Manager held files).
    Win32,
}

impl RuntimePlatform {
    /// Returns the host platform at compile time.
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Darwin
        }
        #[cfg(target_os = "windows")]
        {
            Self::Win32
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }

    /// Returns the Node.js `process.platform` string (`"linux"`, `"darwin"`, or `"win32"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Darwin => "darwin",
            Self::Win32 => "win32",
        }
    }
}

/// A discovered Codex process attached to a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexProcess {
    /// Operating system process ID.
    pub pid: u64,
    /// Command-line arguments, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Classified conversation mode (primarily populated for tmux/kiro nested probes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv_state: Option<CodexConversationMode>,
    /// Verified process/chain birth identity (used for `tmux:` and `kiro:` process keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
}

/// Result of [`codex_processes_of`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexProcessesResult {
    /// Discovered Codex processes in foreground/discovery order.
    pub list: Vec<CodexProcess>,
    /// Canonical identity key for process-set comparison (sorted PIDs, `tmux:<id>`, or `kiro:<id>`).
    pub key: String,
}

/// Normalized pane/agent metadata returned by `codex_agent_info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAgentInfo {
    /// Resolved agent name when known (e.g. `"codex"`).
    pub agent: Option<String>,
    /// Reported agent session hint, if valid for Codex.
    pub agent_session: Option<AgentSessionInfo>,
    /// Raw terminal title.
    pub terminal_title: Option<String>,
    /// Stripped terminal title.
    pub terminal_title_stripped: Option<String>,
    /// Pane working directory.
    pub cwd: Option<String>,
    /// Foreground process working directory.
    pub foreground_cwd: Option<String>,
    /// True when the pane runs inside a nested terminal wrapper (e.g. Kiro).
    pub nested_terminal: bool,
    /// True when `agent_get` returned `agent_not_found` and metadata fell back to `pane_get`.
    pub unlabelled: bool,
    /// Process info read during `codex_agent_info`: `Some(info)` when the RPC succeeded, `None` on failure.
    pub process_read: Option<Option<PaneProcessInfo>>,
}

/// Result of scanning open rollout descriptors for a set of Codex processes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRollouts {
    /// Canonical rollout paths currently held open.
    pub open: Vec<String>,
    /// Proven `dev:ino` file identities for unambiguously held rollouts.
    pub held: IndexMap<String, String>,
    /// `true` when every descriptor could be inspected without truncation or error.
    pub complete: bool,
}

/// Holder metadata for an active thread writer lock (`heldThreadIds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldThreadHolder {
    /// True if held by a `codex exec` / `codex e` process.
    pub exec: bool,
    /// Timestamp (ms) when the holder loaded the thread.
    pub loaded_at: u64,
}

/// One conversation reported by an Ovis-managed Codex app-server (`servedConversations`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedThread {
    /// Thread UUID reported by the server.
    pub thread_id: String,
    /// Rollout file path reported by the server, if written yet.
    pub path: Option<String>,
    /// True if this thread currently has a turn running.
    #[serde(default)]
    pub running: bool,
}

/// Result of querying an Ovis-managed Codex app-server for a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServedConversationsResult {
    /// Ovis has no connection to a managed app-server for this pane.
    None,
    /// Connected server did not report its conversations (`"unknown"` in TS).
    Unknown,
    /// Connected server reported the exact list of held threads.
    Threads(Vec<ServedThread>),
}

/// Result of querying Windows Restart Manager for a held rollout file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsHeldFileResult {
    /// Held file path.
    pub name: String,
    /// File identity proof string.
    pub id: String,
}

/// Descriptor-level proof of a held rollout file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutDescriptorProof {
    /// Canonical rollout path.
    pub path: String,
    /// Proven `dev:ino` file identity.
    pub identity: String,
    /// Optional server identity (`<pid>:<born>:<peer>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

/// Result of `ownServerRollout` on Linux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnServerRolloutResult {
    /// No app-server belonging to the pane's TUI was proven.
    None,
    /// The pane's own app-server was found, but does not prove a single rollout.
    Unproven,
    /// The pane's own app-server proves exactly one rollout and matching writer lock.
    Proven(RolloutDescriptorProof),
}

/// Result of [`pane_codex_home_placed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCodexHomePlacement {
    /// Resolved `CODEX_HOME` directory path.
    pub home: String,
    /// `true` when explicitly configured or derived from a live Codex process in the pane.
    pub placed: bool,
}

/// Trait abstracting OS process inspection, environment lookup, and held-file probes.
pub trait ProcessProbe {
    /// Returns the runtime platform (`Linux`, `Darwin`, or `Win32`).
    fn platform(&self) -> RuntimePlatform {
        RuntimePlatform::current()
    }

    /// Returns the current wall-clock timestamp in milliseconds since Unix epoch.
    fn now_ms(&self) -> u64;

    /// Returns the default Codex home directory (`$CODEX_HOME` or `~/.codex`).
    fn default_codex_home(&self) -> String {
        default_codex_home().to_string_lossy().into_owned()
    }

    /// Checks whether `path` is an existing directory.
    fn is_directory(&self, path: &str) -> bool {
        Path::new(path).is_absolute() && fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
    }

    /// Reads NUL-split `/proc/<pid>/environ` entries on Linux.
    fn read_linux_environ(&self, _pid: u64) -> Option<Vec<String>> {
        None
    }

    /// Reads `ps -E -ww -p <pid> -o command=` output on macOS.
    fn ps_environment_line(&self, _pid: u64) -> Option<String> {
        None
    }

    /// Reads NUL-split `/proc/<pid>/cmdline` entries on Linux.
    fn read_linux_cmdline(&self, _pid: u64) -> Option<Vec<String>> {
        None
    }

    /// Infers a Linux process's `CODEX_HOME` from its open `state_5.sqlite` or writer lock.
    fn open_process_codex_home(&self, _pid: u64) -> Option<String> {
        None
    }

    /// Returns a snapshot of the Windows process table (`recentProcessTable`).
    fn recent_process_table(&self) -> Vec<ProcessRow> {
        Vec::new()
    }

    /// Returns the exact process start time in ms if known (`processStartedAt`).
    fn process_started_at(&self, _pid: u64) -> Option<u64> {
        None
    }

    /// Returns a conservative lower bound on process start time in ms (`processStartLowerBound`).
    fn process_start_lower_bound(&self, _pid: u64) -> Option<u64> {
        None
    }

    /// Returns a conservative upper bound on process start time in ms (`processStartUpperBound`).
    fn process_start_upper_bound(&self, _pid: u64) -> Option<u64> {
        None
    }

    /// Scans open rollout file descriptors for `processes` within `home`.
    fn read_held_rollouts(&self, _processes: &[CodexProcess], _home: &str) -> HeldRollouts {
        HeldRollouts {
            open: Vec::new(),
            held: IndexMap::new(),
            complete: true,
        }
    }

    /// Lists thread IDs currently held via writer locks in `home` (`heldThreadIds`).
    fn held_thread_ids(&self, _home: &str) -> Option<IndexMap<String, HeldThreadHolder>> {
        None
    }

    /// Probes for a Linux app-server owned by the pane's TUI (`ownServerRollout`).
    fn own_server_rollout(
        &self,
        _processes: &[CodexProcess],
        _home: &str,
    ) -> OwnServerRolloutResult {
        OwnServerRolloutResult::None
    }

    /// Queries Windows Restart Manager for a rollout file held open by `pids`.
    fn windows_held_file(
        &self,
        _sessions_dir: &str,
        _depth: usize,
        _pids: &[u64],
        _asked_at: u64,
        _pane_id: &str,
    ) -> Option<WindowsHeldFileResult> {
        None
    }

    /// Returns `true` if `info` indicates a tmux wrapper pane.
    fn tmux_wrapper(&self, _info: Option<&PaneProcessInfo>) -> bool {
        false
    }

    /// Resolves the attached Codex process inside a tmux wrapper pane.
    fn tmux_codex_process(&self, _info: Option<&PaneProcessInfo>) -> Option<CodexProcess> {
        None
    }
}

/// Trait abstracting Herdr pane, agent, screen, and session-snapshot RPC calls.
pub trait PaneProbe {
    /// Fetches basic pane metadata (`pane.get`).
    fn pane_get(&self, pane_id: &str) -> std::result::Result<HerdrPane, HerdrError>;

    /// Fetches agent metadata for a pane (`agent.get`).
    fn agent_get(&self, pane_id: &str) -> std::result::Result<HerdrPane, HerdrError>;

    /// Fetches foreground process info for a pane (`pane.process_info`).
    fn pane_process_info(
        &self,
        pane_id: &str,
    ) -> std::result::Result<Option<PaneProcessInfo>, HerdrError>;

    /// Reads recent stripped screen lines from a pane (`pane.read`).
    fn pane_read(
        &self,
        pane_id: &str,
        lines: usize,
        strip_ansi: bool,
    ) -> std::result::Result<String, HerdrError>;

    /// Lists all panes in the current Herdr session (`session.snapshot`).
    fn session_snapshot(&self) -> std::result::Result<Vec<HerdrPane>, HerdrError>;

    /// Returns `(terminal_title, terminal_title_stripped)` for `pane_id`, if reported by Herdr.
    fn pane_titles(&self, _pane_id: &str) -> (Option<String>, Option<String>) {
        (None, None)
    }
}

/// Trait abstracting Ovis-managed Codex app-server conversation queries.
pub trait ServedProbe {
    /// Queries conversations held by the Ovis-managed Codex app-server for `pane_id`.
    fn served_conversations(&self, pane_id: &str, argv: &[String]) -> ServedConversationsResult {
        let _ = (pane_id, argv);
        ServedConversationsResult::None
    }
}

/// Unified runtime environment for Layer 3 live Codex reading.
pub trait CodexLiveEnv: ProcessProbe + PaneProbe + ServedProbe {
    /// Opens a read-only handle to the Codex thread store for `home`.
    fn open_thread_store(&self, home: &str) -> Result<Box<dyn CodexThreadStore>>;
}

/// Cached entry for [`ProcessHomeCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedProcessHome {
    home: Option<String>,
    at_ms: u64,
}

/// Bounded TTL cache mirroring `processHomes` in `ovis/server/codex.ts`.
#[derive(Debug, Default, Clone)]
pub struct ProcessHomeCache {
    entries: IndexMap<String, CachedProcessHome>,
}

impl ProcessHomeCache {
    /// Creates an empty process-home cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Returns the number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Extracts the last `HOME=...` assignment from a macOS `ps -E` line.
#[must_use]
pub fn home_in_ps_line(text: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?:^|\s)HOME=(.*?)(?:\s+[A-Za-z_][A-Za-z0-9_]*=|\s*$)")
            .unwrap_or_else(|_| unreachable!())
    });
    // Because Rust regex lacks lookahead, scan greedily by finding all `HOME=` occurrences
    // and slicing up to the next `\s+[A-Za-z_][A-Za-z0-9_]*=` or trailing whitespace.
    static NEXT_VAR: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\s+[A-Za-z_][A-Za-z0-9_]*=").unwrap_or_else(|_| unreachable!())
    });
    let _ = &*RE;
    let bytes = text.as_bytes();
    let mut last: Option<String> = None;
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("HOME=") {
        let abs = pos + rel;
        let boundary_ok = abs == 0
            || text[..abs]
                .chars()
                .next_back()
                .is_some_and(js_blank::is_js_whitespace);
        if boundary_ok {
            let val_start = abs + "HOME=".len();
            let rest = &text[val_start..];
            let val_end = NEXT_VAR
                .find(rest)
                .map(|m| m.start())
                .unwrap_or_else(|| rest.trim_end_matches(js_blank::is_js_whitespace).len());
            last = Some(rest[..val_end].to_string());
        }
        pos = (abs + 1).min(bytes.len());
    }
    last
}

/// Reads the `CODEX_HOME` directory of a process from its environment (`readProcessCodexHome`).
fn read_process_codex_home(env: &dyn ProcessProbe, pid: u64) -> Option<String> {
    let candidate = match env.platform() {
        RuntimePlatform::Linux => {
            let entries = env.read_linux_environ(pid)?;
            env_entry(&entries, "CODEX_HOME")
        }
        RuntimePlatform::Darwin => {
            let line = env.ps_environment_line(pid).unwrap_or_default();
            codex_home_in_ps_line(&line)
        }
        RuntimePlatform::Win32 => None,
    };
    candidate.filter(|home| env.is_directory(home))
}

/// Resolves the `CODEX_HOME` of a Codex process, caching environment lookups for 30s
/// and falling back to open-file inference on Linux (`processCodexHome` in `codex.ts`).
pub fn process_codex_home(
    env: &dyn ProcessProbe,
    cache: &mut ProcessHomeCache,
    pid: u64,
    argv: &[String],
) -> Option<String> {
    let key = format!("{pid}\0{}", argv.join("\0"));
    let now = env.now_ms();
    if let Some(known) = cache.entries.get(&key)
        && now.saturating_sub(known.at_ms) < PROCESS_HOME_TTL_MS
    {
        return known
            .home
            .clone()
            .or_else(|| env.open_process_codex_home(pid));
    }
    let home = read_process_codex_home(env, pid);
    cache.entries.shift_remove(&key);
    cache.entries.insert(
        key,
        CachedProcessHome {
            home: home.clone(),
            at_ms: now,
        },
    );
    while cache.entries.len() > PROCESS_HOME_CACHE_LIMIT {
        cache.entries.shift_remove_index(0);
    }
    home.or_else(|| env.open_process_codex_home(pid))
}

/// Resolves the store a process's Codex certainly writes to from its environment alone
/// (`certainProcessCodexHome` in `codex.ts`).
pub fn certain_process_codex_home(
    env: &dyn ProcessProbe,
    pid: u64,
    argv: &[String],
) -> Option<String> {
    let (named, home) = match env.platform() {
        RuntimePlatform::Linux => {
            let entries = env.read_linux_environ(pid)?;
            let named = env_entry(&entries, "CODEX_HOME").unwrap_or_default();
            let home = env_entry(&entries, "HOME");
            (Some(named), home)
        }
        RuntimePlatform::Darwin => {
            if argv.iter().any(|w| w.contains("HOME=")) {
                return None;
            }
            let line = env.ps_environment_line(pid)?;
            let named = codex_home_in_ps_line(&line).unwrap_or_default();
            let home = home_in_ps_line(&line);
            (Some(named), home)
        }
        RuntimePlatform::Win32 => (None, None),
    };
    let named = named?;
    if named.is_empty() {
        let home = home?;
        if Path::new(&home).is_absolute() {
            return Some(
                PathBuf::from(home)
                    .join(".codex")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        return None;
    }
    env.is_directory(&named).then_some(named)
}

/// Resolves a pane's `CODEX_HOME` and whether it was explicitly placed by config or a live Codex
/// process (`paneCodexHomePlaced` in `codex.ts`).
pub fn pane_codex_home_placed(
    env: &dyn CodexLiveEnv,
    cache: &mut ProcessHomeCache,
    pane_id: &str,
    configured: Option<&str>,
    known: Option<Option<&PaneProcessInfo>>,
) -> PaneCodexHomePlacement {
    if let Some(cfg) = configured
        && !cfg.is_empty()
    {
        return PaneCodexHomePlacement {
            home: cfg.to_string(),
            placed: true,
        };
    }
    let procs = codex_processes_of(env, pane_id, known);
    if let Some(first) = procs.list.first() {
        let argv = first.argv.as_deref().unwrap_or(&[]);
        let home = process_codex_home(env, cache, first.pid, argv)
            .unwrap_or_else(|| env.default_codex_home());
        return PaneCodexHomePlacement { home, placed: true };
    }
    PaneCodexHomePlacement {
        home: env.default_codex_home(),
        placed: false,
    }
}

/// Resolves a pane's `CODEX_HOME` (`paneCodexHome` in `codex.ts`).
pub fn pane_codex_home(
    env: &dyn CodexLiveEnv,
    cache: &mut ProcessHomeCache,
    pane_id: &str,
    configured: Option<&str>,
) -> String {
    pane_codex_home_placed(env, cache, pane_id, configured, None).home
}

/// Resolves Codex processes descended from a Windows shell PID (`windowsShellCodex` in `codex.ts`).
#[must_use]
pub fn windows_shell_codex(shell_pid: i64, rows: &[ProcessRow]) -> Option<Vec<LaunchedProcess>> {
    if rows.is_empty() {
        return None;
    }
    let list = descendant_processes(rows, shell_pid)
        .into_iter()
        .filter(|entry| entry.pid > 1 && is_codex_executable(&entry.argv))
        .collect();
    Some(list)
}

/// Formats a sorted comma-separated PID key matching `codexProcessesOf`.
fn pid_key(list: &[CodexProcess]) -> String {
    let mut pids: Vec<u64> = list.iter().map(|p| p.pid).collect();
    pids.sort_unstable();
    pids.into_iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Discovers all Codex processes currently running in `pane_id` (`codexProcessesOf` in `codex.ts`).
pub fn codex_processes_of(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    known: Option<Option<&PaneProcessInfo>>,
) -> CodexProcessesResult {
    let fetched: Option<PaneProcessInfo>;
    let process_info: Option<&PaneProcessInfo> = match known {
        Some(k) => k,
        None => {
            fetched = env.pane_process_info(pane_id).ok().flatten();
            fetched.as_ref()
        }
    };

    if env.tmux_wrapper(process_info) {
        return match env.tmux_codex_process(process_info) {
            None => CodexProcessesResult {
                list: Vec::new(),
                key: String::new(),
            },
            Some(attached) => {
                let id = attached.identity.clone().unwrap_or_default();
                CodexProcessesResult {
                    list: vec![attached],
                    key: format!("tmux:{id}"),
                }
            }
        };
    }

    let platform = env.platform();
    let list: Vec<CodexProcess> = process_info
        .map(|info| {
            info.foreground_processes
                .iter()
                .map(|fg| {
                    let argv = match &fg.argv {
                        Some(a) if !a.is_empty() => Some(a.clone()),
                        _ if platform == RuntimePlatform::Linux => env.read_linux_cmdline(fg.pid),
                        other => other.clone(),
                    };
                    CodexProcess {
                        pid: fg.pid,
                        argv,
                        argv_state: None,
                        identity: None,
                    }
                })
                .filter(|proc_entry| proc_entry.argv.as_deref().is_some_and(is_codex_executable))
                .collect()
        })
        .unwrap_or_default();

    if list.is_empty()
        && platform == RuntimePlatform::Win32
        && let Some(shell) = process_info.and_then(|i| i.shell_pid)
        && shell > 1
        && let Ok(shell_i64) = i64::try_from(shell)
    {
        let rows = env.recent_process_table();
        if let Some(descendants) = windows_shell_codex(shell_i64, &rows)
            && !descendants.is_empty()
        {
            let converted: Vec<CodexProcess> = descendants
                .into_iter()
                .filter_map(|d| {
                    u64::try_from(d.pid).ok().map(|pid| CodexProcess {
                        pid,
                        argv: Some(d.argv),
                        argv_state: None,
                        identity: None,
                    })
                })
                .collect();
            let key = pid_key(&converted);
            return CodexProcessesResult {
                list: converted,
                key,
            };
        }
    }

    let key = pid_key(&list);
    CodexProcessesResult { list, key }
}

/// Returns the primary Codex process running in `pane_id`, if any (`paneCodexProcess` in `codex.ts`).
pub fn pane_codex_process(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    known: Option<Option<&PaneProcessInfo>>,
) -> Option<CodexProcess> {
    codex_processes_of(env, pane_id, known)
        .list
        .into_iter()
        .next()
}

/// Fetches pane/agent metadata with `agent_not_found` fallback (`codexAgentInfo` in `codex.ts`).
pub fn codex_agent_info(env: &dyn CodexLiveEnv, pane_id: &str) -> Result<PaneAgentInfo> {
    let (terminal_title, terminal_title_stripped) = env.pane_titles(pane_id);
    match env.agent_get(pane_id) {
        Ok(agent) => {
            let process_read = env.pane_process_info(pane_id).ok();
            Ok(PaneAgentInfo {
                agent: agent.agent,
                agent_session: agent.agent_session,
                terminal_title,
                terminal_title_stripped,
                cwd: agent.cwd,
                foreground_cwd: agent.foreground_cwd,
                nested_terminal: false,
                unlabelled: false,
                process_read,
            })
        }
        Err(err) if err.code == "agent_not_found" => {
            let process_read = env.pane_process_info(pane_id).ok();
            let pane = env.pane_get(pane_id)?;
            let session = pane.agent_session.filter(|s| s.agent == "codex");
            Ok(PaneAgentInfo {
                agent: pane.agent,
                agent_session: session,
                terminal_title,
                terminal_title_stripped,
                cwd: pane.cwd,
                foreground_cwd: pane.foreground_cwd,
                nested_terminal: false,
                unlabelled: true,
                process_read,
            })
        }
        Err(err) => Err(CodexLiveReaderError::from(err)),
    }
}

/// Parses macOS `lsof -nPbw -a -p <pids> -FfnDi` output into [`HeldRollouts`].
#[must_use]
pub fn parse_lsof_held_rollouts(text: &str, home: &str) -> HeldRollouts {
    static NUMBERED_FD: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^f\d+$").unwrap_or_else(|_| unreachable!())
    });

    let mut open_set = BTreeSet::new();
    let mut held: IndexMap<String, String> = IndexMap::new();
    let mut conflicted: HashSet<String> = HashSet::new();

    let mut device: Option<u128> = None;
    let mut inode: Option<u128> = None;
    let mut numbered = false;

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with('f') || line.starts_with('p') {
            device = None;
            inode = None;
            numbered = NUMBERED_FD.is_match(line);
            continue;
        }
        if let Some(rest) = line.strip_prefix('D') {
            device = parse_lsof_uint(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix('i') {
            inode = parse_lsof_uint(rest);
            continue;
        }
        let Some(name) = line.strip_prefix('n') else {
            continue;
        };
        let identity = match (device, inode) {
            (Some(d), Some(i)) => Some(format!("{d}:{i}")),
            _ => None,
        };
        device = None;
        inode = None;
        if !numbered || !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(Some(canonical)) = codex_rollout_path(Path::new(name), Path::new(home)) else {
            continue;
        };
        let path = canonical.to_string_lossy().into_owned();
        open_set.insert(path.clone());
        match identity {
            None => {
                held.shift_remove(&path);
                conflicted.insert(path);
            }
            Some(id) => {
                if conflicted.contains(&path) || held.get(&path).is_some_and(|prev| prev != &id) {
                    held.shift_remove(&path);
                    conflicted.insert(path);
                } else {
                    held.insert(path, id);
                }
            }
        }
    }

    HeldRollouts {
        open: open_set.into_iter().collect(),
        held,
        complete: true,
    }
}

fn parse_lsof_uint(raw: &str) -> Option<u128> {
    let trimmed = js_blank::js_trim(raw);
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u128::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u128>().ok()
    }
}

/// Parses `/proc/locks` and returns the set of inode numbers with an active `FLOCK ... WRITE`
/// held by `server_pid`.
#[must_use]
pub fn parse_proc_locks(table: &str, server_pid: u64) -> HashSet<String> {
    static LOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\d+:\s+FLOCK\s+\S+\s+WRITE\s+(\d+)\s+[0-9a-fA-F]+:[0-9a-fA-F]+:(\d+)\s")
            .unwrap_or_else(|_| unreachable!())
    });

    let mut inodes = HashSet::new();
    for line in table.split('\n') {
        if let Some(caps) = LOCK_RE.captures(line)
            && let (Some(pid_m), Some(ino_m)) = (caps.get(1), caps.get(2))
            && pid_m.as_str().parse::<u64>().ok() == Some(server_pid)
        {
            inodes.insert(ino_m.as_str().to_string());
        }
    }
    inodes
}

/// Deterministic in-memory [`CodexLiveEnv`] implementation for unit tests and diff-testing.
#[derive(Debug, Clone)]
pub struct MockCodexLiveEnv {
    /// Simulated platform.
    pub platform: RuntimePlatform,
    /// Simulated current wall-clock time in ms.
    pub now_ms: u64,
    /// Default `CODEX_HOME`.
    pub default_home: String,
    /// Virtual directories treated as existing (in addition to real filesystem directories).
    pub extra_dirs: HashSet<String>,
    /// Per-PID Linux `/proc/<pid>/environ` entries.
    pub linux_environs: IndexMap<u64, Vec<String>>,
    /// Per-PID macOS `ps -E` command lines.
    pub ps_lines: IndexMap<u64, String>,
    /// Per-PID Linux `/proc/<pid>/cmdline` entries.
    pub linux_cmdlines: IndexMap<u64, Vec<String>>,
    /// Per-PID Linux open-file inferred `CODEX_HOME`.
    pub open_process_homes: IndexMap<u64, String>,
    /// Simulated Windows process table rows.
    pub process_table: Vec<ProcessRow>,
    /// Per-PID exact start timestamps (ms).
    pub started_at: IndexMap<u64, u64>,
    /// Per-PID lower bound start timestamps (ms).
    pub start_lower_bounds: IndexMap<u64, u64>,
    /// Per-PID upper bound start timestamps (ms).
    pub start_upper_bounds: IndexMap<u64, u64>,
    /// Held rollouts keyed by sorted comma-separated PID key (or `"*"` fallback).
    pub held_rollouts: IndexMap<String, HeldRollouts>,
    /// Held thread IDs per `CODEX_HOME`.
    pub held_threads: IndexMap<String, IndexMap<String, HeldThreadHolder>>,
    /// Own-server rollout results keyed by sorted PID key (or `"*"` fallback).
    pub own_server_rollouts: IndexMap<String, OwnServerRolloutResult>,
    /// Windows held file results keyed by `pane_id`.
    pub windows_held_files: IndexMap<String, WindowsHeldFileResult>,
    /// Panes returned by `pane_get`.
    pub panes: IndexMap<String, HerdrPane>,
    /// Agents returned by `agent_get` (missing key => `HerdrError("agent_not_found")`).
    pub agents: IndexMap<String, HerdrPane>,
    /// Process info returned by `pane_process_info`.
    pub process_infos: IndexMap<String, Option<PaneProcessInfo>>,
    /// Panes whose `pane_process_info` call should fail with an error.
    pub process_info_errors: HashSet<String>,
    /// Screen text returned by `pane_read`.
    pub screens: IndexMap<String, String>,
    /// Terminal titles `(terminal_title, terminal_title_stripped)` keyed by `pane_id`.
    pub pane_titles: IndexMap<String, (Option<String>, Option<String>)>,
    /// Session snapshot panes returned by `session_snapshot`.
    pub snapshot_panes: Vec<HerdrPane>,
    /// Served conversations keyed by `pane_id`.
    pub served: IndexMap<String, ServedConversationsResult>,
    /// In-memory thread stores keyed by `CODEX_HOME`.
    pub stores: IndexMap<String, MemoryCodexThreadStore>,
    /// Tmux wrapper pane IDs -> attached Codex process.
    pub tmux_attached: IndexMap<String, Option<CodexProcess>>,
}

impl Default for MockCodexLiveEnv {
    fn default() -> Self {
        Self::new("/tmp/codex-home")
    }
}

impl MockCodexLiveEnv {
    /// Creates an empty mock environment with the given default `CODEX_HOME`.
    #[must_use]
    pub fn new(default_home: impl Into<String>) -> Self {
        Self {
            platform: RuntimePlatform::Linux,
            now_ms: 1_700_000_000_000,
            default_home: default_home.into(),
            extra_dirs: HashSet::new(),
            linux_environs: IndexMap::new(),
            ps_lines: IndexMap::new(),
            linux_cmdlines: IndexMap::new(),
            open_process_homes: IndexMap::new(),
            process_table: Vec::new(),
            started_at: IndexMap::new(),
            start_lower_bounds: IndexMap::new(),
            start_upper_bounds: IndexMap::new(),
            held_rollouts: IndexMap::new(),
            held_threads: IndexMap::new(),
            own_server_rollouts: IndexMap::new(),
            windows_held_files: IndexMap::new(),
            panes: IndexMap::new(),
            agents: IndexMap::new(),
            process_infos: IndexMap::new(),
            process_info_errors: HashSet::new(),
            screens: IndexMap::new(),
            pane_titles: IndexMap::new(),
            snapshot_panes: Vec::new(),
            served: IndexMap::new(),
            stores: IndexMap::new(),
            tmux_attached: IndexMap::new(),
        }
    }

    /// Inserts or replaces a thread store for `home`.
    pub fn insert_store(&mut self, home: impl Into<String>, store: MemoryCodexThreadStore) {
        self.stores.insert(home.into(), store);
    }

    /// Registers a pane in `panes`, `agents`, and `snapshot_panes`.
    pub fn register_codex_pane(&mut self, pane: HerdrPane, process_info: Option<PaneProcessInfo>) {
        let id = pane.pane_id.clone();
        self.panes.insert(id.clone(), pane.clone());
        self.agents.insert(id.clone(), pane.clone());
        self.process_infos.insert(id.clone(), process_info);
        if let Some(existing) = self.snapshot_panes.iter_mut().find(|p| p.pane_id == id) {
            *existing = pane;
        } else {
            self.snapshot_panes.push(pane);
        }
    }
}

impl ProcessProbe for MockCodexLiveEnv {
    fn platform(&self) -> RuntimePlatform {
        self.platform
    }

    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn default_codex_home(&self) -> String {
        self.default_home.clone()
    }

    fn is_directory(&self, path: &str) -> bool {
        if self.extra_dirs.contains(path) {
            return Path::new(path).is_absolute();
        }
        Path::new(path).is_absolute() && fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
    }

    fn read_linux_environ(&self, pid: u64) -> Option<Vec<String>> {
        self.linux_environs.get(&pid).cloned()
    }

    fn ps_environment_line(&self, pid: u64) -> Option<String> {
        self.ps_lines.get(&pid).cloned()
    }

    fn read_linux_cmdline(&self, pid: u64) -> Option<Vec<String>> {
        self.linux_cmdlines.get(&pid).cloned()
    }

    fn open_process_codex_home(&self, pid: u64) -> Option<String> {
        self.open_process_homes.get(&pid).cloned()
    }

    fn recent_process_table(&self) -> Vec<ProcessRow> {
        self.process_table.clone()
    }

    fn process_started_at(&self, pid: u64) -> Option<u64> {
        self.started_at.get(&pid).copied()
    }

    fn process_start_lower_bound(&self, pid: u64) -> Option<u64> {
        self.start_lower_bounds
            .get(&pid)
            .copied()
            .or_else(|| self.started_at.get(&pid).copied())
    }

    fn process_start_upper_bound(&self, pid: u64) -> Option<u64> {
        self.start_upper_bounds
            .get(&pid)
            .copied()
            .or_else(|| self.started_at.get(&pid).copied())
    }

    fn read_held_rollouts(&self, processes: &[CodexProcess], _home: &str) -> HeldRollouts {
        let key = pid_key(processes);
        self.held_rollouts
            .get(&key)
            .or_else(|| self.held_rollouts.get("*"))
            .cloned()
            .unwrap_or(HeldRollouts {
                open: Vec::new(),
                held: IndexMap::new(),
                complete: true,
            })
    }

    fn held_thread_ids(&self, home: &str) -> Option<IndexMap<String, HeldThreadHolder>> {
        self.held_threads.get(home).cloned()
    }

    fn own_server_rollout(
        &self,
        processes: &[CodexProcess],
        _home: &str,
    ) -> OwnServerRolloutResult {
        let key = pid_key(processes);
        self.own_server_rollouts
            .get(&key)
            .or_else(|| self.own_server_rollouts.get("*"))
            .cloned()
            .unwrap_or(OwnServerRolloutResult::None)
    }

    fn windows_held_file(
        &self,
        _sessions_dir: &str,
        _depth: usize,
        _pids: &[u64],
        _asked_at: u64,
        pane_id: &str,
    ) -> Option<WindowsHeldFileResult> {
        self.windows_held_files.get(pane_id).cloned()
    }

    fn tmux_wrapper(&self, info: Option<&PaneProcessInfo>) -> bool {
        info.is_some_and(|i| self.tmux_attached.contains_key(&i.pane_id))
    }

    fn tmux_codex_process(&self, info: Option<&PaneProcessInfo>) -> Option<CodexProcess> {
        info.and_then(|i| self.tmux_attached.get(&i.pane_id).cloned().flatten())
    }
}

impl PaneProbe for MockCodexLiveEnv {
    fn pane_get(&self, pane_id: &str) -> std::result::Result<HerdrPane, HerdrError> {
        self.panes
            .get(pane_id)
            .cloned()
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("unknown pane {pane_id}")))
    }

    fn agent_get(&self, pane_id: &str) -> std::result::Result<HerdrPane, HerdrError> {
        self.agents
            .get(pane_id)
            .cloned()
            .ok_or_else(|| HerdrError::new("agent_not_found", format!("no agent in {pane_id}")))
    }

    fn pane_process_info(
        &self,
        pane_id: &str,
    ) -> std::result::Result<Option<PaneProcessInfo>, HerdrError> {
        if self.process_info_errors.contains(pane_id) {
            return Err(HerdrError::new(
                "process_info_failed",
                format!("process info failed for {pane_id}"),
            ));
        }
        Ok(self.process_infos.get(pane_id).cloned().flatten())
    }

    fn pane_read(
        &self,
        pane_id: &str,
        _lines: usize,
        _strip_ansi: bool,
    ) -> std::result::Result<String, HerdrError> {
        self.screens
            .get(pane_id)
            .cloned()
            .ok_or_else(|| HerdrError::new("pane_not_found", format!("no screen for {pane_id}")))
    }

    fn session_snapshot(&self) -> std::result::Result<Vec<HerdrPane>, HerdrError> {
        Ok(self.snapshot_panes.clone())
    }

    fn pane_titles(&self, pane_id: &str) -> (Option<String>, Option<String>) {
        self.pane_titles
            .get(pane_id)
            .cloned()
            .unwrap_or((None, None))
    }
}

impl ServedProbe for MockCodexLiveEnv {
    fn served_conversations(&self, pane_id: &str, _argv: &[String]) -> ServedConversationsResult {
        self.served
            .get(pane_id)
            .cloned()
            .unwrap_or(ServedConversationsResult::None)
    }
}

impl CodexLiveEnv for MockCodexLiveEnv {
    fn open_thread_store(&self, home: &str) -> Result<Box<dyn CodexThreadStore>> {
        match self.stores.get(home) {
            Some(store) => Ok(Box::new(store.clone())),
            None => Err(CodexLiveReaderError::Io {
                path: PathBuf::from(home)
                    .join("state_5.sqlite")
                    .to_string_lossy()
                    .into_owned(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "codex thread store not found",
                ),
            }),
        }
    }
}
