//! Injectable runtime traits and options for `ovis-herdr-adapter-core`.
//!
//! All external interactions (`hc` RPC, filesystem, git, process tables, clock, ACP registry,
//! OpenCode session store hooks, and ID generation) are abstracted behind traits so tests and
//! Crate 2 (`ovis-herdr-adapter-events`) run 100% deterministically offline.

use std::sync::atomic::{AtomicU64, Ordering};

use indexmap::IndexMap;
use ovis_agent_rules::agent_identity::UntitledShown;
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner, EnvMap};
use ovis_herdr_env::error::CommandError;
use ovis_herdr_layout::layout_ops::{
    new_layout_id, DocValue, HcClient as LayoutHcClient, HelloInfo as LayoutHelloInfo,
    RunTerminalParams,
};
use ovis_herdr_layout::types::{HcTerminal, JobProcess, LogoutWarning};
use ovis_herdr_layout::LayoutError;
use ovis_workspace_readers::shell_agent::ProcessRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::HcError;
use crate::protocol::AcpRegistry;
use crate::seen_label::SeenHcClient;

/// Core identity returned inside `hc.hello()`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCoreInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

/// Handshake metadata returned by [`AdapterHcClient::hello`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterHelloInfo {
    pub version: String,
    #[serde(default)]
    pub core: AdapterCoreInfo,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logout_warning: Option<LogoutWarning>,
}

impl AdapterHelloInfo {
    /// Converts into `ovis-herdr-layout`'s `HelloInfo`.
    #[must_use]
    pub fn to_layout_hello(&self) -> LayoutHelloInfo {
        LayoutHelloInfo {
            version: self.version.clone(),
            methods: self.methods.clone(),
            logout_warning: self.logout_warning.clone(),
        }
    }
}

/// Response from `terminal.read`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalReadResult {
    pub text: String,
    pub complete: bool,
}

/// Result of a watch-only `terminal.attach` first paint (`watchedPaint`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedPaint {
    pub paint: Option<String>,
    pub rows: u32,
}

/// Result of `machine.exec` on a remote core.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineExecResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Stop options for [`HerdrCoreAdapter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopOptions {
    pub drain: bool,
}

/// Handle to a running herdr-core adapter (`HerdrCoreAdapter`).
pub trait HerdrCoreAdapter {
    /// Listening socket address (Unix socket path or Windows named pipe).
    fn socket_path(&self) -> &str;

    /// Stops the adapter, optionally draining pending OpenCode session label writes.
    fn stop(&mut self, options: StopOptions);
}

/// Observer notified of each terminal's turn and labels as events arrive (`SeenObserver`).
pub type SeenObserver<'a> = &'a mut dyn FnMut(&str, u64, &IndexMap<String, String>);

/// Full `hc` RPC client abstraction required by `create_answers` and `SeenMarker`.
pub trait AdapterHcClient {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError>;
    fn doc_get(&self, name: &str) -> Result<DocValue, HcError>;
    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), HcError>;
    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, HcError>;
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError>;
    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError>;
    fn terminal_kill(&self, terminal: &str) -> Result<(), HcError>;
    fn terminal_rm(&self, terminal: &str) -> Result<(), HcError>;
    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, HcError>;
    fn terminal_read(&self, terminal: &str, lines: u64) -> Result<TerminalReadResult, HcError>;
    fn terminal_keys(&self, terminal: &str, keys: &[String]) -> Result<(), HcError>;
    fn terminal_send(
        &self,
        terminal: &str,
        text: &str,
        force: bool,
        draft_hold_ms: u64,
    ) -> Result<(), HcError>;
    fn terminal_attach_write(
        &self,
        terminal: &str,
        cols: u32,
        rows: u32,
        bytes: &str,
        automatic: bool,
    ) -> Result<(), HcError>;
    fn terminal_attach_paint(
        &self,
        terminal: &str,
        cols: u32,
        rows: u32,
        history: u32,
        timeout_ms: u64,
    ) -> Result<WatchedPaint, HcError>;
    fn machine_exec(
        &self,
        argv: &[String],
        env: &IndexMap<String, String>,
        timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError>;
    fn server_status(&self) -> Result<Value, HcError> {
        Err(HcError::reply(
            "unknown_method",
            "server.status not implemented",
        ))
    }
}

