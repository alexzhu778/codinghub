#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod activity;
pub mod approvals;
pub mod error;
pub mod foreground;
pub mod skills;

pub use activity::{
    CopilotActivity, CopilotRoster, CopilotSessionSnapshot, CopilotSnapshotPane,
    MAX_CONCURRENT_ACTIVITY_READS, PaneProcessProvider, PendingActivityRead, RosterPane,
    resolve_copilot_ui_pid, sample_pane_processing,
};
pub use approvals::{
    ApprovalAdapter, COPILOT_APPROVALS, COPILOT_HOOK_EVENTS, COPILOT_HOOK_MIN_VERSION,
    CopilotApprovalAdapter, CopilotSessionEvent, CopilotTurnEvent, TOLD_TIMEOUT_S,
};
pub use error::OpsError;
pub use foreground::{
    COPILOT_RPC_TIMEOUT_MS, CopilotForeground, Diagnostic, Endpoint, ForegroundClientPool,
    ForegroundProcHost, HasPid, ListenerIdentity, LoopbackTcpConnector, MAX_FD_COUNT,
    MAX_HEADER_BYTES, MAX_MESSAGE, MAX_NET_TABLE_BYTES, MAX_POOL_SIZE, Owner, ProcFsError,
    ProcessFamily, RpcConnection, RpcConnector, RpcFrameDecoder, SystemForegroundProcHost,
    TcpEntry, collapse_copilot_launcher, has_ui_server_flag, is_valid_session_id, loopback_host,
    parse_cmdline, parse_proc_stat_family, parse_socket_inode, parse_tcp_table, program_args,
    same_owner,
};
pub use skills::{
    COPILOT_AGENT_HIDDEN, COPILOT_CHAT_PALETTE_HIDDEN, COPILOT_DESCRIPTIONS, COPILOT_SKILLS_PIN,
    COPILOT_TERMINAL_BARE, copilot_command_source, discover_copilot_skills, project_folders,
};
