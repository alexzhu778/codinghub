//! Lifecycle error type and constructors.
//!
//! The canonical error shape is [`CoreRpcError`] from
//! `codinghub_rpc_types` (shared `code` / `message` / `exitCode` wire
//! contract). This module mirrors the JS engine helpers in
//! `core/l2/schedules.mjs` (`makeError` / `invalidParams` / `notFound`,
//! lines 13-27): validation failures are `INVALID_PARAMS` (exit 2) and
//! missing tasks are `NOT_FOUND` (exit 1).

use codinghub_rpc_types::{CoreRpcError, codes};

/// Error type used throughout this crate (alias of the shared RPC error).
pub type LifecycleError = CoreRpcError;

/// Result alias used throughout this crate.
pub type LifecycleResult<T> = Result<T, CoreRpcError>;

/// JS `makeError(code, message, exitCode)`: builds a coded error with an
/// explicit exit code.
pub fn make_error(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> CoreRpcError {
    CoreRpcError::new(code, message, exit_code)
}

/// JS `invalidParams(message)`: `INVALID_PARAMS` (exit 2).
pub fn invalid_params(message: impl Into<String>) -> CoreRpcError {
    CoreRpcError::new(codes::INVALID_PARAMS, message, 2)
}

/// JS `notFound(message)`: `NOT_FOUND` (exit 1).
pub fn not_found(message: impl Into<String>) -> CoreRpcError {
    CoreRpcError::new(codes::NOT_FOUND, message, 1)
}

/// Internal failure (exit 1), e.g. an I/O error while persisting a store.
pub fn internal(message: impl Into<String>) -> CoreRpcError {
    CoreRpcError::new(codes::INTERNAL_ERROR, message, 1)
}

/// Test-mode write guard block (exit 3, `TEST_GUARD_BLOCKED`).
pub fn test_guard_blocked(message: impl Into<String>) -> CoreRpcError {
    CoreRpcError::new(codes::TEST_GUARD_BLOCKED, message, 3)
}

