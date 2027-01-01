//! Trait abstractions for 9-engine dispatch and injectable Herdr/pane runtime probes.
//!
//! Zero network calls and zero subprocess spawning: all Herdr RPCs, process probes, and
//! engine-specific store lookups are injected via [`PaneRuntime`] and [`EngineReader`].

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use ovis_approvals_ext::codex_status::ServedThreadSettings;
use ovis_conv_normalize::{
    ConversationPage, ConversationSource, RecognizedConversation, StreamSource, SupportedEngine,
    ToldMode,
};
use ovis_conv_pagination::AgyProjection;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess, PaneScrollInfo};
use ovis_pane_state::{HerdrPane, SessionSnapshot};

use crate::assets::TranscriptPicture;
use crate::error::{ConvDispatcherError, Result};
use crate::process::{ForegroundCapability, ProcessProbe};

/// Identity of a resolved Agy store for a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyStoreRef {
    pub path: String,
    pub session: String,
    pub pid: u32,
    pub started: u64,
}

/// Served Codex thread settings from the app-server connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedCodexStatus {
    pub thread_id: String,
    pub settings: Option<ServedThreadSettings>,
    pub model: Option<String>,
}

/// Asset returned by an ACP (`zcode`) history server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpAsset {
    Text(String),
    Picture(TranscriptPicture),
}

/// Resolved native transcript for one of the 9 supported engines.
///
/// Mirrors `NativeTranscript` in `ovis/server/conversation.ts:2070-2073` strictly scoped
/// to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`,
/// `pi`, `zcode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeTranscript {
    Agy {
        path: String,
        store: AgyStoreRef,
    },
    Claude {
        path: String,
        file_identity: Option<String>,
    },
    Codex {
        path: String,
        codex_home: Option<String>,
        file_identity: Option<String>,
    },
    Grok {
        path: String,
    },
    Kimi {
        path: String,
        owner: Option<String>,
    },
    Omp {
        path: String,
        blobs: Option<String>,
        file_identity: Option<String>,
    },
    Opencode {
        path: String,
        session: String,
    },
    Pi {
        path: String,
        agent_dir: Option<String>,
        file_identity: Option<String>,
    },
    /// ACP-backed conversation (e.g. `zcode`).
    Acp {
        path: String,
    },
    /// GitHub Copilot conversation store.
    Copilot {
        path: String,
        session: String,
    },
    /// Devin conversation SQLite store.
    Devin {
        path: String,
        session: String,
    },
    /// Muse conversation store.
    Muse {
        path: String,
        session: String,
    },
    /// Generic command-transcript channel (e.g. `gemini`).
    Cmd {
        path: String,
    },
}

impl NativeTranscript {
    /// Returns the wire [`ConversationSource`] for this resolved transcript.
    #[must_use]
    pub const fn source(&self) -> ConversationSource {
        match self {
            Self::Agy { .. } => ConversationSource::AgyTranscript,
            Self::Claude { .. } => ConversationSource::ClaudeTranscript,
            Self::Codex { .. } => ConversationSource::CodexTranscript,
            Self::Copilot { .. } => ConversationSource::CopilotTranscript,
            Self::Devin { .. } => ConversationSource::DevinTranscript,
            Self::Grok { .. } => ConversationSource::GrokTranscript,
            Self::Kimi { .. } => ConversationSource::KimiTranscript,
            Self::Muse { .. } => ConversationSource::MuseTranscript,
            Self::Omp { .. } => ConversationSource::OmpTranscript,
            Self::Opencode { .. } => ConversationSource::OpencodeTranscript,
            Self::Pi { .. } => ConversationSource::PiTranscript,
            Self::Acp { .. } => ConversationSource::Acp,
            Self::Cmd { .. } => ConversationSource::CmdTranscript,
        }
    }

