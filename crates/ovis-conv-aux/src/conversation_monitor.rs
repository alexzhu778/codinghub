use std::collections::HashMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ovis_approvals_ext::codex_status::ServedStatus;
use ovis_codex_rollout_parser::paths::rollout_thread;
use ovis_pane_state::SessionSnapshot;
use sha2::{Digest, Sha256};

use crate::error::{ConvAuxError, Result};

/// File stat polling interval in milliseconds.
pub const STAT_INTERVAL_MS: u64 = 250;
/// Transcript re-resolution interval when the file is present.
pub const RESOLVE_INTERVAL_MS: u64 = 5_000;
/// Transcript re-resolution interval when the file is missing or unavailable.
pub const MISSING_RESOLVE_INTERVAL_MS: u64 = 2_000;

/// Supported native transcript descriptors monitored by [`ConversationMonitor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeTranscript {
    /// Live ACP child history.
    Acp { path: String },
    /// OpenCode SQLite database + session ID.
    OpenCode { path: String, session: String },
    /// Agy transcript backed by its conversation database.
    Agy { path: String },
    /// Codex rollout JSONL file.
    Codex { path: String },
    /// Standard file-backed transcript (`claude`, `grok`, `kimi`, `omp`, `pi`, `zcode`).
    File { source: String, path: String },
}

impl NativeTranscript {
    /// Returns the canonical source tag string for this transcript.
    #[must_use]
    pub fn source(&self) -> &str {
        match self {
            Self::Acp { .. } => "acp",
            Self::OpenCode { .. } => "opencode-transcript",
            Self::Agy { .. } => "agy-transcript",
            Self::Codex { .. } => "codex-transcript",
            Self::File { source, .. } => source.as_str(),
        }
    }

    /// Returns the filesystem path of this transcript.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Acp { path }
            | Self::OpenCode { path, .. }
            | Self::Agy { path }
            | Self::Codex { path }
            | Self::File { path, .. } => path.as_str(),
        }
    }
}

/// Snapshot of an ACP child's live history state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpHistorySnapshot {
    pub path: String,
    pub signature: String,
}

/// Injectable environment for [`ConversationMonitor`], avoiding direct network/subprocess I/O.
pub trait MonitorHost {
    /// Current monotonic/wall timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Returns the file identity string (`dev:ino:size:mtimeMs:ctimeMs`) or `"missing"`.
    fn file_identity(&self, path: &str) -> String {
        default_file_identity(Path::new(path))
    }

    /// Returns the current ACP history for `pane_id`, if any.
    fn acp_history(&self, _pane_id: &str) -> Option<AcpHistorySnapshot> {
        None
    }

    /// Returns the Agy SQLite catalog path corresponding to an Agy transcript path.
    fn agy_database_path(&self, _transcript_path: &str) -> Option<String> {
        None
    }

    /// Returns the live served Codex status for `pane_id`, if any.
    fn served_codex_status(&self, _pane_id: &str) -> Option<ServedStatus> {
        None
    }

    /// Fetches the current herdr session snapshot.
    fn session_snapshot(&mut self) -> Result<SessionSnapshot>;

    /// Resolves the native transcript for `pane_id` using `snapshot`.
    fn pane_transcript(
        &mut self,
        pane_id: &str,
        snapshot: &SessionSnapshot,
    ) -> Result<NativeTranscript>;

    /// Invoked whenever a watched pane's observed signature changes.
    fn on_changed(&mut self, pane_id: &str, signature: &str);
}

/// Computes `dev:ino:size:mtimeMs:ctimeMs` for a filesystem path, or `"missing"` if absent.
#[must_use]
pub fn default_file_identity(path: &Path) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return "missing".to_string();
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_millis());
        let ctime_ms = (meta.ctime() as i128) * 1_000 + (meta.ctime_nsec() as i128) / 1_000_000;
        format!(
            "{}:{}:{}:{mtime_ms}:{ctime_ms}",
            meta.dev(),
            meta.ino(),
            meta.size()
        )
    }
    #[cfg(not(unix))]
    {
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_millis());
        format!("0:0:{}:{mtime_ms}:0", meta.len())
    }
}

