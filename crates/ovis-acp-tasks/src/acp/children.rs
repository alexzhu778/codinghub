//! Port of `server/acp/children.ts`.
//!
//! Manages ACP child sessions running under `ovis-acp-keeper` in `herdr-core` terminals.
//! All RPC calls (`AcpHc`), keeper binary resolution, process liveness (`ProcessProbe`),
//! socket/session readiness waits, and `KeeperClient` transports are injectable so zero host
//! processes or network connections are required.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use base64::Engine;
use indexmap::IndexMap;
use js_blank::js_trim;
use ovis_core_connections::acp::client::{
    AcpStatus, ConversationDeltaEvent, KeeperClient, KeeperClientOptions, KeeperLiveness,
    KeeperTransport, PlanStep,
};
use ovis_core_connections::clock::Clock;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::acp::keeper_process::{ProcessProbe, keeper_running};
use crate::acp::question_form::has_question_forms;
use crate::error::{
    AcpStartFailed, AcpStartFailedReason, AcpTasksError, AcpUnavailable, AcpUnavailableReason,
};

/// Label placed on each keeper terminal naming its ACP child ID.
pub const ACP_LABEL: &str = "ovis.acp";
/// Label placed on a child terminal when `run_id` is supplied.
pub const RUN_LABEL: &str = "ovis.run";
/// Label placed on a child terminal when its time limit is reached.
pub const LIMIT_LABEL: &str = "ovis.limit";
/// Pane display-name label (`PANE_NAME_LABEL` in `herdr-core/snapshot.ts`).
pub const PANE_NAME_LABEL: &str = "ovis.pane";
/// Tab display-name label (`TAB_NAME_LABEL` in `herdr-core/snapshot.ts`).
pub const TAB_NAME_LABEL: &str = "ovis.tab";
/// Metadata file written inside each child ROOT.
pub const CHILD_FILE: &str = "child.json";
/// Per-child daemon socket filename inside ROOT (no longer than `acp.sock`).
pub const DAEMON_SOCKET: &str = "pa.sock";
/// Maximum socket path byte length (under macOS 104-byte `sun_path` limit).
pub const SOCKET_PATH_MAX: usize = 100;
/// Default wait for `acp.sock` creation (10 s).
pub const SOCKET_MS: u64 = 10_000;
/// Default wait for `initialize` + `session/new` (30 s).
pub const SESSION_MS: u64 = 30_000;
/// Wait for keeper exit after `terminal.kill` (3 s).
pub const KEEPER_END_MS: u64 = 3_000;

/// Per-child daemon descriptor (`OwnDaemon` in `server/agent-tools/harnesses.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnDaemon {
    pub socket_arg: String,
    pub stop: Vec<String>,
    pub socket_env: String,
    pub folder_env: String,
}

/// Environment entry for an MCP server launched by the keeper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerEnv {
    pub name: String,
    pub value: String,
}

/// MCP server descriptor forwarded to `session/new`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<McpServerEnv>,
}

/// Parameters for starting a new ACP child (`AcpStart` in TS).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpStart {
    pub harness: String,
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_pane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_meta: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_options: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<McpServerConfig>>,
    #[serde(default)]
    pub announce_subagents: bool,
    #[serde(default)]
    pub ask_every_time: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_daemon: Option<OwnDaemon>,
}

/// Terminal entry returned by `terminal.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcTerminal {
    pub address: String,
    pub argv: Vec<String>,
    pub labels: IndexMap<String, String>,
    pub state: String,
    #[serde(default)]
    pub parent: Option<String>,
}

/// Parameters passed to `hc.call("terminal.run", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRunParams {
    pub argv: Vec<String>,
    pub cwd: String,
    pub keep: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_parent: Option<bool>,
    pub labels: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, String>>,
}

/// Parameters passed to `hc.call("machine.exec", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineExecParams {
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, String>>,
    pub timeout: u64,
}

/// Result returned by `hc.call("machine.exec", ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineExecResult {
    pub code: i32,
    pub timed_out: bool,
    pub truncated: bool,
    pub stdout: String,
}

/// Injectable `herdr-core` RPC interface (`AcpHc` in TS).
pub trait AcpHc {
    /// Calls `terminal.run` and returns the new terminal address.
    ///
    /// # Errors
    /// Returns an error message if the RPC fails.
    fn terminal_run(&mut self, params: TerminalRunParams) -> Result<String, String>;

    /// Calls `terminal.kill`.
    ///
    /// # Errors
    /// Returns an error message if the RPC fails.
    fn terminal_kill(&mut self, terminal: &str) -> Result<(), String>;

