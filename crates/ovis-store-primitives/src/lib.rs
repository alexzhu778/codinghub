#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod file_attributes;
pub mod output_zstd;
pub mod preferences;
pub mod private_state;
pub mod project_favicon;
pub mod retention_budget;
pub mod session_resume;
pub mod state_document;

pub use error::StorePrimitivesError;
pub use file_attributes::{
    AttributeBackend, InMemoryAttributeBackend, LINUX_ACCESS_LIST, MACOS_EXTENDED_ACL, NO_ACL,
    UnsupportedAttributeBackend, copy_file_attributes, copy_file_attributes_bool,
    is_unsupported_errno,
};
pub use output_zstd::{
    EncodedOutputFrame, OutputZstd, PureRustZstdCompressor, TERMINAL_ZSTD, TERMINAL_ZSTD_MIN_BYTES,
    ZSTD_FRAME_MAGIC, ZSTD_LEVEL, ZSTD_OUT_BYTES, ZSTD_WINDOW_LOG, ZstdCompressor, offers_zstd,
    opens_zstd_stream,
};
pub use preferences::{
    AgentToolPolicyFile, HarnessToolLevel, HarnessToolSetting, MAX_MUTED_PANES, MAX_PINS,
    MAX_PREFERENCES_BYTES, MAX_TAB_LABEL_LENGTH, MAX_TAB_LABELS, PreferenceListener,
    PreferenceStore, PreferencesChange, PreferencesConflict, PreferencesConflictError,
    PreferencesHttpRequest, PreferencesHttpResponse, PreferencesPut, SHARED_SETTING_KEYS,
    STATE_ID_FILE, SharedPreferences, StateIdRead, cap_tab_labels, handle_preferences_request,
    harness_tool_default, harness_tool_off, harness_tool_setting, mirror_palette, next_tab_labels,
    normalize_theme_change, parse_harness_setting, parse_preferences_conflict,
    preferences_conflict, preferences_for_client, preferences_put_body, read_state_id,
    read_state_id_with_ops, shared_preferences_body, write_state_id, write_state_id_with_ops,
};
pub use private_state::{
    PrivateStateWrite, check_private_state, is_harmless_group, prepare_private_state,
    private_group, private_state_refusal, private_state_refusal_with_group, publish_private_state,
    sync_directory, write_private_state,
};
pub use project_favicon::{
    FAVICON_CANDIDATES, FileInfo, FileKind, LocatedFile, find_project_favicon,
    find_project_favicon_checked,
};
pub use retention_budget::{
    BudgetNode, MAX_RETENTION_DEPTH, check_retention_budget, check_retention_budget_graph,
    within_retention_budget,
};
pub use session_resume::{
    AgentSessionInfo, ResumeLock, ResumeLockRegistry, STORED_SESSION_ARG, SUPPORTED_ENGINES,
    is_supported_engine, is_valid_session_id, is_valid_stored_session_id, lock_session_resume,
    lock_session_resume_checked, resume_session_id, stored_session_arg, stored_session_of_launch,
};
pub use state_document::{
    DefaultStateDocumentOps, StateDocument, StateDocumentOps, current_utc_iso_millis, damaged_copy,
    format_corrupt_timestamp, holds_document, read_state_document, read_state_document_with_ops,
    set_aside_damaged, set_aside_damaged_now, set_aside_damaged_with_ops, write_state_document,
    write_state_document_with_ops,
};
