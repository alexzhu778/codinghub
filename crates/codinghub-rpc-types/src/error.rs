//! Core RPC error type and the error-code -> exit-code table.
//!
//! Sources: `crates/codinghub-core/src/lib.rs` (Stage 184 codes and
//! constructors), `core/l3/methods.mjs:287-305`, `scripts/identity.mjs:135-142`,
//! `scripts/decision.mjs:376-435`, `crates/codinghub-core/src/rpc_server.rs:1048-1054`,
//! `crates/codinghub-core/src/ops_runner.rs:271-290` and
//! `scripts/subcli.mjs:327-355,969-976` (kickoff gate returns exit 6).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Error codes and their exit-code mapping (Stage 184 baseline plus the
/// Stage 185 additions). Each constant is the wire `code` string.
pub mod codes {
    /// Resource not found (exit 1).
    pub const NOT_FOUND: &str = "NOT_FOUND";
    /// Internal error (exit 1).
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
    /// Invalid params (exit 2).
    pub const INVALID_PARAMS: &str = "INVALID_PARAMS";
    /// Idempotency conflict (exit 2).
    pub const IDEMPOTENCY_CONFLICT: &str = "IDEMPOTENCY_CONFLICT";
    /// Unknown method (exit 2).
    pub const UNKNOWN_METHOD: &str = "UNKNOWN_METHOD";
    /// Method not found in the allowlist (exit 2).
    pub const METHOD_NOT_FOUND: &str = "METHOD_NOT_FOUND";
    /// Subcli child task forbidden from calling host collaboration commands
    /// (exit 2; Stage 185 Erratum 9 / `C1398`, `core/l3/methods.mjs:287-305`,
    /// `scripts/identity.mjs:135-142`; replaces Stage 184's temporary
    /// `FORBIDDEN_SUBCLI`/4).
    pub const SUBCLI_FORBIDDEN: &str = "SUBCLI_FORBIDDEN";
    /// Decision caller forbidden (exit 2; `scripts/decision.mjs:376-435`).
    pub const DECISION_FORBIDDEN: &str = "DECISION_FORBIDDEN";
    /// Core unavailable (exit 3).
    pub const CORE_UNAVAILABLE: &str = "CORE_UNAVAILABLE";
    /// Project not found (exit 3).
    pub const PROJECT_NOT_FOUND: &str = "PROJECT_NOT_FOUND";
    /// Caller role cannot be mapped to a roster seat (exit 3).
    pub const ROLE_UNMAPPED: &str = "ROLE_UNMAPPED";
    /// Method disabled by configuration (exit 3).
    pub const METHOD_DISABLED: &str = "METHOD_DISABLED";
    /// Protocol version unsupported (exit 3).
    pub const PROTOCOL_UNSUPPORTED: &str = "PROTOCOL_UNSUPPORTED";
    /// Too many stream subscribers (exit 3).
    pub const TOO_MANY_SUBSCRIBERS: &str = "TOO_MANY_SUBSCRIBERS";
    /// Test-mode write guard blocked the call (exit 3).
    pub const TEST_GUARD_BLOCKED: &str = "TEST_GUARD_BLOCKED";
    /// `CODINGHUB_TEST=1` without an explicit core socket (exit 3;
    /// `crates/codinghub-core/src/lib.rs` socket resolution).
    pub const E_CORE_SOCK_TEST_UNSET: &str = "E_CORE_SOCK_TEST_UNSET";
    /// Caller identity could not be verified (exit 4).
    pub const CALLER_UNVERIFIED: &str = "CALLER_UNVERIFIED";
    /// No matching record (exit 4).
    pub const NO_MATCH: &str = "NO_MATCH";
    /// Role forbidden by roster policy (exit 4; split from
    /// [`SUBCLI_FORBIDDEN`] (2) and [`FORBIDDEN_VERIFIER_SUBCLI`] (4) per
    /// Stage 185 Erratum 9 / `C1398`).
    pub const ROLE_FORBIDDEN: &str = "ROLE_FORBIDDEN";
    /// Verifier seat forbidden from invoking subcli (exit 4;
    /// `crates/codinghub-core/src/ops_runner.rs:271-290`, Erratum 9 / `C1398`).
    pub const FORBIDDEN_VERIFIER_SUBCLI: &str = "FORBIDDEN_VERIFIER_SUBCLI";
    /// Duplicate live terminals for one seat (exit 4).
    pub const DUPLICATE_LIVE_TERMINALS: &str = "DUPLICATE_LIVE_TERMINALS";
    /// Mail landed in the dead-letter box (exit 4).
    pub const MAIL_DEAD: &str = "MAIL_DEAD";
    /// Mail enqueue failed (exit 4).
    pub const MAIL_ENQUEUE_FAILED: &str = "MAIL_ENQUEUE_FAILED";
    /// Coordinate id allocation failed (exit 4).
    pub const COORD_ALLOCATE_FAILED: &str = "COORD_ALLOCATE_FAILED";
    /// Ops script execution failed (exit 4).
    pub const OPS_FAILED: &str = "OPS_FAILED";
    /// Lock conflict (exit 5).
    pub const LOCK_CONFLICT: &str = "LOCK_CONFLICT";
    /// Rotate state machine mismatch (exit 5).
    pub const ROTATE_STATE_MISMATCH: &str = "ROTATE_STATE_MISMATCH";
    /// Quota exhausted (exit 6).
    pub const QUOTA_EXHAUSTED: &str = "QUOTA_EXHAUSTED";
    /// Subcli kickoff (leader start-signal) required before a write job
    /// (exit 6; `scripts/subcli.mjs:327-355,969-976`).
    pub const KICKOFF_REQUIRED: &str = "KICKOFF_REQUIRED";
    /// Timeout (exit 124).
    pub const TIMEOUT: &str = "TIMEOUT";
    /// Transitional bridge timeout (exit 124).
    pub const BRIDGE_TIMEOUT: &str = "BRIDGE_TIMEOUT";

