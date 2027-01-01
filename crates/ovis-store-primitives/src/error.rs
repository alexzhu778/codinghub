use std::io;
use thiserror::Error;

/// Strongly typed error enum for all operations in `ovis-store-primitives`.
#[derive(Debug, Error)]
pub enum StorePrimitivesError {
    /// Caller supplied an invalid argument or unsupported engine/parameter.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Ownership or POSIX permission check refused a private state file or directory.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Extended attribute or access control list (ACL) operation failed.
    #[error("file attribute error: {0}")]
    AttributeError(String),

    /// Value exceeded the configured retention byte budget or maximum traversal depth.
    #[error("retention budget exceeded (estimated {estimated} bytes, limit {limit} bytes)")]
    BudgetExceeded { limit: usize, estimated: usize },

    /// Document or field format is malformed or violates schema constraints.
    #[error("invalid format: {0}")]
    InvalidFormat(String),

    /// Optimistic concurrency check failed because the stored revision changed.
    #[error("preferences revision conflict: expected {expected}, current {current}")]
    RevisionConflict { expected: u64, current: u64 },

    /// Serialized preferences payload exceeds `MAX_PREFERENCES_BYTES`.
    #[error("Shared preferences are at most {} KB", max_bytes / 1024)]
    TooLarge { max_bytes: usize },

    /// Zstd compression or decompression failed (or stream was already closed).
    #[error("compression error: {0}")]
    CompressionError(String),

    /// A damaged state document could not be set aside or backed up safely.
    #[error("{message}")]
    DamagedPreservationFailed {
        file: String,
        target: String,
        reason: String,
        message: String,
    },

    /// A preference store subscriber callback failed after persistence.
    #[error("preferences listener failed: {0}")]
    ListenerFailed(String),

    /// A session resume lock is already held for the requested `(harness, session)` pair.
    #[error("session resume lock already held for {harness}:{session}")]
    ResumeLockHeld { harness: String, session: String },

    /// Underlying filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}
