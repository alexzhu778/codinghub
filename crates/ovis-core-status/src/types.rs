//! Shared domain types and constants for `ovis-core-status`.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ovis_acp_tasks::agent_tasks::{TaskAgent, holds_task_turn, list_only_agent};
pub use ovis_agent_rules::capabilities::{AgentsMode, RuntimeCapabilities};
pub use ovis_claude_history_artifacts::stubs::ClaudeTurnEnd;
pub use ovis_conv_aux::completion::{CompletionTracker, ResyncPane, TurnRest};
pub use ovis_conv_aux::finishes::{
    FinishStatus, FinishedPane, FinishedSnapshot, Finishes, MovedRenumber, herdr_lifetime,
};
pub use ovis_core_connections::engines::{SUPPORTED_ENGINES, is_supported_engine};
pub use ovis_core_connections::sidebar_turns::{
    AgentLookup, HOOK_GRACE_MS, SendHandle, SidebarCheckpoint, SidebarPane, SidebarSend,
    SidebarTurns, StatusFrame,
};
pub use ovis_pane_io_helpers::types::{CoreStatusTime, TabInfo};
pub use ovis_pane_state::background_wait::{
    BackgroundWait, WAIT_GRACE_MS, WAIT_LIMIT_MS, WaitLimits,
};
pub use ovis_pane_state::card_waits::{
    CardRead, CardWaits, EMPTY_READS_END, FAILED_READS_END, FoundCard, READS_AT_ONCE, Roster,
    WaitingKind, changed_hands,
};
pub use ovis_pane_state::{AgentInfo, AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};
pub use ovis_pi_codex_readers::codex_turn_ends::{CodexTurnEnd, ServedTurnState, TurnEndOutcome};

/// Minimum interval between telemetry visit snapshot reads (10 minutes).
pub const VISIT_READ_MS: i64 = 10 * 60_000;
/// How long a pane whose session named no version waits before retrying (60 minutes).
pub const VERSION_RETRY_MS: i64 = 60 * 60_000;
/// Cadence for card reads on herdr-core (1 second).
pub const CARD_READ_MS: i64 = 1_000;
/// Burst suppression window for `onHolderLost` notifications (5 seconds).
pub const HOLDER_LOST_QUIET_MS: i64 = 5_000;
/// Local cadence multiplier for reading unwatched panes (every 3rd tick).
pub const CARD_UNWATCHED_EVERY: usize = 3;
/// Remote-hc cadence multiplier for reading unwatched panes (every 15th tick).
pub const CARD_UNWATCHED_EVERY_REMOTE: usize = 15;
/// Maximum wait for Codex rollout lookup before broadcasting status (1 second).
pub const CODEX_LOOK_MS: i64 = 1_000;
/// Maximum bytes read past a Stop mark when checking whether a turn went on (256 KiB).
pub const WENT_ON_READ: usize = 256 * 1024;
/// Cadence for Copilot activity polling (3 seconds).
pub const COPILOT_ACTIVITY_TICK_MS: i64 = 3_000;
/// Maximum retained tombstones per pane for dropped/told Claude prompt IDs.
pub const PROMPT_HISTORY_CAP: usize = 16;

/// Alert timing overrides mirroring `AlertTiming` in `server/push.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertTiming {
    pub short_wait_ms: i64,
    pub long_wait_ms: i64,
    pub done_min_work_ms: i64,
}

impl Default for AlertTiming {
    fn default() -> Self {
        Self {
            short_wait_ms: 10_000,
            long_wait_ms: 60_000,
            done_min_work_ms: 30_000,
        }
    }
}

/// Configuration options for [`crate::StatusHub`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusHubConfig {
    /// Whether this server is connected to a remote `herdr-core` machine (`hcMachine() !== null`).
    pub remote_hc: bool,
    /// Optional custom background-wait grace and limit windows.
    pub background_wait: WaitLimits,
    /// Optional alert timing configuration.
    pub alert_timing: AlertTiming,
    /// Whether desktop activity tracking is enabled.
    pub desktop_activity: bool,
    /// Whether the runtime platform is Windows (`process.platform === "win32"`).
    pub is_win32: bool,
}

/// Replay metadata supplied when a status event is replayed from a snapshot gap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayContext {
    pub before: AgentStatus,
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<i64>,
}

/// Turn lifecycle phase reported by an agent hook or app server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnPhase {
    Began,
    Ended,
}

/// Hook or app-server turn notification (`TurnEvent` in `server/approvals/hub.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEvent {
    pub turn: TurnPhase,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

impl TurnEvent {
    /// Creates a `began` turn event.
    #[must_use]
    pub fn began(prompt: Option<String>) -> Self {
        Self {
            turn: TurnPhase::Began,
            prompt,
            failed: false,
            transcript: None,
        }
    }

    /// Creates an `ended` turn event.
    #[must_use]
    pub fn ended(prompt: Option<String>, failed: bool, transcript: Option<String>) -> Self {
        Self {
            turn: TurnPhase::Ended,
            prompt,
            failed,
            transcript,
        }
    }
}