    /// Returns the [`SupportedEngine`] owning this transcript.
    #[must_use]
    pub const fn engine(&self) -> SupportedEngine {
        match self {
            Self::Agy { .. } => SupportedEngine::Agy,
            Self::Claude { .. } => SupportedEngine::Claude,
            Self::Codex { .. } => SupportedEngine::Codex,
            Self::Copilot { .. } => SupportedEngine::Copilot,
            Self::Devin { .. } => SupportedEngine::Devin,
            Self::Grok { .. } => SupportedEngine::Grok,
            Self::Kimi { .. } => SupportedEngine::Kimi,
            Self::Muse { .. } => SupportedEngine::Muse,
            Self::Omp { .. } => SupportedEngine::Omp,
            Self::Opencode { .. } => SupportedEngine::Opencode,
            Self::Pi { .. } => SupportedEngine::Pi,
            Self::Acp { .. } => SupportedEngine::Zcode,
            Self::Cmd { .. } => SupportedEngine::Gemini,
        }
    }

    /// Returns the file-based [`StreamSource`], if applicable.
    #[must_use]
    pub const fn stream_source(&self) -> Option<StreamSource> {
        self.engine().stream_source()
    }

    /// Returns the primary filesystem path (or database/history path) of this transcript.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Agy { path, .. }
            | Self::Claude { path, .. }
            | Self::Codex { path, .. }
            | Self::Copilot { path, .. }
            | Self::Devin { path, .. }
            | Self::Grok { path }
            | Self::Kimi { path, .. }
            | Self::Muse { path, .. }
            | Self::Omp { path, .. }
            | Self::Opencode { path, .. }
            | Self::Pi { path, .. }
            | Self::Acp { path }
            | Self::Cmd { path } => path.as_str(),
        }
    }

    /// Returns the authorized `"dev:ino"` identity string if present.
    #[must_use]
    pub fn file_identity(&self) -> Option<&str> {
        match self {
            Self::Claude { file_identity, .. }
            | Self::Codex { file_identity, .. }
            | Self::Omp { file_identity, .. }
            | Self::Pi { file_identity, .. } => file_identity.as_deref(),
            _ => None,
        }
    }

    /// Returns a binding key uniquely identifying this transcript for rebound detection.
    #[must_use]
    pub fn binding_key(&self) -> String {
        match self {
            Self::Opencode { path, session } => format!("opencode:{path}\0{session}"),
            Self::Copilot { path, session } => format!("copilot:{path}\0{session}"),
            Self::Devin { path, session } => format!("devin:{path}\0{session}"),
            Self::Muse { path, session } => format!("muse:{path}\0{session}"),
            Self::Kimi { path, owner } => {
                format!("kimi:{path}\0{}", owner.as_deref().unwrap_or(""))
            }
            other => format!("{}:{}", other.source().as_str(), other.path()),
        }
    }
}

/// Resolution context passed into [`EngineReader::resolve`] and [`PaneRuntime::resolve_engine`].
pub struct EngineResolveContext<'a> {
    pub pane: &'a HerdrPane,
    pub cwd: &'a str,
    pub session_cwd: &'a str,
    pub panes: &'a [HerdrPane],
    pub codex_home: Option<&'a str>,
    pub opencode_db: Option<&'a str>,
    pub grok_home: Option<&'a str>,
    pub known_processes: Option<&'a PaneProcessInfo>,
    pub agy_history_id: Option<&'a str>,
    pub fresh_kimi: bool,
    pub kimi_fresh_after: Option<u64>,
}

/// Trait implemented by per-engine transcript resolvers/readers.
pub trait EngineReader: Send + Sync {
    /// The supported engine handled by this reader.
    fn engine(&self) -> SupportedEngine;

    /// Resolves the pane to a [`NativeTranscript`].
    fn resolve(&self, ctx: &EngineResolveContext<'_>) -> Result<NativeTranscript>;
}

/// Injectable runtime providing Herdr snapshots, screen reads, and engine hooks.
pub trait PaneRuntime: ProcessProbe {
    /// Current Herdr socket path (changes across reconnects / restarts).
    fn herdr_socket_path(&self) -> String;

