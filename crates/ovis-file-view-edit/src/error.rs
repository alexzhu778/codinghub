//! Strongly-typed error enums for `file_view` and `file_edit`.

use thiserror::Error;

/// Errors returned by file-viewing, path-boundary, authorization, and page-rendering operations.
#[derive(Debug, Error)]
pub enum FileViewError {
    /// Input path was empty or contained only ECMAScript whitespace.
    #[error("path is empty or blank")]
    EmptyPath,

    /// Path escapes the allowed root directory (e.g. via `..` or absolute path outside root).
    #[error("path '{path}' is outside allowed root '{root}'")]
    OutsideBoundary { path: String, root: String },

    /// Symlink resolution, hidden directory component, or concurrent swap escaped the allowed root.
    #[error("symlink or path swap escaped boundary for '{path}'")]
    SymlinkEscape { path: String },

    /// Windows network share belonging to another host was refused.
    #[error("network share refused: '{path}'")]
    NetworkShareRefused { path: String },

    /// Target file or folder does not exist.
    #[error("no readable file at '{path}'")]
    NotFound { path: String },

    /// Target exists but is not a regular file (e.g. directory, FIFO, socket, or inode 0).
    #[error("path '{path}' is not a regular file")]
    NotAFile { path: String },

    /// Requested HTTP byte range cannot be satisfied for a file of `size` bytes.
    #[error("byte range unsatisfiable for file of size {size}")]
    InvalidRange { size: u64 },

    /// File changed on disk (size, mtime, device, or inode) during authorization or streaming.
    #[error("the file changed while it was read: '{path}'")]
    FileChanged { path: String },

    /// File ended before the expected byte length was read.
    #[error("the file ended before it was read")]
    UnexpectedEof,

    /// Page media token is unknown, expired, revoked, or requested by a different client.
    #[error("page media token is unauthorized or expired")]
    MediaUnauthorized,

    /// File or HTML page exceeds the configured size limit.
    #[error("file size {size} exceeds limit {limit}")]
    TooLarge { size: u64, limit: u64 },

    /// Current platform does not support descriptor-proven authorization.
    #[error("unsupported platform for authorization: '{platform}'")]
    UnsupportedPlatform { platform: String },

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Errors returned by atomic text-file reading and saving (`file_edit`), mirroring Ovis `TextEditRefused`.
#[derive(Debug, Error)]
pub enum FileEditError {
    /// Editing/saving is only supported on Linux and macOS.
    #[error("Saving files from the app is not available on this PC yet")]
    UnsupportedPlatform { platform: String },

    /// Path parameter was empty or blank.
    #[error("path is required")]
    MissingPath,

    /// Revision parameter is not a 64-character lowercase hex SHA-256 digest.
    #[error("revision is the SHA-256 the file was read with")]
    InvalidRevision,

    /// Replacement text contains CR (`\r`), NUL (`\0`), or an unpaired UTF-16 surrogate.
    #[error("{reason}")]
    InvalidText { reason: &'static str },

    /// Target path resolves outside the pane's folder, to the filesystem root, or inside `.git`.
    #[error("Only a file inside the pane's folder can be edited")]
    OutsidePane { path: String },

    /// Target file or parent folder cannot be written due to permissions or read-only filesystem.
    #[error("This file can't be written here")]
    NotWritable { path: String },

    /// Target file has multiple hard links (`nlink > 1`).
    #[error("This file has other links; edit it in the terminal")]
    LinkedFile { path: String, nlink: u64 },

    /// Target file is owned by a different user than the server process.
    #[error("This file belongs to another user")]
    NotOwner { path: String },

    /// Target file's POSIX ACL / extended access list could not be preserved on the new file.
    #[error("This file's access list could not be kept; edit it in the terminal")]
    AccessList { path: String },

    /// Pane folder or target file does not exist.
    #[error("{message}")]
    NotFound { message: &'static str, path: String },

    /// File changed, was moved, was replaced, or was deleted since it was opened (HTTP 409).
    #[error("{message}")]
    StaleRevision {
        message: String,
        revision: Option<String>,
    },

    /// File or request body exceeds the maximum editable size limit (HTTP 413).
    #[error("{message}")]
    TooLarge { message: &'static str, limit: usize },

    /// File contains NUL bytes or invalid UTF-8 (HTTP 415).
    #[error("{reason}")]
    NotText { reason: &'static str },

    /// File mixes LF and CRLF line endings or contains lone CR (HTTP 415).
    #[error("This file mixes line endings; edit it in the terminal")]
    MixedLineEndings,

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl FileEditError {
    /// Returns the HTTP status code corresponding to Ovis `TextEditRefused.status`.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::MissingPath | Self::InvalidRevision | Self::InvalidText { .. } => 400,
            Self::OutsidePane { .. }
            | Self::NotWritable { .. }
            | Self::LinkedFile { .. }
            | Self::NotOwner { .. }
            | Self::AccessList { .. } => 403,
            Self::NotFound { .. } => 404,
            Self::StaleRevision { .. } => 409,
            Self::TooLarge { .. } => 413,
            Self::NotText { .. } | Self::MixedLineEndings => 415,
            Self::UnsupportedPlatform { .. } => 501,
            Self::Io(_) => 500,
        }
    }

    /// Returns the machine-readable error code corresponding to Ovis `TextEditRefused.code`.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedPlatform { .. } => "unsupported_platform",
            Self::MissingPath => "missing_path",
            Self::InvalidRevision => "invalid_revision",
            Self::InvalidText { .. } => "invalid_text",
            Self::OutsidePane { .. } => "outside_pane",
            Self::NotWritable { .. } => "not_writable",
            Self::LinkedFile { .. } => "linked_file",
            Self::NotOwner { .. } => "not_owner",
            Self::AccessList { .. } => "access_list",
            Self::NotFound { .. } => "not_found",
            Self::StaleRevision { .. } => "stale_revision",
            Self::TooLarge { .. } => "too_large",
            Self::NotText { .. } => "not_text",
            Self::MixedLineEndings => "mixed_line_endings",
            Self::Io(_) => "io_error",
        }
    }

    /// Returns the current file revision SHA-256 if this is a `StaleRevision` with a known digest.
    #[must_use]
    pub fn revision(&self) -> Option<&str> {
        match self {
            Self::StaleRevision { revision, .. } => revision.as_deref(),
            _ => None,
        }
    }
}
