#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod acp;
pub mod adapters;
pub mod claude;
pub mod error;
pub mod hub;
pub mod relay;

// Re-exports for downstream crates (`ovis-approvals-codex`, `ovis-prompt-detect`, `ovis-prompt-answer`).
pub use acp::{
    acp_card, acp_card_id, acp_card_kinds, acp_prompt, answer_acp_prompt, AcpCards, AcpClient,
};
pub use adapters::{
    approval_adapters, copilot_hub_adapter, omp_hub_adapter, pi_hub_adapter, CopilotHubAdapter,
    ExtensionHubAdapter, APPROVAL_ADAPTER_KINDS,
};
pub use claude::{
    claude_approvals, configured_status_line, permission_decision, posix_relative, request_of,
    setting_sources, shell_quote, ClaudeApprovals, SettingSource, CLAUDE_HOOK_MIN_VERSION,
    CLAUDE_PERMISSION_MATCHER, TOLD_TIMEOUT_S,
};
pub use error::ApprovalHubError;
pub use hub::{
    default_platform, held_approval_body, held_body, held_request_body, hub_address, pending_id,
    relay_command, showable, shows, spaced, ApprovalAdapter, ApprovalDecision, ApprovalDialog,
    ApprovalHub, ApprovalRequest, ApprovalSource, CommandEvent, ConversationDeltaEvent, DeltaKind,
    HeldApproval, HeldHandle, HeldQuestion, HookCommand, HubCallbacks, HubClock, HubOptions,
    HubRandom, ManualClock, NoopCallbacks, OsRandom, PaneContext, QuestionAnswer, SessionEvent,
    SimpleApprovalSource, SocketAction, SocketId, SystemClock, ToldMode, ToldSession, TurnEvent,
    CARD_BODY_MAX, EVENT_MAX, GRACE_MS, HELD_MS, INITIAL_SOCKETS_MAX, INITIAL_TIMEOUT_MS,
    KEY_SUFFIX, LAUNCHES_MAX, LAUNCH_LIST, SOCKET_NAME, SOCKET_PATH_MAX, STREAMS_PER_LAUNCH_MAX,
    STREAM_NONCES_MAX,
};
pub use relay::{
    aes_256_gcm_decrypt, aes_256_gcm_encrypt, bound_to, fill_random_bytes, format_answer_line,
    format_request_line, format_request_line_with_sealed, hex_encode, hmac_sha256, is_nonce,
    is_nonce_str, is_pid, key_digest, line_object, new_nonce, pid_value, preloaded, relay_options,
    seal, seal_with_iv, sealing_key, unseal, unseal_str, RelayOptions, RelaySide, LINE_MAX,
};