    /// Current user home directory.
    fn user_home(&self) -> String;

    /// Fetches the current Herdr session snapshot.
    fn session_snapshot(&self) -> Result<SessionSnapshot>;

    /// Reads pane scroll geometry (`offset_from_bottom`, `max_offset_from_bottom`).
    fn pane_scroll_info(&self, _pane_id: &str) -> Option<PaneScrollInfo> {
        None
    }

    /// Reads the visible viewport text of `pane_id`.
    fn pane_read_visible(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Returns served Codex thread settings if the app-server is tracking `pane_id`.
    fn served_status(&self, _pane_id: &str) -> Option<ServedCodexStatus> {
        None
    }

    /// Returns the permission mode last reported by Claude's hook for `pane_id`.
    fn told_mode(&self, _pane_id: &str) -> Option<ToldMode> {
        None
    }

    /// Returns an override context window from Claude's statusline cache, if any.
    fn statusline_context_window(
        &self,
        _session_id: &str,
        _model: Option<&str>,
        _path: &Path,
    ) -> Option<u64> {
        None
    }

    /// Returns a pending freshly-launched agent that has not written its first record yet.
    fn launched_not_begun(
        &self,
        _pane_id: &str,
        _status: Option<&str>,
    ) -> Option<(ConversationSource, String)> {
        None
    }

    /// Clears any pending launched-agent entry for `pane_id`.
    fn forget_launched(&self, _pane_id: &str) {}

    /// Builds an [`AgyProjection`] for `path` (when `engine == Agy`).
    fn agy_projection(&self, _path: &Path) -> Option<AgyProjection> {
        None
    }

    /// Resolves the current [`AgyStoreRef`] for `pane` (for post-read store verification).
    fn agy_store(&self, _pane: &HerdrPane) -> Option<AgyStoreRef> {
        None
    }

    /// Reads an Agy tool output by reference.
    fn agy_tool_output(&self, _path: &Path, _ref_id: &str) -> Option<String> {
        None
    }

    /// Reads an Agy media image by reference.
    fn agy_image(&self, _path: &Path, _ref_id: &str) -> Option<TranscriptPicture> {
        None
    }

    /// Reads an OpenCode conversation page from SQLite / store.
    fn opencode_conversation(
        &self,
        _db_path: &str,
        _session: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    /// Reads an OpenCode tool output by reference.
    fn opencode_tool_output(
        &self,
        _db_path: &str,
        _session: &str,
        _ref_id: &str,
    ) -> Option<String> {
        None
    }

    /// Reads an OpenCode image by reference.
    fn opencode_image(
        &self,
        _db_path: &str,
        _session: &str,
        _ref_id: &str,
    ) -> Option<TranscriptPicture> {
        None
    }

    /// Returns the ACP history path for `pane_id` if an ACP child (`zcode`) is attached.
    fn acp_path_for_pane(&self, _pane_id: &str) -> Option<String> {
        None
    }

    /// Reads an ACP conversation page for `pane_id`.
    fn acp_page(&self, _pane_id: &str, _page: &ConversationPage) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_recognized_transcript"))
    }

    /// Reads an ACP asset (tool output or image) for `pane_id`.
    fn acp_asset(&self, _pane_id: &str, _ref_id: &str) -> Option<AcpAsset> {
        None
    }

    /// Reads a Copilot conversation page from its session store.
    fn copilot_conversation(
        &self,
        _path: &str,
        _session: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    /// Reads a Devin conversation page from its SQLite store.
    fn devin_conversation(
        &self,
        _path: &str,
        _session: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    /// Reads a Muse conversation page from its store.
    fn muse_conversation(
        &self,
        _path: &str,
        _session: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_session_path"))
    }

    /// Reads a generic command-transcript conversation page (e.g. `gemini`).
    fn cmd_conversation(
        &self,
        _path: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        Err(ConvDispatcherError::unavailable("no_recognized_transcript"))
    }

    /// Detects a fresh unwritten session ID from a live start screen (`codex`, `agy`, `opencode`).
    fn fresh_session(
        &self,
        _engine: SupportedEngine,
        _pane: &HerdrPane,
        _screen_text: &str,
    ) -> Option<String> {
        None
    }

    /// Dispatches transcript resolution to the appropriate supported engine.
    fn resolve_engine(
        &self,
        engine: SupportedEngine,
        ctx: &EngineResolveContext<'_>,
    ) -> Result<NativeTranscript>;
}

/// In-memory mock implementation of [`PaneRuntime`] and [`ProcessProbe`] for deterministic
/// testing, differential testing, and embedded usage without network or subprocesses.
type NotStartedEntry = (String, ConversationSource, Option<String>);

#[derive(Default)]
pub struct InMemoryPaneRuntime {
    socket: Mutex<String>,
    home: Mutex<String>,
    capability: Mutex<ForegroundCapability>,
    snapshot: Mutex<SessionSnapshot>,
    process_info: Mutex<HashMap<String, PaneProcessInfo>>,
    environ: Mutex<HashMap<u64, Vec<String>>>,
    own_core_pids: Mutex<Vec<u64>>,
    job_claude_map: Mutex<HashMap<u64, Vec<PaneProcessInfoProcess>>>,
    started_at: Mutex<HashMap<u64, u64>>,
    scroll_info: Mutex<HashMap<String, PaneScrollInfo>>,
    visible_text: Mutex<HashMap<String, String>>,
    served: Mutex<HashMap<String, ServedCodexStatus>>,
    told_modes: Mutex<HashMap<String, ToldMode>>,
    statusline_windows: Mutex<HashMap<String, u64>>,
    launched: Mutex<HashMap<String, (ConversationSource, String)>>,
    resolved_by_pane: Mutex<HashMap<String, NativeTranscript>>,
    acp_pages: Mutex<HashMap<String, RecognizedConversation>>,
    acp_assets: Mutex<HashMap<(String, String), AcpAsset>>,
    opencode_pages: Mutex<HashMap<(String, String), RecognizedConversation>>,
    opencode_tools: Mutex<HashMap<(String, String, String), String>>,
    opencode_images: Mutex<HashMap<(String, String, String), TranscriptPicture>>,
    agy_projections: Mutex<HashMap<String, AgyProjection>>,
    agy_stores: Mutex<HashMap<String, AgyStoreRef>>,
    agy_tools: Mutex<HashMap<(String, String), String>>,
    agy_images: Mutex<HashMap<(String, String), TranscriptPicture>>,
    fresh_sessions: Mutex<HashMap<(SupportedEngine, String), String>>,
    not_started: Mutex<HashMap<String, NotStartedEntry>>,
}

impl InMemoryPaneRuntime {
    /// Creates an empty in-memory runtime with default socket `"/tmp/herdr.sock"` and home `"/home/user"`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            socket: Mutex::new("/tmp/herdr.sock".to_string()),
            home: Mutex::new("/home/user".to_string()),
            capability: Mutex::new(ForegroundCapability::Job),
            snapshot: Mutex::new(SessionSnapshot {
                panes: Vec::new(),
                agents: Vec::new(),
            }),
            ..Self::default()
        }
    }

    pub fn set_socket(&self, socket: impl Into<String>) {
        if let Ok(mut guard) = self.socket.lock() {
            *guard = socket.into();
        }
    }

    pub fn set_home(&self, home: impl Into<String>) {
        if let Ok(mut guard) = self.home.lock() {
            *guard = home.into();
        }
    }

    pub fn set_foreground_capability(&self, cap: ForegroundCapability) {
        if let Ok(mut guard) = self.capability.lock() {
            *guard = cap;
        }
    }

    pub fn set_snapshot(&self, snapshot: SessionSnapshot) {
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = snapshot;
        }
    }

