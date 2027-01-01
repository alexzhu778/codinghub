//! Core protocol and snapshot data types for `ovis-herdr-layout`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::layout_doc::SplitDirection;

/// Rectangular geometry and placed pane entry shared with `ovis-herdr-client`.
pub use ovis_herdr_client::{PaneLayoutPane, PaneLayoutRect};

/// One placed split divider in a tab layout snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneLayoutSplit {
    pub id: String,
    pub direction: SplitDirection,
    pub ratio: f64,
    pub rect: PaneLayoutRect,
}

/// Complete layout snapshot for one tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneLayoutSnapshot {
    pub workspace_id: String,
    pub tab_id: String,
    pub area: PaneLayoutRect,
    pub focused_pane_id: String,
    pub panes: Vec<PaneLayoutPane>,
    pub splits: Vec<PaneLayoutSplit>,
    pub zoomed: bool,
}

/// Terminal grid size in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalGrid {
    pub cols: u32,
    pub rows: u32,
}

/// Agent session reference bound to a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub agent: String,
    pub source: String,
    pub kind: String,
    pub value: String,
}

/// One step of an agent's plan checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub label: String,
    pub active: Option<String>,
    pub status: String,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
}

/// Summarized progress of an agent's plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub done: usize,
    pub total: usize,
    pub current: Option<String>,
}

/// Keeper hold metadata on an ACP child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpHold {
    pub child_id: String,
    pub generation: u64,
}

/// Core's status and source machine epoch timestamp (ms) when it last changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreStatusTime {
    pub state: String,
    pub status_ms: u64,
}

/// Worktree metadata carried by a workspace, shared with `ovis-herdr-env`.
pub use ovis_herdr_env::worktrees::HerdrWorkspaceWorktree;

/// One OSC 7501 status report from `herdr-core`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HcStatus {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Value>,
}

/// Foreground process metadata from `herdr-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcForeground {
    pub pid: i64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// ACP child state attached to a terminal record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HcAcp {
    pub agent: Option<String>,
    pub status: String,
    pub plan: Option<Vec<PlanStep>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<AcpHold>,
}

/// Raw terminal record reported by `herdr-core`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HcTerminal {
    pub address: String,
    pub cols: u32,
    pub rows: u32,
    pub cwd: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<HcAcp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<HcStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_ms: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<HcForeground>,
}

impl HcTerminal {
    /// Creates a minimal live terminal record with default grid (120x40).
    #[must_use]
    pub fn live(address: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            cols: 120,
            rows: 40,
            cwd: cwd.into(),
            state: "live".to_string(),
            argv: None,
            pid: None,
            name: None,
            title: None,
            labels: None,
            turn: None,
            parent: None,
            records: None,
            acp: None,
            status: None,
            status_ms: None,
            foreground: None,
        }
    }
}

/// Pane metadata in a normalized `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_status_time: Option<CoreStatusTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<AgentSessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_child: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_hold: Option<AcpHold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_tab: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanSummary>,
    pub pane_id: String,
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid: Option<TerminalGrid>,
    pub workspace_id: String,
    pub tab_id: String,
    pub agent: Option<String>,
    pub agent_status: String,
    pub cwd: Option<String>,
    pub foreground_cwd: Option<String>,
    pub title: Option<String>,
    pub terminal_title: Option<String>,
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<std::collections::BTreeMap<String, String>>,
    pub focused: bool,
    pub revision: u64,
}

/// Agent summary entry in a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub pane_id: String,
    pub terminal_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<AgentSessionInfo>,
    pub agent_status: String,
    pub cwd: Option<String>,
    pub foreground_cwd: Option<String>,
    pub title: Option<String>,
    pub terminal_title: Option<String>,
    pub focused: bool,
    pub revision: u64,
}

/// Tab entry in a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabInfo {
    pub tab_id: String,
    pub workspace_id: String,
    pub label: String,
    pub number: usize,
    pub agent_status: String,
    pub focused: bool,
    pub pane_count: usize,
}

/// Workspace entry in a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<HerdrWorkspaceWorktree>,
    pub workspace_id: String,
    pub label: String,
    pub number: usize,
    pub active_tab_id: String,
    pub agent_status: String,
    pub focused: bool,
    pub pane_count: usize,
    pub tab_count: usize,
}

/// Warning emitted when systemd terminates user processes on logout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutWarning {
    pub linger_user: Option<String>,
}

/// Complete normalized session snapshot produced by `build_snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: String,
    pub protocol: u32,
    pub workspaces: Vec<WorkspaceInfo>,
    pub tabs: Vec<TabInfo>,
    pub panes: Vec<HerdrPane>,
    pub layouts: Vec<PaneLayoutSnapshot>,
    pub agents: Vec<AgentInfo>,
    pub focused_workspace_id: Option<String>,
    pub focused_tab_id: Option<String>,
    pub focused_pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logout_warning: Option<LogoutWarning>,
}

/// Foreground job child process information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProcess {
    pub pid: i64,
    pub name: String,
    pub argv: Vec<String>,
}

/// One process entry in `PaneProcessInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessInfoProcess {
    pub name: String,
    pub pid: i64,
    pub argv: Option<Vec<String>>,
    pub argv0: Option<String>,
    pub cmdline: Option<String>,
    pub cwd: Option<String>,
}

/// Process information for a pane (`pane.process_info`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessInfo {
    pub pane_id: String,
    pub shell_pid: Option<i64>,
    pub foreground_process_group_id: Option<i64>,
    pub foreground_processes: Vec<PaneProcessInfoProcess>,
}

/// Operating system platform supported by the agent catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CatalogPlatform {
    Macos,
    Linux,
    Windows,
}

/// Program execution platform inferred for a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgramPlatform {
    Macos,
    Linux,
    Windows,
    Posix,
}

/// Host platform descriptor for a `herdr-core` connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreHost {
    Macos,
    Linux,
    Windows,
    Unknown,
    Elsewhere,
}
