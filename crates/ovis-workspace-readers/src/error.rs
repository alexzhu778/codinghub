//! Strongly typed error definitions for `ovis-workspace-readers`.

use ovis_git_pr_watch::repo_diff::RepoDiffError;
use ovis_herdr_client::HerdrError;
use thiserror::Error;

/// Error returned by repository log, branch, and commit inspection APIs.
#[derive(Debug, Error)]
pub enum RepoLogError {
    /// Underlying error from `ovis-git-pr-watch` repository diff/git helpers.
    #[error("{0}")]
    RepoDiff(#[from] RepoDiffError),

    /// `limit` query parameter was outside `1..=REPO_LOG_MAX_LIMIT` or not a valid integer.
    #[error("{message}")]
    InvalidLimit { message: String },

    /// `skip` query parameter was outside `0..=999_999_999` or not a valid integer.
    #[error("{message}")]
    InvalidSkip { message: String },

    /// A commit or listing exceeded the configured byte cap before a single record could be read.
    #[error("{message}")]
    TooLarge { message: String },

    /// Unexpected filesystem I/O error (e.g. reading `.git/shallow` when not `NotFound`).
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
}

impl RepoLogError {
    /// Machine-readable Ovis error code matching `server/repo-log.ts`.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::RepoDiff(err) => err.code(),
            Self::InvalidLimit { .. } => "invalid_limit",
            Self::InvalidSkip { .. } => "invalid_skip",
            Self::TooLarge { .. } => "too_large",
            Self::Io(_) => "internal_error",
        }
    }

    /// HTTP status code matching `server/repo-log.ts`.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::RepoDiff(err) => err.status(),
            Self::InvalidLimit { .. } | Self::InvalidSkip { .. } => 400,
            Self::TooLarge { .. } | Self::Io(_) => 500,
        }
    }
}

/// Error returned by shell quoting, argument encoding, and shell-agent launching APIs.
#[derive(Debug, Error)]
pub enum ShellAgentError {
    /// An argument contains characters (`"`, `%`, `\r`, `\n`) that cannot be quoted for `cmd.exe`.
    #[error("this argument cannot be typed into cmd.exe")]
    InvalidCmdArgument,

    /// A value contains CR, LF, or NUL that cannot be placed inside a PowerShell single-quoted literal.
    #[error("Invalid characters for a remote path")]
    InvalidPowerShellLiteral,

    /// An argument contains `cmd.exe` metacharacters (`&|<>^%`) outside safe quoted text.
    #[error("cmd would read this argument again if the agent starts through a .cmd file")]
    UnsafeCmdMetaArgument,

    /// PowerShell 7 (`pwsh`) versions before and from 7.3 pass this argument differently.
    #[error("PowerShell 7 may not pass this argument unchanged")]
    UnsafePwshArgument,

    /// Windows PowerShell 5.1 would split this argument on whitespace after an odd number of quotes.
    #[error("Windows PowerShell 5.1 would split this argument")]
    UnsafePowerShell51Argument,

    /// Requested agent kind is not a shell-started agent.
    #[error("{kind} is not a shell-started agent")]
    UnknownShellAgent { kind: String },

    /// Executable could not be found on service PATH or login shell PATH.
    #[error("{message}")]
    ExecutableNotFound { message: String },

    /// Pane is busy or has no idle POSIX shell in front (for `cmd`).
    #[error("{0}")]
    Herdr(#[from] HerdrError),

    /// Agent did not appear in the pane before the startup deadline elapsed.
    #[error("{kind} did not start in the pane")]
    StartTimeout { kind: String },
}

/// Top-level error enum aggregating all `ovis-workspace-readers` error domains.
#[derive(Debug, Error)]
pub enum WorkspaceReaderError {
    /// Repository log/branch/commit error.
    #[error(transparent)]
    RepoLog(#[from] RepoLogError),

    /// Shell agent quoting/launch error.
    #[error(transparent)]
    ShellAgent(#[from] ShellAgentError),

    /// Filesystem I/O error.
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
}