    pub fn add_pane(&self, pane: HerdrPane) {
        if let Ok(mut guard) = self.snapshot.lock() {
            guard.panes.retain(|p| p.pane_id != pane.pane_id);
            guard.panes.push(pane);
        }
    }

    pub fn set_process_info(&self, pane_id: impl Into<String>, info: PaneProcessInfo) {
        if let Ok(mut guard) = self.process_info.lock() {
            guard.insert(pane_id.into(), info);
        }
    }

    pub fn set_process_environ(&self, pid: u64, env: Vec<String>) {
        if let Ok(mut guard) = self.environ.lock() {
            guard.insert(pid, env);
        }
    }

    pub fn allow_own_core_pid(&self, pid: u64) {
        if let Ok(mut guard) = self.own_core_pids.lock() {
            guard.push(pid);
        }
    }

    pub fn set_job_claude(&self, leader_pid: u64, procs: Vec<PaneProcessInfoProcess>) {
        if let Ok(mut guard) = self.job_claude_map.lock() {
            guard.insert(leader_pid, procs);
        }
    }

    pub fn set_process_started_at(&self, pid: u64, ms: u64) {
        if let Ok(mut guard) = self.started_at.lock() {
            guard.insert(pid, ms);
        }
    }

    pub fn set_scroll_info(&self, pane_id: impl Into<String>, info: PaneScrollInfo) {
        if let Ok(mut guard) = self.scroll_info.lock() {
            guard.insert(pane_id.into(), info);
        }
    }

