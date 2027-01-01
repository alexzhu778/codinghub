use thiserror::Error;

/// Typed errors returned by `ovis-claude-store` operations.
#[derive(Debug, Error)]
pub enum ClaudeStoreError {
    /// More than one Claude store claims the same process, or an unreadable record makes ownership ambiguous.
    #[error("more than one Claude store holds process {pid}")]
    AmbiguousStore { pid: i64 },

    /// A Claude PID record exists on disk but cannot be read safely.
    #[error("cannot read Claude's PID record {path}: {detail}")]
    UnreadableRecord { path: String, detail: String },

    /// Caller supplied an invalid argument (e.g., invalid PID, empty required field, or invalid session ID).
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },

    /// A path violated ownership, symlink, or containment boundaries.
    #[error("path out of bounds or untrusted ({path}): {reason}")]
    PathOutOfBounds { path: String, reason: String },

    /// A file or record had an invalid format.
    #[error("invalid format in {path}: {detail}")]
    InvalidFormat { path: String, detail: String },

    /// Underlying filesystem or system I/O error.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

impl ClaudeStoreError {
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub fn is_absent(&self) -> bool {
        match self {
            Self::Io { source, .. } => is_absent_io_error(source),
            _ => false,
        }
    }
}

/// Returns `true` when an `std::io::Error` indicates the path does not exist (`ENOENT` or `ENOTDIR`).
pub(crate) fn is_absent_io_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::NotFound || err.kind() == std::io::ErrorKind::NotADirectory
    {
        return true;
    }
    matches!(err.raw_os_error(), Some(2) | Some(20))
}

/// Returns `true` when an `std::io::Error` is an expected non-fatal error when reading a PID record.
pub(crate) fn is_soft_record_io_error(err: &std::io::Error) -> bool {
    if is_absent_io_error(err) || err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    // EACCES(13), EPERM(1), ESRCH(3), ELOOP(40/62), ENXIO(6)
    matches!(
        err.raw_os_error(),
        Some(1) | Some(3) | Some(6) | Some(13) | Some(40) | Some(62)
    )
}

/// Returns `true` when an `std::io::Error` is an expected unreadable job state error.
pub(crate) fn is_unreadable_job_state_io_error(err: &std::io::Error) -> bool {
    if is_absent_io_error(err)
        || matches!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::IsADirectory
        )
    {
        return true;
    }
    // EACCES(13), EIO(5), EPERM(1), ELOOP(40/62), ENXIO(6), EISDIR(21), EMFILE(24), ENFILE(23)
    matches!(
        err.raw_os_error(),
        Some(1)
            | Some(5)
            | Some(6)
            | Some(13)
            | Some(21)
            | Some(23)
            | Some(24)
            | Some(40)
            | Some(62)
    )
}
