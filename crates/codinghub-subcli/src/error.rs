//! Structured subcli error: machine-readable `code`, human `message`,
//! process `exit_code`, plus the legacy JS `reason` string where the old
//! `scripts/subcli/worktree.mjs` structured failures carried one
//! (e.g. `dirty_base`, `secret_in_diff`, `merge_conflict`).
//!
//! Exit-code alignment (Stage 185 contract erratum 9 + legacy
//! `scripts/subcli.mjs` / `scripts/subcli/worktree.mjs`):
//! - `SUBCLI_FORBIDDEN` -> 2 (nested subcli; never the Stage 184 temporary
//!   `FORBIDDEN_SUBCLI`/4)
//! - `FORBIDDEN_VERIFIER_SUBCLI` -> 4 (verifier seat invoking subcli)
//! - `INVALID_PARAMS` -> 2, `STATE_INVALID` / `DIRTY_BASE` /
//!   `MERGE_CONFLICT` / `SECRET_GATE_BLOCKED` -> 4,
//!   `CONCURRENCY_LIMIT` -> 5, `KICKOFF_REQUIRED` -> 6.
//!
//! RPC-side codes shared with `codinghub-rpc-types` keep that crate's
//! exit mapping (`NOT_FOUND` -> 1 there); the CLI job-not-found path
//! historically exits 4, exposed as [`SubcliError::not_found_cli`].

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Error codes used by this crate (wire strings).
pub mod codes {
    pub const SUBCLI_FORBIDDEN: &str = "SUBCLI_FORBIDDEN";
    pub const FORBIDDEN_VERIFIER_SUBCLI: &str = "FORBIDDEN_VERIFIER_SUBCLI";
    pub const INVALID_PARAMS: &str = "INVALID_PARAMS";
    pub const CONCURRENCY_LIMIT: &str = "CONCURRENCY_LIMIT";
    pub const KICKOFF_REQUIRED: &str = "KICKOFF_REQUIRED";
    pub const DIRTY_BASE: &str = "DIRTY_BASE";
    pub const MERGE_CONFLICT: &str = "MERGE_CONFLICT";
    pub const SECRET_GATE_BLOCKED: &str = "SECRET_GATE_BLOCKED";
    pub const STATE_INVALID: &str = "STATE_INVALID";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const PROJECT_NOT_FOUND: &str = "PROJECT_NOT_FOUND";
    pub const ROLE_UNMAPPED: &str = "ROLE_UNMAPPED";
    pub const CALLER_UNVERIFIED: &str = "CALLER_UNVERIFIED";
    pub const ROLE_FORBIDDEN: &str = "ROLE_FORBIDDEN";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
    pub const POLICY_INVALID: &str = "POLICY_INVALID";
    pub const IO_ERROR: &str = "IO_ERROR";
}

/// Every known subcli-specific code paired with its exit code.
pub const SUBCLI_EXIT_CODES: &[(&str, i32)] = &[
    (codes::SUBCLI_FORBIDDEN, 2),
    (codes::FORBIDDEN_VERIFIER_SUBCLI, 4),
    (codes::INVALID_PARAMS, 2),
    (codes::CONCURRENCY_LIMIT, 5),
    (codes::KICKOFF_REQUIRED, 6),
    (codes::DIRTY_BASE, 4),
    (codes::MERGE_CONFLICT, 4),
    (codes::SECRET_GATE_BLOCKED, 4),
    (codes::STATE_INVALID, 4),
    (codes::NOT_FOUND, 1),
    (codes::PROJECT_NOT_FOUND, 3),
    (codes::ROLE_UNMAPPED, 3),
    (codes::CALLER_UNVERIFIED, 4),
    (codes::ROLE_FORBIDDEN, 4),
    (codes::INTERNAL_ERROR, 1),
    (codes::POLICY_INVALID, 2),
    (codes::IO_ERROR, 4),
];

/// Exit code for a known code, falling back to the shared
/// `codinghub-rpc-types` table, then 1.
pub fn exit_code_for_code(code: &str) -> i32 {
    if let Some((_, exit_code)) = SUBCLI_EXIT_CODES.iter().find(|(known, _)| *known == code) {
        return *exit_code;
    }
    codinghub_rpc_types::error::exit_code_for_code(code).unwrap_or(1)
}