    pub fn set_visible_text(&self, pane_id: impl Into<String>, text: impl Into<String>) {
        if let Ok(mut guard) = self.visible_text.lock() {
            guard.insert(pane_id.into(), text.into());
        }
    }

    pub fn set_served_status(&self, pane_id: impl Into<String>, status: ServedCodexStatus) {
        if let Ok(mut guard) = self.served.lock() {
            guard.insert(pane_id.into(), status);
        }
    }

    pub fn set_told_mode(&self, pane_id: impl Into<String>, mode: ToldMode) {
        if let Ok(mut guard) = self.told_modes.lock() {
            guard.insert(pane_id.into(), mode);
        }
    }

    pub fn set_statusline_window(&self, session_id: impl Into<String>, window: u64) {
        if let Ok(mut guard) = self.statusline_windows.lock() {
            guard.insert(session_id.into(), window);
        }
    }

    pub fn set_launched(
        &self,
        pane_id: impl Into<String>,
        source: ConversationSource,
        history_id: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.launched.lock() {
            guard.insert(pane_id.into(), (source, history_id.into()));
        }
    }

    pub fn set_transcript(&self, pane_id: impl Into<String>, transcript: NativeTranscript) {
        if let Ok(mut guard) = self.resolved_by_pane.lock() {
            guard.insert(pane_id.into(), transcript);
        }
    }

    pub fn set_not_started(
        &self,
        pane_id: impl Into<String>,
        session_id: impl Into<String>,
        source: ConversationSource,
        identity: Option<String>,
    ) {
        if let Ok(mut guard) = self.not_started.lock() {
            guard.insert(pane_id.into(), (session_id.into(), source, identity));
        }
    }

    pub fn clear_not_started(&self, pane_id: &str) {
        if let Ok(mut guard) = self.not_started.lock() {
            guard.remove(pane_id);
        }
    }

    pub fn set_acp_page(&self, pane_id: impl Into<String>, page: RecognizedConversation) {
        if let Ok(mut guard) = self.acp_pages.lock() {
            guard.insert(pane_id.into(), page);
        }
    }

    pub fn set_acp_asset(
        &self,
        pane_id: impl Into<String>,
        ref_id: impl Into<String>,
        asset: AcpAsset,
    ) {
        if let Ok(mut guard) = self.acp_assets.lock() {
            guard.insert((pane_id.into(), ref_id.into()), asset);
        }
    }

    pub fn set_opencode_page(
        &self,
        db_path: impl Into<String>,
        session: impl Into<String>,
        page: RecognizedConversation,
    ) {
        if let Ok(mut guard) = self.opencode_pages.lock() {
            guard.insert((db_path.into(), session.into()), page);
        }
    }

