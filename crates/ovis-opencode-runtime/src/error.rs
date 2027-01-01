//! Strongly-typed errors for `ovis-opencode-runtime`.

use std::path::PathBuf;
use thiserror::Error;

/// Error type for OpenCode service discovery, HTTP/SSE transport, and subagent store operations.
#[derive(Debug, Error)]
pub enum OpenCodeRuntimeError {
    /// Underlying filesystem or I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// `service.json` is not a regular file (e.g., FIFO, directory, or socket).
    #[error("service file is not a regular file: {}", path.display())]
    NotRegularFile { path: PathBuf },

    /// `service.json` exceeds the 64 KiB size limit.
    #[error("service file exceeds {max_bytes} bytes (actual {size} bytes)")]
    ServiceFileTooLarge { size: u64, max_bytes: u64 },

    /// `service.json` has missing or invalid fields.
    #[error("invalid service configuration: {0}")]
    InvalidServiceConfig(String),

    /// Service URL is not a trusted loopback `http://127.0.0.1` or `http://[::1]` origin without userinfo.
    #[error("untrusted service URL: {0}")]
    UntrustedServiceUrl(String),

    /// The PID recorded in `service.json` is not alive.
    #[error("service process {pid} is not running")]
    ProcessNotRunning { pid: u64 },

    /// HTTP transport failed before receiving a valid response.
    #[error("HTTP transport error: {0}")]
    HttpTransport(String),

    /// HTTP request returned a non-2xx status code.
    #[error("HTTP status {status} for {path}")]
    HttpStatus { status: u16, path: String },

    /// HTTP response body exceeded the configured byte limit.
    #[error("HTTP response exceeded {max_bytes} bytes (read {bytes} bytes)")]
    ResponseTooLarge { bytes: usize, max_bytes: usize },

    /// HTTP request was aborted by caller cancellation.
    #[error("HTTP request aborted")]
    RequestAborted,

    /// HTTP request timed out.
    #[error("HTTP request timed out after {timeout_ms}ms")]
    RequestTimeout { timeout_ms: u64 },

    /// Response JSON did not match the pinned OpenCode API schema.
    #[error("invalid response shape: {0}")]
    InvalidResponseShape(String),

    /// `/api/info` verification did not match the PID or version recorded in `service.json`.
    #[error("service verification failed: {0}")]
    ServiceVerificationFailed(String),

    /// Service lookup was skipped on Windows because `on_windows` was not requested.
    #[error("service lookup disabled on Windows unless explicitly opted in")]
    UnsupportedPlatform,

    /// SSE event stream buffer exceeded the 4 MiB cap.
    #[error("SSE buffer exceeded {max_bytes} bytes (buffered {bytes} bytes)")]
    SseBufferOverflow { bytes: usize, max_bytes: usize },

    /// Underlying subagent store could not be opened or read.
    #[error("store unavailable: {0}")]
    StoreUnavailable(String),

    /// Underlying subagent store returned a transient busy/locked error.
    #[error("store busy: {0}")]
    StoreBusy(String),

    /// Query execution against the subagent store failed.
    #[error("store query error: {0}")]
    StoreQuery(String),

    /// Engine name is outside the 9 supported engines.
    #[error("unsupported engine: {0}")]
    UnsupportedEngine(String),
}