impl<T: AdapterHcClient + ?Sized> SeenHcClient for T {
    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        AdapterHcClient::terminal_get(self, terminal)
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        AdapterHcClient::terminal_label(self, terminal, labels)
    }
}

/// Bridge adapting any [`AdapterHcClient`] to `ovis_herdr_layout::layout_ops::HcClient`.
pub struct LayoutHcBridge<'a, H: AdapterHcClient + ?Sized> {
    inner: &'a H,
}

impl<'a, H: AdapterHcClient + ?Sized> LayoutHcBridge<'a, H> {
    #[must_use]
    pub const fn new(inner: &'a H) -> Self {
        Self { inner }
    }
}

fn hc_to_layout_error(err: HcError) -> LayoutError {
    if err.kind == "conflict" {
        LayoutError::conflict(err.message)
    } else {
        LayoutError::core(err.kind, err.message)
    }
}

impl<H: AdapterHcClient + ?Sized> LayoutHcClient for LayoutHcBridge<'_, H> {
    fn hello(&self) -> Result<LayoutHelloInfo, LayoutError> {
        self.inner
            .hello()
            .map(|info| info.to_layout_hello())
            .map_err(hc_to_layout_error)
    }

    fn doc_get(&self, name: &str) -> Result<DocValue, LayoutError> {
        self.inner.doc_get(name).map_err(hc_to_layout_error)
    }

    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), LayoutError> {
        self.inner
            .doc_set(name, value, version)
            .map_err(hc_to_layout_error)
    }

    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, LayoutError> {
        self.inner.terminal_list(all).map_err(hc_to_layout_error)
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), LayoutError> {
        self.inner
            .terminal_label(terminal, labels)
            .map_err(hc_to_layout_error)
    }

    fn terminal_kill(&self, terminal: &str) -> Result<(), LayoutError> {
        self.inner
            .terminal_kill(terminal)
            .map_err(hc_to_layout_error)
    }

    fn terminal_rm(&self, terminal: &str) -> Result<(), LayoutError> {
        self.inner.terminal_rm(terminal).map_err(hc_to_layout_error)
    }

    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, LayoutError> {
        self.inner.terminal_run(params).map_err(hc_to_layout_error)
    }

    fn server_status(&self) -> Result<Value, LayoutError> {
        self.inner.server_status().map_err(hc_to_layout_error)
    }
}

/// Monotonic/wall clock abstraction for TTL caches, timeouts, and polling loops.
pub trait Clock {
    /// Current timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Advances or sleeps for `ms` milliseconds.
    fn sleep_ms(&self, ms: u64);
}

/// Deterministic virtual clock for tests and offline execution.
#[derive(Debug)]
pub struct VirtualClock {
    now: AtomicU64,
}

impl VirtualClock {
    #[must_use]
    pub const fn new(start_ms: u64) -> Self {
        Self {
            now: AtomicU64::new(start_ms),
        }
    }

    pub fn set(&self, ms: u64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) {
        self.now.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Default for VirtualClock {
    fn default() -> Self {
        Self::new(1_000_000)
    }
}

impl Clock for VirtualClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep_ms(&self, ms: u64) {
        self.advance(ms);
    }
}

/// Filesystem probe abstraction for local paths, home directory, symlinks, and git dir identities.
pub trait FsProbe {
    fn exists(&self, path: &str) -> bool;
    fn home_dir(&self) -> String;
    fn real_path(&self, path: &str) -> String;
    fn git_dir_identity(&self, git_dir: &str) -> Option<String>;
}

/// No-op/deterministic filesystem probe for offline tests without touching host disk.
#[derive(Debug, Clone)]
pub struct StubFsProbe {
    pub home: String,
    pub existing: Vec<String>,
}

impl Default for StubFsProbe {
    fn default() -> Self {
        Self {
            home: "/home/user".to_owned(),
            existing: Vec::new(),
        }
    }
}

impl FsProbe for StubFsProbe {
    fn exists(&self, path: &str) -> bool {
        self.existing.iter().any(|p| p == path)
    }