/// Crate error type returned by every fallible public function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubcliError {
    /// Machine-readable error code (see [`codes`]).
    pub code: String,
    /// Human-readable message (never echoes credential values).
    pub message: String,
    /// Process exit code mapped from `code`.
    pub exit_code: i32,
    /// Legacy structured-failure reason (JS `reason` field) when the
    /// originating layer carried one; defaults to the lowercased code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional structured details (e.g. conflict files, secret hits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl SubcliError {
    /// Builds an error with explicit code/message/exit code.
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        let code = code.into();
        Self {
            reason: Some(code.to_lowercase()),
            code,
            message: message.into(),
            exit_code,
            details: None,
        }
    }

    /// Builds an error deriving the exit code from [`exit_code_for_code`].
    pub fn for_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let exit_code = exit_code_for_code(&code);
        Self::new(code, message, exit_code)
    }

    /// Sets the legacy `reason` string.
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// Attaches structured details.
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// `SUBCLI_FORBIDDEN` (exit 2): caller is inside a subcli job.
    pub fn subcli_forbidden(message: impl Into<String>) -> Self {
        Self::for_code(codes::SUBCLI_FORBIDDEN, message)
    }

    /// `FORBIDDEN_VERIFIER_SUBCLI` (exit 4): verifier seat invoking subcli.
    pub fn forbidden_verifier(message: impl Into<String>) -> Self {
        Self::for_code(codes::FORBIDDEN_VERIFIER_SUBCLI, message)
    }

    /// `INVALID_PARAMS` (exit 2).
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::for_code(codes::INVALID_PARAMS, message)
    }

    /// `CONCURRENCY_LIMIT` (exit 5).
    pub fn concurrency_limit(message: impl Into<String>) -> Self {
        Self::for_code(codes::CONCURRENCY_LIMIT, message)
    }

    /// `KICKOFF_REQUIRED` (exit 6).
    pub fn kickoff_required(message: impl Into<String>) -> Self {
        Self::for_code(codes::KICKOFF_REQUIRED, message)
    }

    /// `DIRTY_BASE` (exit 4): main tree has uncommitted changes.
    pub fn dirty_base(message: impl Into<String>) -> Self {
        Self::for_code(codes::DIRTY_BASE, message)
    }

    /// `MERGE_CONFLICT` (exit 4).
    pub fn merge_conflict(message: impl Into<String>) -> Self {
        Self::for_code(codes::MERGE_CONFLICT, message)
    }

    /// `SECRET_GATE_BLOCKED` (exit 4): merge diff secret gate hit.
    pub fn secret_gate_blocked(message: impl Into<String>) -> Self {
        Self::for_code(codes::SECRET_GATE_BLOCKED, message)
    }

    /// `STATE_INVALID` (exit 4): job/merge state does not allow the op.
    pub fn state_invalid(message: impl Into<String>) -> Self {
        Self::for_code(codes::STATE_INVALID, message).with_reason("state_invalid")
    }

    /// RPC-style `NOT_FOUND` (exit 1).
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::for_code(codes::NOT_FOUND, message)
    }

    /// CLI job-not-found: code `NOT_FOUND` but legacy CLI exit 4
    /// (`scripts/subcli.mjs` `fail(4, '未找到任务 …')`).
    pub fn not_found_cli(message: impl Into<String>) -> Self {
        Self::new(codes::NOT_FOUND, message, 4).with_reason("not_found")
    }

    /// `PROJECT_NOT_FOUND` (exit 3).
    pub fn project_not_found(message: impl Into<String>) -> Self {
        Self::for_code(codes::PROJECT_NOT_FOUND, message)
    }

    /// `CALLER_UNVERIFIED` (exit 4): no core-verified caller identity
    /// was supplied (C1410 #1; never silently assume `human`).
    pub fn caller_unverified(message: impl Into<String>) -> Self {
        Self::for_code(codes::CALLER_UNVERIFIED, message)
    }

    /// `ROLE_FORBIDDEN` (exit 4): caller may not manage this job/command.
    pub fn role_forbidden(message: impl Into<String>) -> Self {
        Self::for_code(codes::ROLE_FORBIDDEN, message)
    }

    /// CLI-surface `ROLE_FORBIDDEN` with the legacy CLI exit code 2
    /// (`scripts/subcli.mjs` `fail(2, '越权：…')` family).
    pub fn role_forbidden_cli(message: impl Into<String>) -> Self {
        Self::new(codes::ROLE_FORBIDDEN, message, 2)
    }

    /// Generic worktree-layer failure with an explicit legacy reason.
    pub fn worktree(reason: &str, message: impl Into<String>) -> Self {
        Self::new(codes::STATE_INVALID, message, 4).with_reason(reason.to_string())
    }

    /// Wraps an I/O error as `IO_ERROR` (exit 4).
    pub fn io(message: impl Into<String>) -> Self {
        Self::for_code(codes::IO_ERROR, message)
    }
}

impl Default for SubcliError {
    fn default() -> Self {
        Self::for_code(codes::INTERNAL_ERROR, "internal error")
    }
}

impl fmt::Display for SubcliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for SubcliError {}

impl From<std::io::Error> for SubcliError {
    fn from(err: std::io::Error) -> Self {
        Self::io(err.to_string())
    }
}

impl From<codinghub_rpc_types::CoreRpcError> for SubcliError {
    fn from(err: codinghub_rpc_types::CoreRpcError) -> Self {
        Self::new(err.code, err.message, err.exit_code)
    }
}

impl From<serde_json::Error> for SubcliError {
    fn from(err: serde_json::Error) -> Self {
        Self::invalid_params(err.to_string()).with_reason("json_error")
    }
}

/// Convenience result alias.
pub type SubcliResult<T> = Result<T, SubcliError>;
