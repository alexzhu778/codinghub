//! Strongly-typed error definitions for `ovis-herdr-layout`.

use thiserror::Error;

/// Error returned by layout parsing, normalization, editing, and store operations.
#[derive(Debug, Error)]
pub enum LayoutError {
    /// Invalid or out-of-range parameters supplied by caller.
    #[error("invalid params: {message}")]
    InvalidParams { message: String },

    /// Local filesystem or transport I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Malformed or unsupported layout document structure.
    #[error("invalid layout: {message}")]
    InvalidLayout { message: String },

    /// Requested pane does not exist in the snapshot or target tab.
    #[error("pane not found: {message}")]
    PaneNotFound { message: String },

    /// Requested tab does not exist in the snapshot or layout.
    #[error("tab not found: {message}")]
    TabNotFound { message: String },

    /// Requested workspace does not exist in the snapshot or layout.
    #[error("workspace not found: {message}")]
    WorkspaceNotFound { message: String },

    /// Operation is unsupported on the current core, workspace, tab, or pane.
    #[error("unsupported: {message}")]
    Unsupported { message: String },

    /// Closing a repository main workspace requires closing its worktree group.
    #[error("workspace group close required: {message}")]
    WorkspaceGroupCloseRequired { message: String },

    /// Optimistic concurrency version conflict when writing `ovis-layout`.
    #[error("conflict: {message}")]
    Conflict { message: String },

    /// A shell started or moved, but the updated layout document could not be saved.
    #[error("layout not saved: {message}")]
    LayoutNotSaved { message: String },

    /// A pane moved into a tab, but could not be placed beside the target pane.
    #[error("pane not moved: {message}")]
    PaneNotMoved { message: String },

    /// Core/client protocol error with a stable kind string.
    #[error("core error ({kind}): {message}")]
    Core { kind: String, message: String },

    /// Internal consistency failure (e.g. started terminal missing from subsequent snapshot).
    #[error("internal error: {message}")]
    Internal { message: String },
}

impl LayoutError {
    /// Returns the stable machine-readable error code matching Ovis `AdapterError` / `HcError`.
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::InvalidParams { .. } => "invalid_params",
            Self::Io(_) => "io_error",
            Self::Json(_) => "invalid_json",
            Self::InvalidLayout { .. } => "invalid_layout",
            Self::PaneNotFound { .. } => "pane_not_found",
            Self::TabNotFound { .. } => "tab_not_found",
            Self::WorkspaceNotFound { .. } => "workspace_not_found",
            Self::Unsupported { .. } => "unsupported",
            Self::WorkspaceGroupCloseRequired { .. } => "workspace_group_close_required",
            Self::Conflict { .. } => "conflict",
            Self::LayoutNotSaved { .. } => "layout_not_saved",
            Self::PaneNotMoved { .. } => "pane_not_moved",
            Self::Core { kind, .. } => kind.as_str(),
            Self::Internal { .. } => "internal",
        }
    }

    /// Returns the human-readable message without the outer error prefix.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::InvalidParams { message }
            | Self::InvalidLayout { message }
            | Self::PaneNotFound { message }
            | Self::TabNotFound { message }
            | Self::WorkspaceNotFound { message }
            | Self::Unsupported { message }
            | Self::WorkspaceGroupCloseRequired { message }
            | Self::Conflict { message }
            | Self::LayoutNotSaved { message }
            | Self::PaneNotMoved { message }
            | Self::Core { message, .. }
            | Self::Internal { message } => message.clone(),
            Self::Io(err) => err.to_string(),
            Self::Json(err) => err.to_string(),
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::InvalidParams {
            message: message.into(),
        }
    }

    pub fn invalid_layout(message: impl Into<String>) -> Self {
        Self::InvalidLayout {
            message: message.into(),
        }
    }

    pub fn pane_not_found(message: impl Into<String>) -> Self {
        Self::PaneNotFound {
            message: message.into(),
        }
    }

    pub fn tab_not_found(message: impl Into<String>) -> Self {
        Self::TabNotFound {
            message: message.into(),
        }
    }

    pub fn workspace_not_found(message: impl Into<String>) -> Self {
        Self::WorkspaceNotFound {
            message: message.into(),
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported {
            message: message.into(),
        }
    }

    pub fn workspace_group_close_required(message: impl Into<String>) -> Self {
        Self::WorkspaceGroupCloseRequired {
            message: message.into(),
        }
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict {
            message: message.into(),
        }
    }

    pub fn layout_not_saved(message: impl Into<String>) -> Self {
        Self::LayoutNotSaved {
            message: message.into(),
        }
    }

    pub fn pane_not_moved(message: impl Into<String>) -> Self {
        Self::PaneNotMoved {
            message: message.into(),
        }
    }

    pub fn core(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Core {
            kind: kind.into(),
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }
}