    fn home_dir(&self) -> String {
        self.home.clone()
    }

    fn real_path(&self, path: &str) -> String {
        path.to_owned()
    }

    fn git_dir_identity(&self, _git_dir: &str) -> Option<String> {
        None
    }
}

/// Process table & foreground job probe abstraction.
pub trait ProcessProbe {
    /// Returns the Windows process table rows (empty vector if unreadable).
    fn windows_process_table(&self, timeout_ms: u64) -> Vec<ProcessRow>;

    /// Returns child processes in the foreground job below `pid`.
    fn job_processes_below(&self, pid: i64) -> Option<Vec<JobProcess>>;
}

/// Default empty process probe for offline execution.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopProcessProbe;

impl ProcessProbe for NoopProcessProbe {
    fn windows_process_table(&self, _timeout_ms: u64) -> Vec<ProcessRow> {
        Vec::new()
    }

    fn job_processes_below(&self, _pid: i64) -> Option<Vec<JobProcess>> {
        None
    }
}

/// Hooks into the OpenCode session store (`opencodeTitled` / `opencodeRoots`).
pub trait OpenCodeHooks {
    /// Returns OpenCode session IDs whose title matches `terminal_title`.
    fn titled(&self, terminal_title: &str) -> Vec<String>;

    /// Returns top-level OpenCode sessions in order with their `untitled` flag.
    fn roots(&self, ids: &[String], pid: Option<i64>) -> Option<Vec<UntitledShown>>;
}

/// Default no-op OpenCode hooks.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopOpenCodeHooks;

impl OpenCodeHooks for NoopOpenCodeHooks {
    fn titled(&self, _terminal_title: &str) -> Vec<String> {
        Vec::new()
    }

    fn roots(&self, _ids: &[String], _pid: Option<i64>) -> Option<Vec<UntitledShown>> {
        None
    }
}

/// Deterministic or random ID generator for new workspace/tab IDs.
pub trait IdGenerator {
    fn next_id(&self) -> String;
}

/// Default layout ID generator delegating to `ovis_herdr_layout::layout_ops::new_layout_id`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultIdGenerator;

impl IdGenerator for DefaultIdGenerator {
    fn next_id(&self) -> String {
        new_layout_id()
    }
}

/// Default no-op command runner returning a spawn failure (used when no git runner is configured).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCommandRunner;

impl CommandRunner for NoopCommandRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        Err(CommandError::SpawnFailed {
            program: "git".to_owned(),
            message: "no git runner configured".to_owned(),
        })
    }
}

/// Configuration options for the adapter (`AdapterOptions`).
#[derive(Debug, Clone)]
pub struct AdapterOptions {
    pub other_machine: bool,
    pub platform: String,
    pub terminal_env: Option<IndexMap<String, String>>,
    pub base_git_env: EnvMap,
}

impl Default for AdapterOptions {
    fn default() -> Self {
        Self {
            other_machine: false,
            platform: current_node_platform().to_owned(),
            terminal_env: None,
            base_git_env: EnvMap::new(),
        }
    }
}

/// Returns the Node.js-compatible `process.platform` string for the current compile target.
#[must_use]
pub const fn current_node_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

/// Bundled injectable dependencies for [`crate::answers::AdapterCore`].
pub struct AdapterDeps<'a> {
    pub clock: &'a dyn Clock,
    pub fs: &'a dyn FsProbe,
    pub processes: &'a dyn ProcessProbe,
    pub git_runner: &'a dyn CommandRunner,
    pub acp: Option<&'a dyn AcpRegistry>,
    pub opencode: Option<&'a dyn OpenCodeHooks>,
    pub id_gen: &'a dyn IdGenerator,
}
