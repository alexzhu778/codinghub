#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Pure-Rust 1:1 port of the 3 OpenCode core modules from Ovis `v0.5.16`:
//!
//! - [`opencode`] (`server/opencode.ts`) — OpenCode v2/v1 session paging, record/turn folding,
//!   tool output & image lookups, tabs config parsing, terminal title matching, and fresh-session detection.
//! - [`opencode_native`] (`server/opencode-native.ts`) — OpenCode v2 verified pane tracking,
//!   event stream lifecycle, catalog caching, live conversation deltas, and native command watches.
//! - [`opencode_prompt`] (`server/opencode-prompt.ts`) — Per-pane prompt state, out-of-order
//!   snapshot reconciliation, TTL pruning, and OpenCode form/permission card routing.
//!
//! Strictly scoped to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`), with zero C dependencies, zero network calls, and zero external
//! processes.
//!
//! # Minimal Example
//!
//! ```
//! use std::collections::HashMap;
//! use ovis_opencode_core::{
//!     opencode_database_path, opencode_record_inline, opencode_turns, opencode_terminal_title,
//!     OpenCodePromptState,
//! };
//! use serde_json::json;
//!
//! let mut env = HashMap::new();
//! env.insert("XDG_DATA_HOME".to_string(), "/tmp/data".to_string());
//! assert_eq!(
//!     opencode_database_path(&env, "/home/user").as_deref(),
//!     Some("/tmp/data/opencode/opencode.db")
//! );
//!
//! let user_data = json!({ "time": { "created": 1_791_363_600_000_i64 }, "text": "Hello" })
//!     .as_object()
//!     .cloned()
//!     .unwrap_or_default();
//! let asst_data = json!({
//!     "time": { "created": 1_791_363_601_000_i64, "completed": 1_791_363_602_000_i64 },
//!     "content": [{ "type": "text", "text": "Hi there!" }],
//!     "finish": "stop"
//! })
//! .as_object()
//! .cloned()
//! .unwrap_or_default();
//!
//! let turns = opencode_turns(&[
//!     opencode_record_inline("msg_1", "user", &user_data),
//!     opencode_record_inline("msg_2", "assistant", &asst_data),
//! ]);
//! assert_eq!(turns.len(), 2);
//! assert_eq!(opencode_terminal_title("Short"), "OC | Short");
//!
//! let mut prompt_state = OpenCodePromptState::new();
//! let entry = prompt_state.begin("pane_1", "ses_abc123", 1_000);
//! assert_eq!(entry.session_id, "ses_abc123");
//! ```

pub mod error;
pub mod opencode;
pub mod opencode_native;
pub mod opencode_prompt;
pub mod store;

pub use error::OpenCodeError;
pub use opencode::{
    BUSY_TIMEOUT_MS, DecodedImage, FreshSessionHost, MAX_PAGE_PROMPTS, MAX_V1_BYTES, MAX_V1_ROWS,
    NOTICE_CHARS, OPENCODE_LAST_SEEN_SOURCE, OPENCODE_WINDOW_BYTES, OpenCodeConversationReader,
    OpencodeAnswer, OpencodePage, OpencodePageData, OpencodeRecord, RootSessionInfo,
    is_valid_message_id, is_valid_session_id, no_session_folder, opencode_database_path,
    opencode_fresh_session, opencode_image_ref_re, opencode_read_key, opencode_record,
    opencode_record_inline, opencode_session_id, opencode_session_on_screen,
    opencode_skill_invocation, opencode_tabs_on, opencode_tabs_on_with_reader,
    opencode_terminal_title, opencode_tool_ref_re, opencode_turns, page_start,
};
pub use opencode_native::{
    BoundOpenCodeService, CATALOG_MAX, EARLY_MAX, NativeHold, OpenCodeCatalog,
    OpenCodeCatalogCommand, OpenCodeCatalogSkill, OpenCodeEvent, OpenCodeNativeBackend,
    OpenCodeNativeRuntime, OpenCodeNativeState, OpenCodeService, OpenCodeServiceConfig,
    PANE_VERIFIED_MS, PaneProcessSummary, SkillsToTypeResult, WATCH_MAX, WATCH_MS, WatchHandle,
    delta_from_open_code_event, is_prompt_change_event, open_code_catalog_rows_from_catalog,
    open_code_prompt_texts, prompt_event_session, skills_not_attached,
};
pub use opencode_prompt::{
    FormAnswerOutcome, MAX_PERMISSION_COMMAND_CHARS, OpenCodeFormAnswerValue, OpenCodeFormDraft,
    OpenCodeFormField, OpenCodeFormFieldOption, OpenCodeFormInfo, OpenCodePermissionRequest,
    OpenCodePermissionSource, OpenCodePromptCheckpoint, OpenCodePromptEntry, OpenCodePromptState,
    PROMPT_ENTRY_MAX, PROMPT_ENTRY_TTL_MS, apply_opencode_form_answer, build_opencode_form_card,
    build_opencode_permission_card, form_fields_signature, is_valid_question_form,
    open_code_permissions_read, opencode_auth_header,
};
pub use store::{
    MemoryOpenCodeStore, MemoryStoreRegistry, MemoryStoreState, MetadataRowHeader, OpenCodeStore,
    OpenCodeStoreProvider, OpencodeRowSize, PartAggregateStats, RowMeta, SessionHeader,
    SessionMessageRow, SessionMessageStats, StoreError, StoreFlavor, StoredBlob, V1MessageRow,
    V1PartRow, V1SessionStats,
};

/// The 9 engines retained after engine-scope trimming.
pub const SUPPORTED_ENGINES: [&str; 9] = [
    "agy", "claude", "codex", "grok", "kimi", "omp", "opencode", "pi", "zcode",
];

/// Validates that `engine` is one of the 9 supported engines.
pub fn validate_supported_engine(engine: &str) -> Result<&'static str, OpenCodeError> {
    SUPPORTED_ENGINES
        .iter()
        .copied()
        .find(|&e| e == engine)
        .ok_or_else(|| OpenCodeError::UnsupportedEngine(engine.to_owned()))
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_doctest {}