    pub fn set_opencode_tool_output(
        &self,
        db_path: impl Into<String>,
        session: impl Into<String>,
        ref_id: impl Into<String>,
        output: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.opencode_tools.lock() {
            guard.insert(
                (db_path.into(), session.into(), ref_id.into()),
                output.into(),
            );
        }
    }

    pub fn set_opencode_image(
        &self,
        db_path: impl Into<String>,
        session: impl Into<String>,
        ref_id: impl Into<String>,
        picture: TranscriptPicture,
    ) {
        if let Ok(mut guard) = self.opencode_images.lock() {
            guard.insert((db_path.into(), session.into(), ref_id.into()), picture);
        }
    }

    pub fn set_agy_projection(&self, path: impl Into<String>, projection: AgyProjection) {
        if let Ok(mut guard) = self.agy_projections.lock() {
            guard.insert(path.into(), projection);
        }
    }

    pub fn set_agy_store(&self, pane_id: impl Into<String>, store: AgyStoreRef) {
        if let Ok(mut guard) = self.agy_stores.lock() {
            guard.insert(pane_id.into(), store);
        }
    }

    pub fn set_agy_tool_output(
        &self,
        path: impl Into<String>,
        ref_id: impl Into<String>,
        output: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.agy_tools.lock() {
            guard.insert((path.into(), ref_id.into()), output.into());
        }
    }

    pub fn set_agy_image(
        &self,
        path: impl Into<String>,
        ref_id: impl Into<String>,
        picture: TranscriptPicture,
    ) {
        if let Ok(mut guard) = self.agy_images.lock() {
            guard.insert((path.into(), ref_id.into()), picture);
        }
    }

