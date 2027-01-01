use serde::{Deserialize, Serialize};

/// What a Claude process says of the store it writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ClaudeSource {
    Override {
        dir: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        project: Option<String>,
    },
    Absent,
    Store {
        dir: String,
    },
    Unreadable,
    Ambiguous,
}

/// Internal or hinted source read result pairing `ClaudeSource` with legacy config dir and pane HOME.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRead {
    pub source: ClaudeSource,
    pub legacy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
}

/// Hinted source read result from `HERDR_AGENT=claude` wrapper processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HintedSource {
    pub source: ClaudeSource,
    pub legacy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub pids: Vec<i64>,
}

/// Environment variable override for launching/resuming Claude.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeLaunchEnv {
    #[serde(rename = "CLAUDE_CONFIG_DIR")]
    pub claude_config_dir: String,
}

/// Resolved store identity and launch configuration returned by `claude_store_of`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeStoreInfo {
    pub dir: String,
    pub env: Option<ClaudeLaunchEnv>,
    pub key: String,
    pub place: String,
    pub chosen: bool,
    pub project: Option<String>,
}

/// Parsed `claude attach` invocation arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAttach {
    pub r#ref: String,
    pub behind_options: bool,
    pub by_name: bool,
}

/// Result of `claude_attach_session`: `Some(AttachSession)` when the process is an attach client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachSession {
    pub session: Option<String>,
}

/// Process descriptor reported for a terminal pane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneProcess {
    pub pid: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub argv0: Option<String>,
    #[serde(default)]
    pub argv: Option<Vec<String>>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Process entry used by `is_claude_process`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessCandidate {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub argv0: Option<String>,
    #[serde(default)]
    pub argv: Option<Vec<String>>,
}

/// Row from a Windows process table snapshot (`windows-processes.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRow {
    pub pid: i64,
    pub parent: i64,
    pub path: Option<String>,
    pub command_line: Option<String>,
    #[serde(default)]
    pub started: Option<i64>,
}

/// Launched process returned by `windows_shell_claude` / `descendant_processes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchedProcess {
    pub pid: i64,
    pub argv: Vec<String>,
}

/// Foreground job process descriptor (`foreground-job.ts`), shared with `ovis-herdr-layout`.
pub use ovis_herdr_layout::types::JobProcess;

/// Volume/device and inode identifier for `claude_store_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

/// Path resolution flavor for `claude_store_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathFlavor {
    Native,
    Posix,
    Win32,
}

/// Policy when reading a PID record fails due to an unreadable (non-absent) file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreadablePolicy {
    None,
    Throw,
}

/// Kind of Claude PID record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Interactive,
    Bg,
}

impl RecordKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Bg => "bg",
        }
    }
}

/// Parsed live PID record from `<configDir>/sessions/<pid>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessRecord {
    pub session_id: String,
    pub waiting_for: Option<String>,
    pub job_id: Option<String>,
}

/// Options for `hinted_claude_source`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintedSourceOptions {
    pub proc_dir: String,
    pub require_readable: bool,
}

impl Default for HintedSourceOptions {
    fn default() -> Self {
        Self {
            proc_dir: "/proc".to_string(),
            require_readable: true,
        }
    }
}
