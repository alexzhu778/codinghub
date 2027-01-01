#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod client;
pub mod js_blank;
pub mod test_session;

#[cfg(unix)]
pub use client::UnixHerdrTransport;
pub use client::{
    AgentInfo, AgentManifestInfo, AgentStartOptions, BrowserDoor, ConnectError, DEFAULT_TIMEOUT_MS,
    EventFrame, EventSubscription, FailureViewOutput, HC_MACHINE_DEFAULT_TIMEOUT_MS, HerdrClient,
    HerdrCoreLayout, HerdrError, HerdrIdentity, HerdrSocket, HerdrSubscription, HerdrTransport,
    InstalledPluginInfo, LARGE_REPLY_BYTES, LINE_BYTES, MAY_LISTEN_TIMEOUT_MS,
    MockConnectionScript, MockHerdrTransport, MockRequestResponder, PASSING_FOCUS_MS,
    PROMPT_TIMEOUT_MS, PaneFindMatch, PaneFindRequest, PaneFindResponse, PaneInfo,
    PaneLayoutOutcome, PaneLayoutPane, PaneLayoutRect, PaneLayoutSnapshot, PaneLayoutSplit,
    PaneMoveBesideResult, PaneMoveToNewTabResult, PaneProcessInfo, PaneProcessInfoProcess,
    PaneReadOptions, PaneReadResult, PaneScrollInfo, PaneSwapResult, PaneTextPoint, PaneZoomResult,
    PluginActionInfo, PluginCommandLog, PluginInvocationContext, ReadOutcome, RecordedRequest,
    Reply, ReplyError, SessionSnapshot, SubscribeHandlers, TabCreateOptions, TabCreateResult,
    TabInfo, TabMoveResult, ToolDoor, WORKTREE_GIT_TIMEOUT_MS, WorkspaceCreateOptions,
    WorkspaceCreateResult, WorkspaceInfo, WorktreeCreateOptions, WorktreeExpectation, WorktreeInfo,
    WorktreeListResult, WorktreeOpenOptions, WorktreeOpenResult, WorktreeRemoveExpected,
    WorktreeRemoveResult, WorktreeSourceInfo, WriteOutcome, default_timeout_ms, fault_of,
    herdr_fault, herdr_rpc_count_requested, herdr_socket_path, is_older_herdr_error_id, read_reply,
    refuse_live_herdr, reply_line_limit, runtime_identity, socket_address_with,
    strip_vt_control_characters, terminal_attach_supported, transport_failure_code, viewport_top,
};
pub use test_session::{
    EnvMap, Platform, live_sessions_refused, same_socket, same_socket_with_cwd,
};
