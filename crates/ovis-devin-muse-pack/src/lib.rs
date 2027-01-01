#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Devin CLI and Muse Code transcript readers, session resolvers, dialog parsers, and skill scanners.
//!
//! Pure-Rust port of 8 Ovis server modules:
//! - [`devin`] (`server/devin.ts`)
//! - [`devin_session`] (`server/devin-session.ts`)
//! - [`dialogs_devin`] (`server/dialogs/devin.ts`)
//! - [`skills_devin`] (`server/skills/devin.ts`)
//! - [`skill_invocations_devin`] (`server/skill-invocations/devin.ts`)
//! - [`muse`] (`server/muse.ts`)
//! - [`muse_store`] (`server/muse-store.ts`)
//! - [`dialogs_muse_record`] (`server/dialogs/muse-record.ts`)

pub mod devin;
pub mod devin_session;
pub mod dialogs_devin;
pub mod dialogs_muse_record;
pub mod error;
pub mod muse;
pub mod muse_store;
pub mod skill_invocations_devin;
pub mod skills_devin;

pub use devin::{
    DevinAncestryNode, DevinHistoryTracker, DevinMessageNodeRow, DevinPage, DevinPageOptions,
    DevinSessionRecord, DevinSessionRow, DevinStore, DevinToolCallStateRow, DevinToolState,
    MAX_BYTES, MAX_NODES, MAX_SAFE_INTEGER, MAX_TEXT, MemoryDevinStore, default_devin_db_path,
    default_devin_db_path_with, devin_conversation, forget_devin_state, is_safe_integer,
};
pub use devin_session::{
    DevinLockProof, DevinProc, LocalDevinProc, ProcStat, devin_lock_proof, devin_session_for_pane,
    is_devin_process, is_devin_process_for_platform,
};
pub use dialogs_devin::{devin_dialog_readers, parse_devin_trust};
pub use dialogs_muse_record::{
    MUSE_RECORD, MuseRecord, muse_after_re, muse_dialog_re, muse_lead_re,
};
pub use error::{DevinError, DevinLockError, DevinStoreError, MuseLogUnreadable, MuseUnavailable};
pub use muse::{
    MuseResult, muse_model, muse_prompt, muse_result, muse_session, muse_tool_output,
    parse_muse_transcript,
};
pub use muse_store::{
    MuseBinding, MuseLock, MuseMissCache, MuseOwner, default_muse_data, default_muse_data_with,
    forget_muse_miss_cache, is_muse_executable, muse_session_for, muse_session_live, now_epoch_ms,
    parse_muse_lock, resolve_muse_binding, resolve_muse_session, scan_store,
};
pub use skill_invocations_devin::{
    devin_prompt_skill, devin_session_skills, devin_tool_skill, devin_user_text,
};
pub use skills_devin::{devin_command_source, devin_pane_commands};
