#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod hub;
pub mod policy;
pub mod traits;
pub mod types;

pub use error::{Result, StatusError};
pub use hub::StatusHub;
pub use policy::{
    alert_status, at_rest, codex_turn_over, is_retained_engine, is_valid_pane_id, shell_alone,
    to_pending_status,
};
pub use traits::{
    CopilotActivityBridge, CopilotActivityProvider, NoopCopilotActivity, StatusHubHost,
    read_file_slice_fs, stat_plain_file_fs,
};
pub use types::{
    AgentInfo, AgentSessionInfo, AgentStatus, AgentsMode, AlertTiming, BackgroundWait,
    CARD_READ_MS, CARD_UNWATCHED_EVERY, CARD_UNWATCHED_EVERY_REMOTE, CODEX_LOOK_MS,
    COPILOT_ACTIVITY_TICK_MS, CardRead, CardWaits, ClaudeTurnEnd, CodexTurnEnd, CompletionTracker,
    CoreStatusTime, FailureAgent, FinishStatus, FinishedPane, FinishedSnapshot, Finishes,
    ForegroundProcess, FoundCard, HOLDER_LOST_QUIET_MS, HerdrPane, HookStopKind, MovedRenumber,
    OrderSequenceState, PROMPT_HISTORY_CAP, PaneProcessInfo, PaneStatusExtras, PendingFault,
    PlainFileStat, PushEvent, RawPane, RawSnapshot, ReplayContext, ResyncPane, Roster,
    RuntimeCapabilities, SUPPORTED_ENGINES, SendHandle, ServedTurnState, SessionSnapshot,
    SidebarCheckpoint, SidebarPane, SidebarSend, SidebarTurns, StatusFrame, StatusHubConfig,
    StatusPane, StatusServerMessage, StatusSnapshot, TabInfo, TaskAgent, TurnEndOutcome, TurnEvent,
    TurnPhase, TurnRest, VERSION_RETRY_MS, VISIT_READ_MS, VisitPane, WAIT_GRACE_MS, WAIT_LIMIT_MS,
    WENT_ON_READ, WaitLimits, WaitingKind, changed_hands, herdr_lifetime, holds_task_turn,
    is_supported_engine, list_only_agent,
};
