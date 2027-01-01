#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod acp;
pub mod agent_task_session;
pub mod agent_tasks;
pub mod background_agent;
pub mod error;

pub use acp::children::{
    ACP_LABEL, AcpCapabilities, AcpChild, AcpChildren, AcpChildrenConfig, AcpHc, AcpRuntimeHooks,
    AcpStart, CHILD_FILE, ChildInfo, ChildStatusSnapshot, ChildrenOfResult, DAEMON_SOCKET,
    HcTerminal, KEEPER_END_MS, LIMIT_LABEL, MachineExecParams, MachineExecResult, McpServerConfig,
    McpServerEnv, OwnDaemon, PANE_NAME_LABEL, RUN_LABEL, SESSION_MS, SOCKET_MS, SOCKET_PATH_MAX,
    SessionOpenState, TAB_NAME_LABEL, TerminalRunParams, build_keeper_argv, build_terminal_labels,
    decode_version_output, is_valid_child_id, owned, read_child_info, runs_keeper,
    session_open_state, validate_socket_path,
};
pub use acp::keeper_bin::{
    BinaryProbe, BinaryVerdict, KEEPER_PROBE_TIMEOUT_MS, KEEPER_USAGE_PREFIX, KEEPER_WHAT,
    KeeperBinPaths, OVIS_ACP_KEEPER_BIN_ENV, ProbeOutcome, ProbeRunOutput, answers_usage,
    exit_text, installed_binary_digest, installed_binary_vouched, resolve_acp_keeper_bin,
};
pub use acp::keeper_process::{
    ProbeKeeperLiveness, ProcessProbe, StaticProcessProbe, keeper_running, read_keeper_pid,
};
pub use acp::question_form::{
    QuestionAudience, QuestionChoice, QuestionField, ValidatedQuestionForm, has_question_forms,
    question_form, showable,
};
pub use acp::questions::{
    AnswerOutcome, CurrentQuestion, KeeperQuestions, QUESTION_WINDOW_MS, QuestionInput,
    QuestionOutcome, QuestionReply, QuestionRespondResult, QuestionResponseStep, Row, respond_with,
};
pub use agent_task_session::{
    AgentTaskSessionResolver, AgyStoreMatch, GrokSessionMatch, MuseBindingMatch,
    resolve_agent_tasks,
};
pub use agent_tasks::{
    ALLOWED_ENGINES, AgentTaskEvent, AgentTaskStatus, NoopPiRunProvider, POLL_MS, PiRunInfo,
    PiRunProvider, READ_CHUNK, RESOLVE_MS, RETRY_MS, ResolvedAgentTasks, TaskAgent, TrackLookup,
    TrackStart, holds_task_turn, is_task_agent, list_only_agent, outran, session_of,
};
pub use background_agent::{
    ApiErrorBody, ApiErrorDetail, BACKGROUND_AGENT_PATH, BackgroundAgentDeps,
    BackgroundAgentRequest, BackgroundAgentResponse, BackgroundAgentResponseBody,
    OpencodeAgentDetailResult, OpencodeDetailRefusal, OpencodeSessionInfo,
    PaneBackgroundAgentDetail, PaneLookupError, handle_background_agent_request,
};
pub use error::{
    AcpStartFailed, AcpStartFailedReason, AcpTasksError, AcpUnavailable, AcpUnavailableReason,
    KeeperBinError,
};