    pub fn set_fresh_session(
        &self,
        engine: SupportedEngine,
        pane_id: impl Into<String>,
        history_id: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.fresh_sessions.lock() {
            guard.insert((engine, pane_id.into()), history_id.into());
        }
    }
}

impl ProcessProbe for InMemoryPaneRuntime {
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo> {
        self.process_info
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn foreground_capability(&self) -> ForegroundCapability {
        self.capability
            .lock()
            .map(|g| *g)
            .unwrap_or(ForegroundCapability::Job)
    }

    fn process_environ(&self, pid: u64) -> Option<Vec<String>> {
        self.environ.lock().ok().and_then(|g| g.get(&pid).cloned())
    }

    fn reaches_own_core(&self, client_pid: u64) -> bool {
        self.own_core_pids
            .lock()
            .map(|g| g.contains(&client_pid))
            .unwrap_or(false)
    }

    fn job_claude(&self, leader_pid: u64) -> Vec<PaneProcessInfoProcess> {
        self.job_claude_map
            .lock()
            .ok()
            .and_then(|g| g.get(&leader_pid).cloned())
            .unwrap_or_default()
    }

    fn process_started_at(&self, pid: u64) -> Option<u64> {
        self.started_at
            .lock()
            .ok()
            .and_then(|g| g.get(&pid).copied())
    }
}

impl PaneRuntime for InMemoryPaneRuntime {
    fn herdr_socket_path(&self) -> String {
        self.socket.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn user_home(&self) -> String {
        self.home.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn session_snapshot(&self) -> Result<SessionSnapshot> {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .map_err(|_| ConvDispatcherError::unavailable("snapshot_locked"))
    }

    fn pane_scroll_info(&self, pane_id: &str) -> Option<PaneScrollInfo> {
        self.scroll_info
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn pane_read_visible(&self, pane_id: &str) -> Option<String> {
        self.visible_text
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn served_status(&self, pane_id: &str) -> Option<ServedCodexStatus> {
        self.served
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn told_mode(&self, pane_id: &str) -> Option<ToldMode> {
        self.told_modes
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn statusline_context_window(
        &self,
        session_id: &str,
        _model: Option<&str>,
        _path: &Path,
    ) -> Option<u64> {
        self.statusline_windows
            .lock()
            .ok()
            .and_then(|g| g.get(session_id).copied())
    }

    fn launched_not_begun(
        &self,
        pane_id: &str,
        _status: Option<&str>,
    ) -> Option<(ConversationSource, String)> {
        self.launched
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
    }

    fn forget_launched(&self, pane_id: &str) {
        if let Ok(mut guard) = self.launched.lock() {
            guard.remove(pane_id);
        }
    }

    fn agy_projection(&self, path: &Path) -> Option<AgyProjection> {
        let key = path.to_string_lossy();
        self.agy_projections
            .lock()
            .ok()
            .and_then(|g| g.get(key.as_ref()).cloned())
    }

    fn agy_store(&self, pane: &HerdrPane) -> Option<AgyStoreRef> {
        self.agy_stores
            .lock()
            .ok()
            .and_then(|g| g.get(&pane.pane_id).cloned())
    }

    fn agy_tool_output(&self, path: &Path, ref_id: &str) -> Option<String> {
        let key = (path.to_string_lossy().into_owned(), ref_id.to_string());
        self.agy_tools
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn agy_image(&self, path: &Path, ref_id: &str) -> Option<TranscriptPicture> {
        let key = (path.to_string_lossy().into_owned(), ref_id.to_string());
        self.agy_images
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn opencode_conversation(
        &self,
        db_path: &str,
        session: &str,
        _page: &ConversationPage,
    ) -> Result<RecognizedConversation> {
        let key = (db_path.to_string(), session.to_string());
        self.opencode_pages
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .ok_or_else(|| ConvDispatcherError::unavailable("transcript_missing"))
    }

    fn opencode_tool_output(&self, db_path: &str, session: &str, ref_id: &str) -> Option<String> {
        let key = (db_path.to_string(), session.to_string(), ref_id.to_string());
        self.opencode_tools
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn opencode_image(
        &self,
        db_path: &str,
        session: &str,
        ref_id: &str,
    ) -> Option<TranscriptPicture> {
        let key = (db_path.to_string(), session.to_string(), ref_id.to_string());
        self.opencode_images
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn acp_path_for_pane(&self, pane_id: &str) -> Option<String> {
        self.resolved_by_pane
            .lock()
            .ok()
            .and_then(|g| match g.get(pane_id) {
                Some(NativeTranscript::Acp { path }) => Some(path.clone()),
                _ => None,
            })
    }

    fn acp_page(&self, pane_id: &str, _page: &ConversationPage) -> Result<RecognizedConversation> {
        self.acp_pages
            .lock()
            .ok()
            .and_then(|g| g.get(pane_id).cloned())
            .ok_or_else(|| ConvDispatcherError::unavailable("transcript_missing"))
    }

    fn acp_asset(&self, pane_id: &str, ref_id: &str) -> Option<AcpAsset> {
        let key = (pane_id.to_string(), ref_id.to_string());
        self.acp_assets
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn fresh_session(
        &self,
        engine: SupportedEngine,
        pane: &HerdrPane,
        _screen_text: &str,
    ) -> Option<String> {
        let key = (engine, pane.pane_id.clone());
        self.fresh_sessions
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
    }

    fn resolve_engine(
        &self,
        engine: SupportedEngine,
        ctx: &EngineResolveContext<'_>,
    ) -> Result<NativeTranscript> {
        if let Ok(guard) = self.not_started.lock()
            && let Some((session_id, source, identity)) = guard.get(&ctx.pane.pane_id)
        {
            return Err(ConvDispatcherError::not_started(
                session_id.clone(),
                *source,
                identity.clone(),
            ));
        }

        if let Ok(guard) = self.resolved_by_pane.lock()
            && let Some(transcript) = guard.get(&ctx.pane.pane_id)
            && transcript.engine() == engine
        {
            return Ok(transcript.clone());
        }

        Err(ConvDispatcherError::unavailable("no_session_path"))
    }
}