    /// Calls `terminal.list`.
    ///
    /// # Errors
    /// Returns an error message if the RPC fails.
    fn terminal_list(&mut self) -> Result<Vec<HcTerminal>, String>;

    /// Calls `terminal.label`.
    ///
    /// # Errors
    /// Returns an error message if the RPC fails.
    fn terminal_label(
        &mut self,
        terminal: &str,
        labels: IndexMap<String, String>,
    ) -> Result<(), String>;

    /// Calls `machine.exec`.
    ///
    /// # Errors
    /// Returns an error message if the RPC fails.
    fn machine_exec(&mut self, params: MachineExecParams) -> Result<MachineExecResult, String>;
}

/// Runtime capability flags replacing global `capabilities()` / `hcMachine()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpCapabilities {
    pub acp_children: bool,
    pub hc_machine: Option<String>,
}

impl Default for AcpCapabilities {
    fn default() -> Self {
        Self {
            acp_children: true,
            hc_machine: None,
        }
    }
}

/// Parsed contents of `<root>/child.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildInfo {
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_harness: Option<String>,
}

/// Session-open readiness state (`Opening` in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionOpenState {
    Open,
    Exited,
    Late,
    Refused,
}

/// Status snapshot emitted when an ACP child is added or changes state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildStatusSnapshot {
    pub id: String,
    pub terminal: String,
    pub status: AcpStatus,
    pub plan: Option<Vec<PlanStep>>,
    pub hold_generation: Option<i64>,
    pub keeper_gone: bool,
}

/// Result of `AcpChildren::children_of(parent_pane)`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildrenOfResult {
    pub ready: Vec<String>,
    pub opening: Vec<String>,
}

/// One live ACP child tracked by [`AcpChildren`].
pub struct AcpChild<T: KeeperTransport, L: KeeperLiveness> {
    pub id: String,
    pub harness: String,
    pub root: PathBuf,
    pub terminal: String,
    pub client: KeeperClient<T, L>,
    last_status: AcpStatus,
    last_plan: Option<Vec<PlanStep>>,
    last_hold: Option<i64>,
}

impl<T: KeeperTransport, L: KeeperLiveness> AcpChild<T, L> {
    #[must_use]
    pub fn snapshot(&self, clock: &dyn Clock) -> ChildStatusSnapshot {
        ChildStatusSnapshot {
            id: self.id.clone(),
            terminal: self.terminal.clone(),
            status: self.client.status(clock),
            plan: self.client.plan().map(ToOwned::to_owned),
            hold_generation: self.client.hold_generation,
            keeper_gone: self.client.keeper_gone,
        }
    }
}

/// Environment hooks injected into [`AcpChildren`] for deterministic execution without host
/// process spawning or wall-clock sleeps.
struct FixedClock(i64);
impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

pub trait AcpRuntimeHooks<T: KeeperTransport, L: KeeperLiveness> {
    /// Current timestamp in milliseconds for client status evaluation.
    fn now_ms(&self) -> i64 {
        0
    }

    /// Generates a 12-character lowercase hex child ID.
    fn next_child_id(&mut self) -> String;

    /// Resolves the keeper binary path, or returns `None` if unavailable.
    fn keeper_bin(&mut self) -> Option<String>;

    /// Resolves a harness's own daemon descriptor (for `stop_own_daemon`).
    fn own_daemon_for(&self, _harness: &str) -> Option<OwnDaemon> {
        None
    }

    /// Waits for `<root>/acp.sock` to appear within `timeout_ms`.
    fn wait_for_socket(&mut self, root: &Path, timeout_ms: u64) -> bool {
        let _ = timeout_ms;
        root.join("acp.sock").exists()
    }

    /// Creates a new [`KeeperClient`] for `root` with `options`.
    ///
    /// # Errors
    /// Returns [`AcpTasksError`] if client construction fails.
    fn create_client(
        &mut self,
        root: &Path,
        options: KeeperClientOptions,
    ) -> Result<KeeperClient<T, L>, AcpTasksError>;

    /// Drives the newly created client until its session opens, exits, is refused, or times out.
    fn wait_for_session(
        &mut self,
        client: &mut KeeperClient<T, L>,
        timeout_ms: u64,
    ) -> SessionOpenState {
        let _ = timeout_ms;
        session_open_state(client).unwrap_or(SessionOpenState::Late)
    }