/// Agent kind whose Stop hook can mark a pane at rest early (`stoppedOnHook`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookStopKind {
    Claude,
    Copilot,
}

impl HookStopKind {
    /// Canonical lowercase engine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Copilot => "copilot",
        }
    }

    /// JSONL entry `type` indicating the agent answered again after a Stop hook.
    #[must_use]
    pub const fn continuation_entry_type(self) -> &'static str {
        match self {
            Self::Claude => "assistant",
            Self::Copilot => "assistant.turn_start",
        }
    }
}

/// Agent kind that can report an out-of-band turn failure overlay (`toldFailures`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FailureAgent {
    Claude,
    Codex,
}

impl FailureAgent {
    /// Canonical lowercase engine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// Fault delivered to pending queue when a pane ends or closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFault {
    pub code: String,
    pub message: String,
}

/// Metadata for a plain regular file used to track transcript growth past a Stop hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainFileStat {
    /// Stable file identity (e.g., `dev:ino`).
    pub id: String,
    /// Current byte size.
    pub size: u64,
}

/// Foreground process descriptor returned by `paneProcessInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundProcess {
    pub pid: u32,
    pub name: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv0: Option<String>,
}

/// Pane process tree summary returned by `paneProcessInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcessInfo {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_pid: Option<u32>,
    #[serde(default)]
    pub foreground_processes: Vec<ForegroundProcess>,
}

/// Raw pane input row supplied by `sessionSnapshot`, carrying optional fields not in `ovis_pane_state::HerdrPane`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPane {
    pub pane: HerdrPane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

impl RawPane {
    /// Wraps a [`HerdrPane`] with optional `terminal_id` and `revision`.
    #[must_use]
    pub fn new(pane: HerdrPane, terminal_id: Option<String>, revision: Option<u64>) -> Self {
        Self {
            pane,
            terminal_id,
            revision,
        }
    }
}

/// Raw snapshot returned by `sessionSnapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSnapshot {
    pub panes: Vec<RawPane>,
    #[serde(default)]
    pub agents: Vec<AgentInfo>,
    #[serde(default)]
    pub tabs: Vec<TabInfo>,
}

/// Enriched pane entry inside a [`StatusSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusPane {
    pub pane: HerdrPane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub finish_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_failed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_wait: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copilot_processing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fap_working: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_kind: Option<WaitingKind>,
}

/// Enriched snapshot returned by `delivery_snapshot` and `client_snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub panes: Vec<StatusPane>,
    pub agents: Vec<AgentInfo>,
    pub finish_epoch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub herdr_lifetime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_seq: Option<u64>,
}

/// Optional extra fields attached to a `pane-status` broadcast frame.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaneStatusExtras {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Option<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Option<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_status_time: Option<CoreStatusTime>,
}

/// Outbound server message broadcast by [`crate::StatusHub`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StatusServerMessage {
    #[serde(rename = "pane-status")]
    PaneStatus {
        pane_id: String,
        agent_status: AgentStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_epoch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_failed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_tasks: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background_wait: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<Option<Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Option<Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_status_time: Option<CoreStatusTime>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fap_working: Option<bool>,
    },
    #[serde(rename = "pane-exited")]
    PaneExited { pane_id: String },
    #[serde(rename = "pane-focused")]
    PaneFocused { pane_id: String },
    #[serde(rename = "pane-moved")]
    PaneMoved { from: String, to: String },
    #[serde(rename = "session-changed")]
    SessionChanged,
    #[serde(rename = "terminals-lost")]
    TerminalsLost,
}

/// Telemetry visit entry for a single pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisitPane {
    pub agent: Option<String>,
    pub ovis: bool,
    pub version: Option<String>,
}

/// Order sequence metadata optionally merged into delivery snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderSequenceState {
    pub epoch: String,
    pub seq: u64,
}

/// Push alert event emitted to [`crate::PushAlertSink`] or recorded for deterministic verification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PushEvent {
    Status {
        pane_id: String,
        status: AgentStatus,
        machine_id: String,
        reported: AgentStatus,
    },
    Failed {
        pane_id: String,
        machine_id: Option<String>,
        force_notify: bool,
    },
    Ended {
        pane_id: String,
    },
    Closed {
        pane_id: String,
    },
    TerminalsLost,
    Moved {
        from: String,
        to: String,
        status: AgentStatus,
    },
    MovedQuestion {
        from: String,
        to: String,
        has_newer_event: bool,
    },
    Assume {
        pane_id: String,
        status: AgentStatus,
    },
    FirstStatus {
        pane_id: String,
        began: AgentStatus,
        status: AgentStatus,
        machine_id: String,
        reported: Option<AgentStatus>,
    },
    Seed {
        pane_ids: Vec<String>,
        reported: IndexMap<String, AgentStatus>,
    },
    Gone {
        present_pane_ids: Vec<String>,
        newer: Vec<String>,
    },
    Resync {
        pane_ids: Vec<String>,
        newer: Vec<String>,
        machine_id: String,
        reported: IndexMap<String, AgentStatus>,
    },
    MutesChanged,
    DevicePaired {
        device_id: String,
        origin: Option<String>,
    },
}
