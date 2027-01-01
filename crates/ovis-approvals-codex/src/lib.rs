#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod connection;
pub mod error;
pub mod fs_checks;
pub mod protocol;
pub mod servers;

pub use connection::{
    ChangeSettingsOutcome, CodexCallbacks, CodexConnection, ConversationsOutcome, DoneQuestion,
    NoopCodexCallbacks, OpId, PlanOutcome, ServedConversation, StartTurnOutcome, SteerOutcome,
    TurnEnd, TurnWaitId, UserInputAnswer,
};
pub use error::CodexApprovalsError;
pub use fs_checks::{
    launch_folder, launch_folder_with_fs, private_chain, private_folder, private_folder_with_fs,
    server_socket, server_socket_with_fs, CodexFs, EntryMeta, FolderStat, OsCodexFs,
};
pub use ovis_approvals_ext::codex_models::{model_page, CodexModel, CodexModelPage};
pub use ovis_approvals_ext::codex_status::{
    ask_of, token_context, CodexAsk, CodexQuestion, CodexQuestionOption, ServedStatus,
    ServedThreadSettings,
};
pub use ovis_conv_aux::pane_model::{
    ModelChangeTarget, PaneModelChoice, PaneModelEffort, PaneModelSelection, PaneModelState,
    PaneModelVia,
};
pub use protocol::{
    codex_answer, codex_answer_checked, codex_approval_source, codex_card, codex_decision,
    codex_decision_checked, codex_resume_argv, is_approval_method, is_plain_path, launcher_script,
    outside_version_warning, parse_user_agent_version, parse_version, permission_lines,
    server_args, shell_script, shell_words, supports_codex_server, FileChange, ServerArgs,
    APPROVAL_METHODS, COMMAND_MS, COMPLETED_KEPT, CONNECT_MS, DONE_KEPT, DONE_MS, LAUNCH_PREFIX,
    MEASURED_BELOW, MEASURED_FROM, MODEL_PAGES, SOCKET_LOOK_MS, SOCKET_NAME,
};
pub use servers::{CodexServers, CodexServersOptions};