#[derive(Debug, Clone)]
struct WatchedConversation {
    transcript: Option<NativeTranscript>,
    unavailable: Option<String>,
    observed: Option<String>,
    next_resolve: u64,
}

/// Watches pane transcripts for file, database WAL, ACP history, or Codex setting changes
/// and emits salted SHA-256 base64url (22-char) change signatures.
pub struct ConversationMonitor {
    panes: HashMap<String, WatchedConversation>,
    salt: String,
    stopped: bool,
}

impl ConversationMonitor {
    /// Creates a new monitor with the given salt (or a deterministic default salt if `None`).
    #[must_use]
    pub fn new(salt: impl Into<String>) -> Self {
        Self {
            panes: HashMap::new(),
            salt: salt.into(),
            stopped: false,
        }
    }

    /// Number of currently watched panes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.panes.len()
    }

    /// Whether the monitor has been permanently stopped.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Starts watching `pane_id` and performs an immediate poll.
    pub fn watch(&mut self, pane_id: &str, host: &mut dyn MonitorHost) {
        if self.stopped || self.panes.contains_key(pane_id) {
            return;
        }
        self.panes.insert(
            pane_id.to_string(),
            WatchedConversation {
                transcript: None,
                unavailable: None,
                observed: None,
                next_resolve: 0,
            },
        );
        self.poll(host);
    }

    /// Stops watching `pane_id`.
    pub fn unwatch(&mut self, pane_id: &str) {
        self.panes.remove(pane_id);
    }

    /// Permanently stops the monitor and clears all watched panes.
    pub fn stop(&mut self) {
        self.stopped = true;
        self.panes.clear();
    }

    /// Polls all watched panes: stats known transcripts and re-resolves any whose timer elapsed.
    pub fn poll(&mut self, host: &mut dyn MonitorHost) {
        if self.stopped {
            return;
        }
        let now = host.now_ms();
        let pane_ids: Vec<String> = self.panes.keys().cloned().collect();
        let mut to_resolve = Vec::new();
        for pane_id in pane_ids {
            self.read_pane(&pane_id, host);
            if let Some(state) = self.panes.get(&pane_id)
                && state.next_resolve <= now
            {
                to_resolve.push(pane_id);
            }
        }
        if to_resolve.is_empty() {
            return;
        }
        let shared_snapshot = host.session_snapshot();
        for pane_id in to_resolve {
            if !self.panes.contains_key(&pane_id) {
                continue;
            }
            self.resolve_pane(&pane_id, &shared_snapshot, host);
        }
    }

    fn compute_signature(&self, pane_id: &str, observed: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(b"\0");
        hasher.update(pane_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(observed.as_bytes());
        let encoded = URL_SAFE_NO_PAD.encode(hasher.finalize());
        encoded.chars().take(22).collect()
    }

    fn publish(&mut self, pane_id: &str, observed: String, host: &mut dyn MonitorHost) {
        let Some(state) = self.panes.get_mut(pane_id) else {
            return;
        };
        if state.observed.as_deref() == Some(observed.as_str()) {
            return;
        }
        state.observed = Some(observed.clone());
        let signature = self.compute_signature(pane_id, &observed);
        host.on_changed(pane_id, &signature);
    }

    fn read_pane(&mut self, pane_id: &str, host: &mut dyn MonitorHost) -> bool {
        let Some(state) = self.panes.get(pane_id).cloned() else {
            return false;
        };
        let Some(transcript) = state.transcript else {
            if let Some(unavailable) = state.unavailable {
                let settings = host
                    .served_codex_status(pane_id)
                    .and_then(|s| s.settings)
                    .and_then(|s| serde_json::to_string(&s).ok());
                let observed = match settings {
                    None => unavailable,
                    Some(s) => format!("{unavailable}\0{s}"),
                };
                self.publish(pane_id, observed, host);
            }
            return false;
        };

        if let NativeTranscript::Acp { ref path } = transcript {
            let Some(history) = host.acp_history(pane_id) else {
                if let Some(s) = self.panes.get_mut(pane_id) {
                    s.next_resolve = 0;
                }
                return false;
            };
            if history.path != *path {
                if let Some(s) = self.panes.get_mut(pane_id) {
                    s.next_resolve = 0;
                }
                return false;
            }
            self.publish(
                pane_id,
                format!("{}:{}", history.path, history.signature),
                host,
            );
            return true;
        }

        let path = transcript.path();
        let source = transcript.source();
        let identity = host.file_identity(path);
        let is_database = matches!(transcript, NativeTranscript::OpenCode { .. });
        let wal = if is_database {
            host.file_identity(&format!("{path}-wal"))
        } else {
            String::new()
        };
        let session = match &transcript {
            NativeTranscript::OpenCode { session, .. } => session.as_str(),
            _ => "",
        };
        let catalog_identity = match &transcript {
            NativeTranscript::Agy { path } => match host.agy_database_path(path) {
                Some(catalog) => format!(
                    "{}:{}",
                    host.file_identity(&catalog),
                    host.file_identity(&format!("{catalog}-wal"))
                ),
                None => String::new(),
            },
            _ => String::new(),
        };
        let settings = match &transcript {
            NativeTranscript::Codex { path } => host
                .served_codex_status(pane_id)
                .and_then(|served| {
                    let s = served.settings?;
                    let thread = rollout_thread(path)?;
                    if thread == served.thread_id.to_lowercase() {
                        serde_json::to_string(&s).ok()
                    } else {
                        None
                    }
                })
                .unwrap_or_default(),
            _ => String::new(),
        };

        let observed = format!(
            "{source}\0{path}\0{session}\0\0{identity}\0{wal}\0{catalog_identity}\0{settings}"
        );
        if identity == "missing"
            && state.observed.as_deref() != Some(observed.as_str())
            && let Some(s) = self.panes.get_mut(pane_id)
        {
            s.next_resolve = 0;
        }
        self.publish(pane_id, observed, host);
        identity != "missing"
    }

    fn resolve_pane(
        &mut self,
        pane_id: &str,
        snapshot: &Result<SessionSnapshot>,
        host: &mut dyn MonitorHost,
    ) {
        let mut present = false;
        match snapshot {
            Ok(snap) => match host.pane_transcript(pane_id, snap) {
                Ok(transcript) => {
                    if let Some(state) = self.panes.get_mut(pane_id) {
                        state.transcript = Some(transcript);
                        state.unavailable = None;
                    }
                    present = self.read_pane(pane_id, host);
                }
                Err(ConvAuxError::ConversationNotStarted(err)) => {
                    if let Some(state) = self.panes.get_mut(pane_id) {
                        state.transcript = None;
                        state.unavailable =
                            Some(format!("unavailable:no_session_path:{}", err.session_id));
                    }
                    self.read_pane(pane_id, host);
                }
                Err(ConvAuxError::ConversationUnavailable(err)) => {
                    if let Some(state) = self.panes.get_mut(pane_id) {
                        state.transcript = None;
                        state.unavailable = Some(format!("unavailable:{}", err.reason));
                    }
                    self.read_pane(pane_id, host);
                }
                Err(_) => {
                    present = self
                        .panes
                        .get(pane_id)
                        .is_some_and(|s| s.transcript.is_some());
                }
            },
            Err(_) => {
                present = self
                    .panes
                    .get(pane_id)
                    .is_some_and(|s| s.transcript.is_some());
            }
        }
        let now = host.now_ms();
        if let Some(state) = self.panes.get_mut(pane_id) {
            state.next_resolve = now
                + if present {
                    RESOLVE_INTERVAL_MS
                } else {
                    MISSING_RESOLVE_INTERVAL_MS
                };
        }
    }
}