    /// Every known code paired with its exit code, in declaration order.
    pub const ALL: &[(&str, i32)] = &[
        (NOT_FOUND, 1),
        (INTERNAL_ERROR, 1),
        (INVALID_PARAMS, 2),
        (IDEMPOTENCY_CONFLICT, 2),
        (UNKNOWN_METHOD, 2),
        (METHOD_NOT_FOUND, 2),
        (SUBCLI_FORBIDDEN, 2),
        (DECISION_FORBIDDEN, 2),
        (CORE_UNAVAILABLE, 3),
        (PROJECT_NOT_FOUND, 3),
        (ROLE_UNMAPPED, 3),
        (METHOD_DISABLED, 3),
        (PROTOCOL_UNSUPPORTED, 3),
        (TOO_MANY_SUBSCRIBERS, 3),
        (TEST_GUARD_BLOCKED, 3),
        (E_CORE_SOCK_TEST_UNSET, 3),
        (CALLER_UNVERIFIED, 4),
        (NO_MATCH, 4),
        (ROLE_FORBIDDEN, 4),
        (FORBIDDEN_VERIFIER_SUBCLI, 4),
        (DUPLICATE_LIVE_TERMINALS, 4),
        (MAIL_DEAD, 4),
        (MAIL_ENQUEUE_FAILED, 4),
        (COORD_ALLOCATE_FAILED, 4),
        (OPS_FAILED, 4),
        (LOCK_CONFLICT, 5),
        (ROTATE_STATE_MISMATCH, 5),
        (QUOTA_EXHAUSTED, 6),
        (KICKOFF_REQUIRED, 6),
        (TIMEOUT, 124),
        (BRIDGE_TIMEOUT, 124),
    ];
}

/// Returns the exit code for a known error `code`, or `None` when the code
/// is not in the table (Stage 184 baseline + Stage 185 additions).
pub fn exit_code_for_code(code: &str) -> Option<i32> {
    codes::ALL
        .iter()
        .find(|(known, _)| *known == code)
        .map(|(_, exit_code)| *exit_code)
}

/// Core RPC error object carried in `RpcResponse.error`.
///
/// Mirrors `CoreRpcError` in `crates/codinghub-core/src/lib.rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreRpcError {
    /// Machine-readable error code (see [`codes`]).
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Process exit code mapped from `code` (see [`exit_code_for_code`]).
    pub exit_code: i32,
    /// Optional structured details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl CoreRpcError {
    /// Builds an error with an explicit code, message and exit code.
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
            details: None,
        }
    }

    /// Builds an error deriving the exit code from [`exit_code_for_code`]
    /// (unknown codes fall back to exit 1).
    pub fn for_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        let exit_code = exit_code_for_code(&code).unwrap_or(1);
        Self::new(code, message, exit_code)
    }

    /// Attaches structured `details` and returns `self`.
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// `INVALID_PARAMS` (exit 2).
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::for_code(codes::INVALID_PARAMS, message)
    }

    /// `NOT_FOUND` (exit 1).
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::for_code(codes::NOT_FOUND, message)
    }

    /// `NO_MATCH` (exit 4).
    pub fn no_match(message: impl Into<String>) -> Self {
        Self::for_code(codes::NO_MATCH, message)
    }

    /// `CORE_UNAVAILABLE` (exit 3).
    pub fn core_unavailable(message: impl Into<String>) -> Self {
        Self::for_code(codes::CORE_UNAVAILABLE, message)
    }

    /// `PROTOCOL_UNSUPPORTED` (exit 3).
    pub fn protocol_unsupported(message: impl Into<String>) -> Self {
        Self::for_code(codes::PROTOCOL_UNSUPPORTED, message)
    }

    /// `CALLER_UNVERIFIED` (exit 4).
    pub fn caller_unverified(message: impl Into<String>) -> Self {
        Self::for_code(codes::CALLER_UNVERIFIED, message)
    }

    /// `TOO_MANY_SUBSCRIBERS` (exit 3).
    pub fn too_many_subscribers(message: impl Into<String>) -> Self {
        Self::for_code(codes::TOO_MANY_SUBSCRIBERS, message)
    }

    /// `INTERNAL_ERROR` (exit 1).
    pub fn internal(message: impl Into<String>) -> Self {
        Self::for_code(codes::INTERNAL_ERROR, message)
    }
}

impl Default for CoreRpcError {
    fn default() -> Self {
        Self::internal("internal error")
    }
}

impl std::fmt::Display for CoreRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for CoreRpcError {}