    /// Waits up to `timeout_ms` for the keeper in `root` to exit after `terminal.kill`.
    fn wait_for_keeper_end(
        &mut self,
        root: &Path,
        timeout_ms: u64,
        probe: &dyn ProcessProbe,
    ) -> bool {
        let _ = timeout_ms;
        !keeper_running(root, probe)
    }
}

/// Checks whether a path exists as a non-symlink directory/file owned by the current user.
#[must_use]
pub fn owned(path: &Path, want_dir: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let kind_ok = if want_dir {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !kind_ok {
        return false;
    }
    #[cfg(unix)]
    {
        if let Ok(self_meta) = fs::metadata("/proc/self")
            && meta.uid() != self_meta.uid()
        {
            return false;
        }
    }
    true
}

/// Reads and validates `<root>/child.json` (`childInfo` in TS).
#[must_use]
pub fn read_child_info(root: &Path) -> Option<ChildInfo> {
    let file_path = root.join(CHILD_FILE);
    if !owned(root, true) || !owned(&file_path, false) {
        return None;
    }
    let raw = fs::read_to_string(file_path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let obj = parsed.as_object()?;
    let harness = obj.get("harness")?.as_str()?;
    if harness.is_empty() {
        return None;
    }
    let question_forms = obj
        .get("questionForms")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(ChildInfo {
        harness: harness.to_owned(),
        question_harness: question_forms.then(|| harness.to_owned()),
    })
}

/// Returns `true` if `id` is a 12-character lowercase hex child ID (`/^[a-f0-9]{12}$/`).
#[must_use]
pub fn is_valid_child_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates that `<root>/acp.sock` fits within [`SOCKET_PATH_MAX`] UTF-8 bytes.
///
/// # Errors
/// Returns [`AcpUnavailable`] with [`AcpUnavailableReason::PathTooLong`] if the path is too long.
pub fn validate_socket_path(dir: &Path, root: &Path) -> Result<(), AcpUnavailable> {
    let sock = root.join("acp.sock");
    if sock.to_string_lossy().len() > SOCKET_PATH_MAX {
        return Err(AcpUnavailable::new(
            AcpUnavailableReason::PathTooLong,
            format!(
                "the keeper's socket under {} would pass the OS's limit on a socket's path",
                dir.display()
            ),
        ));
    }
    Ok(())
}

/// Builds the keeper command-line `argv` for `start`.
#[must_use]
pub fn build_keeper_argv(
    bin: &str,
    root: &Path,
    start: &AcpStart,
    question_forms: bool,
    daemon_socket: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        bin.to_owned(),
        root.to_string_lossy().into_owned(),
        "--cwd".to_owned(),
        start.cwd.clone(),
        "--name".to_owned(),
        start.name.clone().unwrap_or_else(|| start.harness.clone()),
    ];
    if let Some(meta) = &start.session_meta {
        argv.push("--session-meta".to_owned());
        argv.push(meta.to_string());
    }
    if let Some(servers) = &start.mcp_servers
        && let Ok(serialized) = serde_json::to_string(servers)
    {
        argv.push("--mcp-servers".to_owned());
        argv.push(serialized);
    }
    if let Some(options) = &start.config_options
        && let Ok(serialized) = serde_json::to_string(options)
    {
        argv.push("--config-options".to_owned());
        argv.push(serialized);
    }
    if start.announce_subagents {
        argv.push("--announce-subagents".to_owned());
    }
    if start.ask_every_time {
        argv.push("--ask-every-time".to_owned());
    }
    if question_forms {
        argv.push("--question-forms".to_owned());
    }
    argv.push("--".to_owned());
    argv.extend(start.argv.iter().cloned());
    if let (Some(own), Some(sock)) = (&start.own_daemon, daemon_socket) {
        argv.push(own.socket_arg.clone());
        argv.push(sock.to_string_lossy().into_owned());
    }
    argv
}

/// Builds the `terminal.run` labels map for `start`.
#[must_use]
pub fn build_terminal_labels(id: &str, start: &AcpStart) -> IndexMap<String, String> {
    let mut labels = IndexMap::new();
    labels.insert(ACP_LABEL.to_owned(), id.to_owned());
    if let Some(run_id) = &start.run_id
        && !run_id.is_empty()
    {
        labels.insert(RUN_LABEL.to_owned(), run_id.clone());
    }
    if let Some(name) = &start.name {
        let trimmed = js_trim(name);
        if !trimmed.is_empty() {
            labels.insert(PANE_NAME_LABEL.to_owned(), trimmed.to_owned());
            labels.insert(TAB_NAME_LABEL.to_owned(), trimmed.to_owned());
        }
    }
    labels
}

/// Computes whether `terminal` is a live terminal running the keeper of the ROOT named by its
/// `ovis.acp` label (`runsKeeper` in TS).
#[must_use]
pub fn runs_keeper(dir: &Path, terminal: &HcTerminal) -> bool {
    let Some(id) = terminal.labels.get(ACP_LABEL) else {
        return false;
    };
    terminal.state == "live"
        && terminal
            .argv
            .get(1)
            .is_some_and(|arg| arg == &dir.join(id).to_string_lossy())
}

/// Evaluates the immediate session-open state of a [`KeeperClient`] (`sessionOpens` predicate in TS).
#[must_use]
pub fn session_open_state<T: KeeperTransport, L: KeeperLiveness>(
    client: &KeeperClient<T, L>,
) -> Option<SessionOpenState> {
    if client.session_error.is_some() {
        Some(SessionOpenState::Refused)
    } else if client.agent_gone || client.keeper_gone {
        Some(SessionOpenState::Exited)
    } else if client.session.is_some() && client.connected() {
        Some(SessionOpenState::Open)
    } else {
        None
    }
}

/// Decodes base64 stdout from `machine.exec` when exit code is 0 and output is neither timed out
/// nor truncated (`versionOutput` decoding in TS).
#[must_use]
pub fn decode_version_output(result: &MachineExecResult) -> Option<String> {
    if result.code != 0 || result.timed_out || result.truncated {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&result.stdout)
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Configuration for [`AcpChildren`].
#[derive(Debug, Clone)]
pub struct AcpChildrenConfig {
    pub capabilities: AcpCapabilities,
    pub socket_ms: u64,
    pub session_ms: u64,
    pub keeper_end_ms: u64,
}

impl Default for AcpChildrenConfig {
    fn default() -> Self {
        Self {
            capabilities: AcpCapabilities::default(),
            socket_ms: SOCKET_MS,
            session_ms: SESSION_MS,
            keeper_end_ms: KEEPER_END_MS,
        }
    }
}

/// Registry of ACP children managed by this server (`AcpChildren` in `server/acp/children.ts`).
pub struct AcpChildren<H, P, R, T, L>
where
    H: AcpHc,
    P: ProcessProbe,
    R: AcpRuntimeHooks<T, L>,
    T: KeeperTransport,
    L: KeeperLiveness,
{
    dir: PathBuf,
    config: AcpChildrenConfig,
    hc: H,
    probe: P,
    hooks: R,
    children: IndexMap<String, AcpChild<T, L>>,
    opening: IndexMap<String, Option<String>>,
    status_events: Vec<ChildStatusSnapshot>,
    delta_events: Vec<(String, ConversationDeltaEvent)>,
}

impl<H, P, R, T, L> AcpChildren<H, P, R, T, L>
where
    H: AcpHc,
    P: ProcessProbe,
    R: AcpRuntimeHooks<T, L>,
    T: KeeperTransport,
    L: KeeperLiveness,
{
    /// Creates a new [`AcpChildren`] registry rooted at `dir`.
    #[must_use]
    pub fn new(
        dir: impl Into<PathBuf>,
        config: AcpChildrenConfig,
        hc: H,
        probe: P,
        hooks: R,
    ) -> Self {
        Self {
            dir: dir.into(),
            config,
            hc,
            probe,
            hooks,
            children: IndexMap::new(),
            opening: IndexMap::new(),
            status_events: Vec::new(),
            delta_events: Vec::new(),
        }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[must_use]
    pub const fn hc(&self) -> &H {
        &self.hc
    }

    pub fn hc_mut(&mut self) -> &mut H {
        &mut self.hc
    }

    #[must_use]
    pub const fn probe(&self) -> &P {
        &self.probe
    }

    pub fn probe_mut(&mut self) -> &mut P {
        &mut self.probe
    }

    #[must_use]
    pub const fn hooks(&self) -> &R {
        &self.hooks
    }

    pub fn hooks_mut(&mut self) -> &mut R {
        &mut self.hooks
    }

    pub fn set_capabilities(&mut self, capabilities: AcpCapabilities) {
        self.config.capabilities = capabilities;
    }

    /// Marks `id` as currently opening under `parent_pane` (useful for testing concurrent
    /// `children_of` visibility while `terminal.run` / `terminal.list` interleave).
    pub fn mark_opening(&mut self, id: impl Into<String>, parent_pane: Option<String>) {
        self.opening.insert(id.into(), parent_pane);
    }

    /// Removes `id` from the in-flight opening map.
    pub fn unmark_opening(&mut self, id: &str) {
        self.opening.shift_remove(id);
    }

    /// Drains status change snapshots emitted since the last drain.
    pub fn take_status_events(&mut self) -> Vec<ChildStatusSnapshot> {
        std::mem::take(&mut self.status_events)
    }

    /// Drains conversation delta events `(terminal, event)` emitted since the last drain.
    pub fn take_delta_events(&mut self) -> Vec<(String, ConversationDeltaEvent)> {
        std::mem::take(&mut self.delta_events)
    }

    fn refusal(&self) -> Result<(), AcpUnavailable> {
        if self.config.capabilities.acp_children && self.config.capabilities.hc_machine.is_none() {
            Ok(())
        } else {
            Err(AcpUnavailable::new(
                AcpUnavailableReason::NotLocal,
                "ACP children run only on this PC's herdr-core",
            ))
        }
    }

    fn ensure_folder(&self) -> Result<(), AcpTasksError> {
        fs::create_dir_all(&self.dir).map_err(|source| AcpTasksError::Io {
            path: self.dir.display().to_string(),
            source,
        })?;
        if !owned(&self.dir, true) {
            return Err(AcpTasksError::NotOwnedDirectory {
                path: self.dir.display().to_string(),
            });
        }
        #[cfg(unix)]
        {
            fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700)).map_err(
                |source| AcpTasksError::Io {
                    path: self.dir.display().to_string(),
                    source,
                },
            )?;
        }
        Ok(())
    }

    /// Starts a new ACP child under `herdr-core`, waits for its keeper socket and session open,
    /// and registers it (`start` in TS).
    ///
    /// # Errors
    /// Returns [`AcpTasksError::Unavailable`], [`AcpTasksError::StartFailed`],
    /// [`AcpTasksError::HcCall`], [`AcpTasksError::NotOwnedDirectory`], or [`AcpTasksError::Io`].
    pub fn start(&mut self, start: &AcpStart) -> Result<String, AcpTasksError> {
        self.refusal()?;
        let bin = self.hooks.keeper_bin().ok_or_else(|| {
            AcpUnavailable::new(
                AcpUnavailableReason::NoKeeper,
                "no ACP keeper is installed or built",
            )
        })?;
        let id = self.hooks.next_child_id();
        let root = self.dir.join(&id);
        validate_socket_path(&self.dir, &root)?;
        self.ensure_folder()?;

        fs::create_dir(&root).map_err(|source| AcpTasksError::Io {
            path: root.display().to_string(),
            source,
        })?;
        #[cfg(unix)]
        {
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|source| {
                AcpTasksError::Io {
                    path: root.display().to_string(),
                    source,
                }
            })?;
        }

        let question_forms = start.run_id.as_deref().is_some_and(|r| !r.is_empty())
            && has_question_forms(&start.harness);
        let daemon_socket = start.own_daemon.as_ref().map(|_| root.join(DAEMON_SOCKET));
        let child_json = if question_forms {
            json!({ "harness": start.harness, "questionForms": true })
        } else {
            json!({ "harness": start.harness })
        };
        let child_file_path = root.join(CHILD_FILE);
        write_private_file(&child_file_path, &child_json.to_string())?;

        let argv = build_keeper_argv(&bin, &root, start, question_forms, daemon_socket.as_deref());
        self.opening.insert(id.clone(), start.parent_pane.clone());
        let outcome = self.open_child(start, &id, &root, argv, question_forms);
        self.opening.shift_remove(&id);
        outcome
    }

    fn open_child(
        &mut self,
        start: &AcpStart,
        id: &str,
        root: &Path,
        argv: Vec<String>,
        question_forms: bool,
    ) -> Result<String, AcpTasksError> {
        let labels = build_terminal_labels(id, start);
        let run_params = TerminalRunParams {
            argv,
            cwd: start.cwd.clone(),
            keep: true,
            parent: start.parent_pane.clone(),
            no_parent: if start.parent_pane.is_none() {
                Some(true)
            } else {
                None
            },
            labels,
            env: start.env.clone(),
        };

        let terminal = match self.hc.terminal_run(run_params) {
            Ok(address) => address,
            Err(message) => {
                if let Ok(live) = self.live_terminals() {
                    match live.get(id) {
                        Some(Some(address)) => self.end_failed_start(address, root),
                        None => {
                            self.remove_root(root);
                        }
                        Some(None) => {}
                    }
                }
                return Err(AcpTasksError::HcCall {
                    method: "terminal.run".to_owned(),
                    message,
                });
            }
        };

        if !self.hooks.wait_for_socket(root, self.config.socket_ms) {
            self.end_failed_start(&terminal, root);
            return Err(AcpStartFailed::new(
                AcpStartFailedReason::NoSocket,
                "the ACP keeper did not open its socket",
                None,
            )
            .into());
        }

        let options = KeeperClientOptions {
            question_harness: question_forms.then(|| start.harness.clone()),
        };
        let mut client = self.hooks.create_client(root, options)?;
        let opened = self
            .hooks
            .wait_for_session(&mut client, self.config.session_ms);
        match opened {
            SessionOpenState::Open => {
                self.add_child(
                    id.to_owned(),
                    start.harness.clone(),
                    root.to_path_buf(),
                    terminal,
                    client,
                );
                Ok(id.to_owned())
            }
            SessionOpenState::Refused => {
                let code = client.session_error.as_ref().map(|e| e.code);
                client.close();
                self.end_failed_start(&terminal, root);
                Err(AcpStartFailed::new(
                    AcpStartFailedReason::Refused,
                    "the agent refused to open the ACP session",
                    code,
                )
                .into())
            }
            SessionOpenState::Late => {
                let code = client.session_error.as_ref().map(|e| e.code);
                client.close();
                self.end_failed_start(&terminal, root);
                Err(AcpStartFailed::new(
                    AcpStartFailedReason::NoSession,
                    "the agent did not open a session (no answer to initialize or session/new)",
                    code,
                )
                .into())
            }
            SessionOpenState::Exited => {
                let code = client.session_error.as_ref().map(|e| e.code);
                client.close();
                self.end_failed_start(&terminal, root);
                Err(AcpStartFailed::new(
                    AcpStartFailedReason::AgentExited,
                    "the agent ended before its session opened",
                    code,
                )
                .into())
            }
        }
    }

    /// Whether a live terminal runs the keeper of the ROOT its label names.
    #[must_use]
    pub fn runs_keeper(&self, terminal: &HcTerminal) -> bool {
        runs_keeper(&self.dir, terminal)
    }

    fn live_terminals(&mut self) -> Result<IndexMap<String, Option<String>>, String> {
        let terminals = self.hc.terminal_list()?;
        let mut live: IndexMap<String, Option<String>> = IndexMap::new();
        for terminal in &terminals {
            let Some(id) = terminal.labels.get(ACP_LABEL) else {
                continue;
            };
            if !runs_keeper(&self.dir, terminal) {
                continue;
            }
            match live.get(id) {
                None => {
                    live.insert(id.clone(), Some(terminal.address.clone()));
                }
                Some(Some(existing)) if existing != &terminal.address => {
                    live.insert(id.clone(), None);
                }
                _ => {}
            }
        }
        Ok(live)
    }

    /// Lists terminals from `herdr-core`.
    ///
    /// # Errors
    /// Returns [`AcpTasksError::HcCall`] if `terminal.list` fails.
    pub fn terminals(&mut self) -> Result<Vec<HcTerminal>, AcpTasksError> {
        self.hc
            .terminal_list()
            .map_err(|message| AcpTasksError::HcCall {
                method: "terminal.list".to_owned(),
                message,
            })
    }

    /// Runs `[executable, "--version"]` via `machine.exec` (`versionOutput` in TS).
    #[must_use]
    pub fn version_output(
        &mut self,
        executable: &str,
        cwd: &str,
        env: Option<IndexMap<String, String>>,
    ) -> Option<String> {
        if self.refusal().is_err() {
            return None;
        }
        let result = self
            .hc
            .machine_exec(MachineExecParams {
                argv: vec![executable.to_owned(), "--version".to_owned()],
                cwd: cwd.to_owned(),
                env,
                timeout: 5,
            })
            .ok()?;
        decode_version_output(&result)
    }

    fn add_child(
        &mut self,
        id: String,
        harness: String,
        root: PathBuf,
        terminal: String,
        mut client: KeeperClient<T, L>,
    ) {
        let deltas = client.drain_deltas();
        for ev in deltas {
            self.delta_events.push((terminal.clone(), ev));
        }
        let clock = FixedClock(self.hooks.now_ms());
        let last_status = client.status(&clock);
        let last_plan = client.plan().map(ToOwned::to_owned);
        let last_hold = client.hold_generation;
        let child = AcpChild {
            id: id.clone(),
            harness,
            root,
            terminal,
            client,
            last_status,
            last_plan,
            last_hold,
        };
        let snap = child.snapshot(&clock);
        self.children.insert(id, child);
        self.status_events.push(snap);
    }

    /// Synchronizes status/delta notifications after driving `child.client` externally.
    ///
    /// If the keeper has ended (`keeper_gone`), unregisters the child and removes its ROOT once
    /// `keeper_running` is false.
    pub fn poll_child_changes(&mut self, id: &str) {
        let clock = FixedClock(self.hooks.now_ms());
        let (terminal, deltas, changed, keeper_gone, root_to_remove, snap) = {
            let Some(child) = self.children.get_mut(id) else {
                return;
            };
            let deltas = child.client.drain_deltas();
            let status = child.client.status(&clock);
            let plan = child.client.plan().map(ToOwned::to_owned);
            let hold = child.client.hold_generation;
            let gone = child.client.keeper_gone;
            let changed = child.last_status != status
                || child.last_plan != plan
                || child.last_hold != hold
                || gone;
            if changed {
                child.last_status = status;
                child.last_plan = plan;
                child.last_hold = hold;
            }
            let snap = if changed {
                Some(child.snapshot(&clock))
            } else {
                None
            };
            let root = if gone { Some(child.root.clone()) } else { None };
            (child.terminal.clone(), deltas, changed, gone, root, snap)
        };

        for ev in deltas {
            self.delta_events.push((terminal.clone(), ev));
        }
        if changed && let Some(s) = snap {
            self.status_events.push(s);
        }
        if keeper_gone {
            self.children.shift_remove(id);
            if let Some(root) = root_to_remove
                && !keeper_running(&root, &self.probe)
            {
                self.remove_root(&root);
            }
        }
    }

    /// Returns a reference to the child by ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&AcpChild<T, L>> {
        self.children.get(id)
    }

    /// Returns a mutable reference to the child by ID.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut AcpChild<T, L>> {
        self.children.get_mut(id)
    }

    /// Returns the child whose keeper runs in `pane_id`'s terminal (`forPane` in TS).
    #[must_use]
    pub fn for_pane(&self, pane_id: &str) -> Option<&AcpChild<T, L>> {
        self.children.values().find(|c| c.terminal == pane_id)
    }

    /// Returns children under `parent_pane`, separating `ready` child IDs from `opening` terminal
    /// addresses (`childrenOf` in TS).
    ///
    /// # Errors
    /// Returns [`AcpTasksError::HcCall`] if `terminal.list` fails.
    pub fn children_of(&mut self, parent_pane: &str) -> Result<ChildrenOfResult, AcpTasksError> {
        let opening_at_start = self.opening.clone();
        let terminals = self.terminals()?;
        let mut ready = Vec::new();
        let mut opening = Vec::new();
        for terminal in terminals {
            if terminal.state != "live" || terminal.parent.as_deref() != Some(parent_pane) {
                continue;
            }
            let Some(id) = terminal.labels.get(ACP_LABEL) else {
                continue;
            };
            if opening_at_start.get(id).and_then(Option::as_deref) == Some(parent_pane) {
                opening.push(terminal.address);
                continue;
            }
            if let Some(child) = self.children.get(id)
                && child.terminal == terminal.address
            {
                ready.push(child.id.clone());
            }
        }
        Ok(ChildrenOfResult { ready, opening })
    }

    /// Sends `session/cancel` if the child has a running turn and open session (`cancelTurn` in TS).
    pub fn cancel_turn(&mut self, id: &str) {
        if let Some(child) = self.children.get_mut(id)
            && child.client.turn.as_ref().is_some_and(|t| t.running)
            && let Some(session_id) = child.client.session.clone()
        {
            let _ = child
                .client
                .notify("session/cancel", json!({ "sessionId": session_id }));
        }
    }

    /// Marks a child's terminal with `ovis.limit = "time"` (`markTimeLimit` in TS).
    ///
    /// # Errors
    /// Returns [`AcpTasksError::HcCall`] if `terminal.label` fails.
    pub fn mark_time_limit(&mut self, id: &str) -> Result<(), AcpTasksError> {
        let Some(terminal) = self.children.get(id).map(|c| c.terminal.clone()) else {
            return Ok(());
        };
        let mut labels = IndexMap::new();
        labels.insert(LIMIT_LABEL.to_owned(), "time".to_owned());
        self.hc
            .terminal_label(&terminal, labels)
            .map_err(|message| AcpTasksError::HcCall {
                method: "terminal.label".to_owned(),
                message,
            })
    }

    fn end_terminal(&mut self, terminal: &str, root: &Path) -> Result<(), AcpTasksError> {
        self.hc
            .terminal_kill(terminal)
            .map_err(|message| AcpTasksError::HcCall {
                method: "terminal.kill".to_owned(),
                message,
            })?;
        if self
            .hooks
            .wait_for_keeper_end(root, self.config.keeper_end_ms, &self.probe)
        {
            self.remove_root(root);
        } else {
            let _ = self.stop_own_daemon(root);
        }
        Ok(())
    }

    fn remove_root(&mut self, root: &Path) {
        if !self.stop_own_daemon(root) {
            return;
        }
        let _ = fs::remove_dir_all(root);
    }

    fn stop_own_daemon(&mut self, root: &Path) -> bool {
        let Some(info) = read_child_info(root) else {
            return true;
        };
        let Some(own) = self.hooks.own_daemon_for(&info.harness) else {
            return true;
        };
        let mut env = IndexMap::new();
        env.insert(
            own.socket_env,
            root.join(DAEMON_SOCKET).to_string_lossy().into_owned(),
        );
        env.insert(own.folder_env, root.to_string_lossy().into_owned());
        self.hc
            .machine_exec(MachineExecParams {
                argv: own.stop,
                cwd: root.to_string_lossy().into_owned(),
                env: Some(env),
                timeout: 20,
            })
            .is_ok_and(|res| res.code == 0 && !res.timed_out)
    }

    fn end_failed_start(&mut self, terminal: &str, root: &Path) {
        let _ = self.end_terminal(terminal, root);
    }

    /// Stops a child: cancels its running turn, kills its terminal, removes its ROOT once its
    /// keeper exits, closes its client, and forgets it (`stop` in TS).
    ///
    /// If `terminal.kill` fails, the child remains tracked so the caller can retry.
    ///
    /// # Errors
    /// Returns [`AcpTasksError::HcCall`] if `terminal.kill` fails.
    pub fn stop(&mut self, id: &str) -> Result<(), AcpTasksError> {
        let Some((terminal, root)) = self
            .children
            .get(id)
            .map(|c| (c.terminal.clone(), c.root.clone()))
        else {
            return Ok(());
        };
        self.cancel_turn(id);
        self.end_terminal(&terminal, &root)?;
        if let Some(mut child) = self.children.shift_remove(id) {
            child.client.close();
        }
        Ok(())
    }

    /// Re-attaches to every live terminal labelled with one of this server's ROOTs and removes
    /// stale ROOTs whose keeper is no longer running (`restore` in TS).
    ///
    /// # Errors
    /// Returns [`AcpTasksError::HcCall`], [`AcpTasksError::Io`], or [`AcpTasksError::Client`].
    pub fn restore(&mut self) -> Result<(), AcpTasksError> {
        if self.refusal().is_err() || !owned(&self.dir, true) {
            return Ok(());
        }
        let live = self
            .live_terminals()
            .map_err(|message| AcpTasksError::HcCall {
                method: "terminal.list".to_owned(),
                message,
            })?;
        let entries = fs::read_dir(&self.dir).map_err(|source| AcpTasksError::Io {
            path: self.dir.display().to_string(),
            source,
        })?;

        let mut ids: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                ids.push(name);
            }
        }
        ids.sort();

        let existing: HashSet<String> = self.children.keys().cloned().collect();
        for id in ids {
            if !is_valid_child_id(&id) {
                continue;
            }
            let root = self.dir.join(&id);
            let Some(info) = read_child_info(&root) else {
                continue;
            };
            match live.get(&id) {
                Some(None) => {
                    // Multiple live terminals claim the same ROOT: leave unbound and untouched.
                }
                Some(Some(terminal)) => {
                    if !existing.contains(&id) {
                        let client = self.hooks.create_client(
                            &root,
                            KeeperClientOptions {
                                question_harness: info.question_harness,
                            },
                        )?;
                        self.add_child(id, info.harness, root, terminal.clone(), client);
                    }
                }
                None => {
                    if !keeper_running(&root, &self.probe) {
                        self.remove_root(&root);
                    }
                }
            }
        }
        Ok(())
    }

    /// Closes all clients while leaving keepers running (`close` in TS).
    pub fn close(&mut self) {
        for child in self.children.values_mut() {
            child.client.close();
        }
        self.children.clear();
    }
}

fn write_private_file(path: &Path, content: &str) -> Result<(), AcpTasksError> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file: File = opts.open(path).map_err(|source| AcpTasksError::Io {
        path: path.display().to_string(),
        source,
    })?;
    file.write_all(content.as_bytes())
        .map_err(|source| AcpTasksError::Io {
            path: path.display().to_string(),
            source,
        })?;
    Ok(())
}
