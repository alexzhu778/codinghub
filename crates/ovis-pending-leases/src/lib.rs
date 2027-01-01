#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

//! Pending-message leases, left-lease handling, identity-race protection, receipt resume
//! ledgers, OMP/Claude dialog wait coordination, and the complete [`PendingController`] facade
//! (`server/core/pending.ts` Part 2, aggregating and re-exporting `ovis-pending-queue`).
//!
//! Strictly scoped to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`,
//! `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini` exception (`omo-holder`
//! pruned).
//!
//! # Example
//!
//! ```
//! use ovis_core_terminals::SightingFacts;
//! use ovis_pending_leases::{
//!     DeliveryMode, PendingActionFrame, PendingActionKind, SubmitFrame, is_valid_command_key,
//!     pending_lease_guard, request_fingerprint, resume_key, validate_pending_action_frame,
//!     validate_submit_frame,
//! };
//!
//! let facts = SightingFacts {
//!     attached: true,
//!     origin: true,
//!     same_attachment: true,
//!     same_pty: true,
//!     same_claim: true,
//!     claimed: true,
//!     member: true,
//!     ready: true,
//!     held: false,
//!     current_held: false,
//!     mirror: false,
//!     cols: Some(80),
//! };
//! assert!(pending_lease_guard(&facts));
//!
//! let submit = SubmitFrame::new(1, "p1", "hello", "hello", Some(DeliveryMode::Queue));
//! assert_eq!(validate_submit_frame(&submit), Ok(DeliveryMode::Queue));
//! assert_eq!(request_fingerprint(&submit, false).len(), 64);
//!
//! let action = PendingActionFrame::new(2, "p1", "msg-1", PendingActionKind::Steer);
//! assert_eq!(validate_pending_action_frame(&action), Ok(PendingActionKind::Steer));
//!
//! assert!(is_valid_command_key("12345678-1234-4123-8123-123456789abc"));
//! assert_eq!(
//!     resume_key(Some("dev-1"), Some("tab-1")).as_deref(),
//!     Some(r#"["dev-1","tab-1"]"#)
//! );
//! ```

pub mod controller;
pub mod first_message;
pub mod frames;
pub mod host;
pub mod receipts;
pub mod waits;

// Aggregate & re-export the complete `ovis-pending-queue` public API so callers of
// `ovis-pending-leases` get the full `server/core/pending.ts` surface from one crate.
pub use ovis_pending_queue::*;

pub use controller::{FirstMessageRequester, PendingController};
pub use first_message::{
    AskedState, BindOutcome, EarlyPaneEvent, FirstMessageAskId, FirstMessageTracker,
};
pub use frames::{
    DeliveryMode, HeldPart, MAX_SAFE_INTEGER, MIN_SAFE_INTEGER, PendingActionFrame,
    PendingActionKind, PendingRemovalFrame, PendingServerFrame, SubmitFrame, SubmitValidationError,
    is_safe_integer, is_valid_command_key, request_fingerprint, sha256_hex,
    validate_pending_action_frame, validate_submit_frame,
};
pub use host::{
    ImmediateSubmitRequest, ImmediateSubmitResult, LeaseTable, PendingLeasesHost, SightingSnapshot,
    pending_lease_guard,
};
pub use receipts::{
    CommandPendingSummary, CommandReceipt, CompletedEntry, CompletedOutcome, ReceiptLedger,
    ResumePart, build_held_part, resume_key,
};
pub use waits::{ClaudeDialogWait, OmpWaitEntry, WaitTracker};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub mod readme_doctest {}
