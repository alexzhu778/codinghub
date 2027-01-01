//! Unified 9-engine conversation dispatcher (`ConversationDispatcher`).
//!
//! Mirrors `resolveTranscript`, `paneTranscript`, `paneConversation`, `readCommandTranscript`,
//! `toolOutput`, and `conversationImage` in `ovis/server/conversation.ts` for the 9 supported
//! engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use ovis_claude_transcript::transcript_records::hc_notes;
use ovis_codex_rollout_parser::rollout_thread;
use ovis_conv_normalize::{
    ConversationMetadata, ConversationPage, ConversationSource, ConversationTurn,
    RecognizedConversation, RevisionStat, StreamSource, SupportedEngine, TurnRole, answer_version,
    with_served_codex, with_told_mode,
};
use ovis_conv_pagination::{AuthorizedIdentity, TranscriptState};
use ovis_grok_omp_acp_readers::grok::{FileStat as GrokFileStat, grok_image, grok_projection};
use ovis_grok_omp_acp_readers::protocol::Activity as GrokActivity;
use ovis_pane_state::start_screen::{reads_start_screen, start_screen_metadata};
use ovis_pane_state::{AgentStatus, HerdrPane, SessionSnapshot};
use serde_json::Value;

use crate::assets::{
    TranscriptPicture, codex_prompt_image, codex_tool_image, is_supported_image_ref,
    is_valid_tool_ref, omp_transcript_image, pi_transcript_image, read_authorized,
    transcript_image, transcript_tool_output, trim_tool_output,
};
use crate::command_transcript::{CommandTranscript, CommandTranscriptCache};
use crate::error::{ConvDispatcherError, Result};
use crate::push::ConversationWatchCoordinator;
use crate::runtime::{AcpAsset, EngineReader, EngineResolveContext, NativeTranscript, PaneRuntime};

/// Options for [`ConversationDispatcher::pane_transcript`] and [`ConversationDispatcher::pane_conversation`].
#[derive(Debug, Default, Clone)]
pub struct DispatchOptions<'a> {
    pub codex_home: Option<&'a str>,
    pub opencode_db: Option<&'a str>,
    pub grok_home: Option<&'a str>,
    pub agy_history_id: Option<&'a str>,
    pub fresh_kimi: bool,
    pub kimi_fresh_after: Option<u64>,
}

/// Unified Layer 3 dispatcher orchestrating all 9 supported engines, Layer 1 normalization,
/// Layer 2 pagination/caching, command transcripts, tool outputs, images, and watch/delta push.
pub struct ConversationDispatcher<R: PaneRuntime> {
    runtime: R,
    readers: HashMap<SupportedEngine, Box<dyn EngineReader>>,
    transcript_state: TranscriptState,
    command_cache: CommandTranscriptCache,
    watches: ConversationWatchCoordinator,
    pane_bindings: HashMap<String, String>,
    written_sessions: HashSet<String>,
    pane_sessions: HashMap<String, HashSet<String>>,
    forgets: u64,
    pane_forgotten_at: HashMap<String, u64>,
}

impl<R: PaneRuntime> ConversationDispatcher<R> {
    /// Creates a new dispatcher backed by `runtime`.
    #[must_use]
    pub fn new(runtime: R) -> Self {
        Self {
            runtime,
            readers: HashMap::new(),
            transcript_state: TranscriptState::new(),
            command_cache: CommandTranscriptCache::new(),
            watches: ConversationWatchCoordinator::new(),
            pane_bindings: HashMap::new(),
            written_sessions: HashSet::new(),
            pane_sessions: HashMap::new(),
            forgets: 0,
            pane_forgotten_at: HashMap::new(),
        }
    }

    /// Registers a custom [`EngineReader`] for one of the 9 supported engines.
    pub fn register_reader(&mut self, reader: Box<dyn EngineReader>) {
        self.readers.insert(reader.engine(), reader);
    }

    /// Returns a reference to the underlying runtime.
    #[must_use]
    pub fn runtime(&self) -> &R {
        &self.runtime
    }

    /// Returns a mutable reference to the Layer 2 [`TranscriptState`].
    pub fn transcript_state_mut(&mut self) -> &mut TranscriptState {
        &mut self.transcript_state
    }

    /// Returns a reference to the Layer 2 [`TranscriptState`].
    #[must_use]
    pub fn transcript_state(&self) -> &TranscriptState {
        &self.transcript_state
    }

    /// Returns a mutable reference to the push/watch coordinator.
    pub fn watches_mut(&mut self) -> &mut ConversationWatchCoordinator {
        &mut self.watches
    }

    /// Returns a reference to the push/watch coordinator.
    #[must_use]
    pub fn watches(&self) -> &ConversationWatchCoordinator {
        &self.watches
    }

    /// Clears cached transcript state for `path` (or all paths if `None`).
    pub fn forget_transcript_state(&mut self, path: Option<&Path>) {
        self.forgets = self.forgets.saturating_add(1);
        self.command_cache.forget(path);
        if path.is_none() {
            self.transcript_state.forget_transcript_state();
            self.pane_bindings.clear();
            self.written_sessions.clear();
            self.pane_sessions.clear();
            self.pane_forgotten_at.clear();
        }
    }

    /// Clears all cached state associated with `pane_id`.
    pub fn forget_pane_transcript_state(&mut self, pane_id: &str) {
        self.forgets = self.forgets.saturating_add(1);
        self.pane_forgotten_at
            .insert(pane_id.to_string(), self.forgets);
        self.transcript_state.forget_pane_transcript_state(pane_id);
        ovis_conv_pagination::forget_pane_transcript_state(pane_id);
        self.pane_bindings.remove(pane_id);
        self.runtime.forget_launched(pane_id);
        if let Some(sessions) = self.pane_sessions.remove(pane_id) {
            for s in sessions {
                self.written_sessions.remove(&s);
            }
        }
    }

    fn forgotten_since(&self, pane_id: &str, since: u64) -> bool {
        self.pane_forgotten_at
            .get(pane_id)
            .is_some_and(|&at| at > since)
    }

    fn note_binding(&mut self, pane_id: &str, transcript: &NativeTranscript) {
        self.pane_bindings
            .insert(pane_id.to_string(), transcript.binding_key());
    }

    fn rebound(&self, pane_id: &str, transcript: &NativeTranscript) -> bool {
        self.pane_bindings
            .get(pane_id)
            .is_some_and(|bound| bound != &transcript.binding_key())
    }

    fn remember_pane_session(&mut self, pane_id: &str, key: String) {
        self.written_sessions.insert(key.clone());
        self.pane_sessions
            .entry(pane_id.to_string())
            .or_default()
            .insert(key);
    }

    /// Reads the pane's live screen only when viewport is pinned at the bottom with stable
    /// scrollback before and after the read.
    ///
    /// Mirrors `bottomViewport` in `ovis/server/conversation.ts:2306-2313`.
    #[must_use]
    pub fn bottom_viewport(&self, pane_id: &str) -> String {
        let Some(before) = self.runtime.pane_scroll_info(pane_id) else {
            return String::new();
        };
        if before.offset_from_bottom != 0 {
            return String::new();
        }
        let Some(text) = self.runtime.pane_read_visible(pane_id) else {
            return String::new();
        };
        if text.is_empty() {
            return String::new();
        }
        let Some(after) = self.runtime.pane_scroll_info(pane_id) else {
            return String::new();
        };
        if after.offset_from_bottom == 0
            && after.max_offset_from_bottom == before.max_offset_from_bottom
        {
            text
        } else {
            String::new()
        }
    }

    fn screen_metadata(&self, pane_id: &str, source: ConversationSource) -> ConversationMetadata {
        let screen = self.bottom_viewport(pane_id);
        let parsed = start_screen_metadata(source.as_str(), &screen);
        ConversationMetadata {
            model: parsed.model,
            reasoning_effort: parsed.reasoning_effort,
            permission_mode: None,
            provider: None,
            context: None,
        }
    }

    fn not_begun(
        &self,
        pane_id: &str,
        source: ConversationSource,
        id: String,
        read: Option<ConversationMetadata>,
        from_screen: bool,
    ) -> RecognizedConversation {
        let screen = from_screen || reads_start_screen(source.as_str());
        let metadata = read.unwrap_or_else(|| {
            if screen && source != ConversationSource::AgyTranscript {
                self.screen_metadata(pane_id, source)
            } else {
                ConversationMetadata {
                    model: None,
                    reasoning_effort: None,
                    permission_mode: None,
                    provider: None,
                    context: None,
                }
            }
        });
        let model_sig = metadata.model.as_deref().unwrap_or("null");
        let effort_sig = metadata.reasoning_effort.as_deref().unwrap_or("null");
        let version = answer_version(&id, &format!("{model_sig}\0{effort_sig}"));
        let answer = RecognizedConversation {
            source: source.as_str().to_string(),
            turns: Vec::new(),
            metadata: metadata.clone(),
            screen: if screen { Some(true) } else { None },
            cursor: None,
            abandoned: None,
            history_id: id,
            version,
            transcript_bytes: None,
            activity: None,
        };
        if source != ConversationSource::CodexTranscript {
            return answer;
        }
        let served_settings = self.runtime.served_status(pane_id).and_then(|s| s.settings);
        let effective = served_settings.map(|mut s| {
            if s.initial == Some(true) {
                if let Some(m) = metadata.model.clone() {
                    s.model = Some(m);
                }
                if let Some(e) = metadata.reasoning_effort.clone() {
                    s.effort = Some(e);
                }
            }
            s
        });
        with_served_codex(answer, effective.as_ref(), None)
    }

    fn on_not_started(
        &self,
        pane_id: &str,
        snapshot: &SessionSnapshot,
        page: &ConversationPage,
        session_id: String,
        source: ConversationSource,
        identity: String,
    ) -> Result<RecognizedConversation> {
        let written_key = format!("{}\0{identity}", source.as_str());
        if self.written_sessions.contains(&written_key) {
            return Err(ConvDispatcherError::unavailable("transcript_missing"));
        }
        if page.before.is_some() || page.since.is_some() || page.from.is_some() {
            return Err(ConvDispatcherError::HistoryChanged);
        }
        let status = snapshot
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.agent_status.clone());
        if (status == Some(AgentStatus::Working)
            && source != ConversationSource::ClaudeTranscript
            && source != ConversationSource::AgyTranscript)
            || status == Some(AgentStatus::Blocked)
        {
            return Err(ConvDispatcherError::NotStarted {
                session_id,
                transcript_source: source,
                identity,
            });
        }
        Ok(self.not_begun(
            pane_id,
            source,
            format!("unwritten:{session_id}"),
            None,
            false,
        ))
    }

    fn resolve_engine_for_pane(&self, pane: &HerdrPane) -> Result<SupportedEngine> {
        let Some(raw_agent) = pane.agent.as_deref().filter(|s| !s.is_empty()) else {
            return Err(ConvDispatcherError::unavailable("no_recognized_transcript"));
        };
        if raw_agent == "kimi-code" {
            return Ok(SupportedEngine::Kimi);
        }
        SupportedEngine::parse(raw_agent)
            .map_err(|_| ConvDispatcherError::UnsupportedEngine(raw_agent.to_string()))
    }

    /// Resolves a pane to its active [`NativeTranscript`] across the 9 supported engines.
    ///
    /// Rejects unsupported/pruned engines with [`ConvDispatcherError::UnsupportedEngine`].
    /// Mirrors `paneTranscript` and `resolveTranscript` in `ovis/server/conversation.ts:2094-2292`.
    pub fn pane_transcript(
        &mut self,
        pane_id: &str,
        snapshot: Option<&SessionSnapshot>,
        options: &DispatchOptions<'_>,
    ) -> Result<NativeTranscript> {
        let owned_snapshot: SessionSnapshot;
        let snap = match snapshot {
            Some(s) => s,
            None => {
                owned_snapshot = self.runtime.session_snapshot()?;
                &owned_snapshot
            }
        };

        let pane = snap
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .ok_or_else(|| ConvDispatcherError::unavailable("pane_not_found"))?;

        if let Some(acp_path) = self.runtime.acp_path_for_pane(pane_id) {
            return Ok(NativeTranscript::Acp { path: acp_path });
        }

        let cwd = pane.cwd.as_deref().unwrap_or("");
        if cwd.is_empty() {
            return if pane.agent.as_deref().is_some_and(|a| !a.is_empty()) {
                Err(ConvDispatcherError::unavailable_with_diagnostic(
                    "no_recognized_transcript",
                    "agent_cwd_missing",
                ))
            } else {
                Err(ConvDispatcherError::unavailable("no_recognized_transcript"))
            };
        }

        let engine = self.resolve_engine_for_pane(pane)?;
        let session_cwd = pane
            .foreground_cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(cwd);

        let ctx = EngineResolveContext {
            pane,
            cwd,
            session_cwd,
            panes: &snap.panes,
            codex_home: options.codex_home,
            opencode_db: options.opencode_db,
            grok_home: options.grok_home,
            known_processes: None,
            agy_history_id: options.agy_history_id,
            fresh_kimi: options.fresh_kimi,
            kimi_fresh_after: options.kimi_fresh_after,
        };

        let resolved = if let Some(reader) = self.readers.get(&engine) {
            reader.resolve(&ctx)?
        } else {
            self.runtime.resolve_engine(engine, &ctx)?
        };

        self.note_binding(pane_id, &resolved);
        Ok(resolved)
    }

    /// Reads and enriches a pane's paginated conversation, rewriting `hc` notes into notice parts
    /// for non-ACP sources.
    ///
    /// Mirrors `paneConversation` and `readPaneConversation` in `ovis/server/conversation.ts:2316-2652`.
    pub fn pane_conversation(
        &mut self,
        pane_id: &str,
        page: &ConversationPage,
        options: &DispatchOptions<'_>,
    ) -> Result<RecognizedConversation> {
        let mut conversation = self.read_pane_conversation(pane_id, page, options)?;
        if conversation.source != ConversationSource::Acp.as_str() {
            conversation.turns = apply_hc_notes(conversation.turns);
        }
        Ok(conversation)
    }

    fn read_pane_conversation(
        &mut self,
        pane_id: &str,
        page: &ConversationPage,
        options: &DispatchOptions<'_>,
    ) -> Result<RecognizedConversation> {
        let socket = self.runtime.herdr_socket_path();
        let snapshot = self.runtime.session_snapshot()?;
        let mut resolve_opts = options.clone();
        if resolve_opts.agy_history_id.is_none() {
            resolve_opts.agy_history_id = page.history_id.as_deref();
        }

        let resolved = match self.pane_transcript(pane_id, Some(&snapshot), &resolve_opts) {
            Ok(t) => {
                self.runtime.forget_launched(pane_id);
                t
            }
            Err(ConvDispatcherError::NotStarted {
                session_id,
                transcript_source,
                identity,
            }) => {
                self.runtime.forget_launched(pane_id);
                return self.on_not_started(
                    pane_id,
                    &snapshot,
                    page,
                    session_id,
                    transcript_source,
                    identity,
                );
            }
            Err(err @ ConvDispatcherError::Unavailable { .. }) => {
                let Some(pane) = snapshot.panes.iter().find(|p| p.pane_id == pane_id) else {
                    self.runtime.forget_launched(pane_id);
                    return Err(err);
                };
                let status_str = match &pane.agent_status {
                    AgentStatus::Idle => Some("idle"),
                    AgentStatus::Working => Some("working"),
                    AgentStatus::Blocked => Some("blocked"),
                    AgentStatus::Done => Some("done"),
                    AgentStatus::Unknown => Some("unknown"),
                    AgentStatus::Other(other) => Some(other.as_str()),
                };
                if let Some((launch_source, history_id)) =
                    self.runtime.launched_not_begun(pane_id, status_str)
                {
                    if page.before.is_some() || page.since.is_some() || page.from.is_some() {
                        return Err(ConvDispatcherError::HistoryChanged);
                    }
                    return Ok(self.not_begun(pane_id, launch_source, history_id, None, false));
                }
                let unpaged = page.before.is_none() && page.since.is_none() && page.from.is_none();
                let idle_like = !matches!(
                    pane.agent_status,
                    AgentStatus::Working | AgentStatus::Blocked
                );
                let reason = err.unavailable_reason().unwrap_or("");
                if unpaged {
                    if pane.agent.as_deref() == Some("codex") {
                        let text = self.bottom_viewport(pane_id);
                        let parsed = start_screen_metadata("codex-transcript", &text);
                        let screen = ConversationMetadata {
                            model: parsed.model,
                            reasoning_effort: parsed.reasoning_effort,
                            permission_mode: None,
                            provider: None,
                            context: None,
                        };
                        if reason == "no_session_path"
                            && screen.model.is_some()
                            && idle_like
                            && let Some(fresh) =
                                self.runtime
                                    .fresh_session(SupportedEngine::Codex, pane, &text)
                        {
                            return Ok(self.not_begun(
                                pane_id,
                                ConversationSource::CodexTranscript,
                                fresh,
                                Some(screen),
                                false,
                            ));
                        }
                        if screen.model.is_some() {
                            return Err(ConvDispatcherError::unavailable_with_screen(
                                reason, screen,
                            ));
                        }
                    }
                    if pane.agent.as_deref() == Some("agy")
                        && reason == "no_session_path"
                        && idle_like
                    {
                        let text = self.bottom_viewport(pane_id);
                        if let Some(fresh) =
                            self.runtime
                                .fresh_session(SupportedEngine::Agy, pane, &text)
                        {
                            let parsed = start_screen_metadata("agy-transcript", &text);
                            let screen = ConversationMetadata {
                                model: parsed.model,
                                reasoning_effort: parsed.reasoning_effort,
                                permission_mode: None,
                                provider: None,
                                context: None,
                            };
                            return Ok(self.not_begun(
                                pane_id,
                                ConversationSource::AgyTranscript,
                                fresh,
                                Some(screen),
                                false,
                            ));
                        }
                    }
                    if pane.agent.as_deref() == Some("opencode")
                        && reason == "no_session_id"
                        && idle_like
                    {
                        let text = self.bottom_viewport(pane_id);
                        if let Some(fresh) =
                            self.runtime
                                .fresh_session(SupportedEngine::Opencode, pane, &text)
                        {
                            return Ok(self.not_begun(
                                pane_id,
                                ConversationSource::OpencodeTranscript,
                                fresh,
                                Some(ConversationMetadata {
                                    model: None,
                                    reasoning_effort: None,
                                    permission_mode: None,
                                    provider: None,
                                    context: None,
                                }),
                                true,
                            ));
                        }
                    }
                }
                return Err(err);
            }
            Err(other) => return Err(other),
        };

        // Non-file-stream engines: ACP (`zcode`) and OpenCode.
        if let NativeTranscript::Acp { ref path } = resolved {
            if self.runtime.acp_path_for_pane(pane_id).as_deref() != Some(path.as_str()) {
                return Err(ConvDispatcherError::HistoryChanged);
            }
            return self.runtime.acp_page(pane_id, page);
        }

        if let NativeTranscript::Opencode {
            ref path,
            ref session,
        } = resolved
        {
            return self.runtime.opencode_conversation(path, session, page);
        }

        if let NativeTranscript::Copilot {
            ref path,
            ref session,
        } = resolved
        {
            return self.runtime.copilot_conversation(path, session, page);
        }

        if let NativeTranscript::Devin {
            ref path,
            ref session,
        } = resolved
        {
            return self.runtime.devin_conversation(path, session, page);
        }

        if let NativeTranscript::Muse {
            ref path,
            ref session,
        } = resolved
        {
            return self.runtime.muse_conversation(path, session, page);
        }

        if let NativeTranscript::Cmd { ref path } = resolved {
            return self.runtime.cmd_conversation(path, page);
        }

        let forgets_before = self.forgets;
        let path_buf = Path::new(resolved.path()).to_path_buf();

        let mut answer = match &resolved {
            NativeTranscript::Agy { path, .. } => {
                let projection = self
                    .runtime
                    .agy_projection(Path::new(path))
                    .ok_or_else(|| ConvDispatcherError::unavailable("transcript_missing"))?;
                let authorized =
                    RevisionStat::from_path(Path::new(path))
                        .ok()
                        .map(|s| AuthorizedIdentity {
                            dev: s.dev,
                            ino: s.ino,
                        });
                self.transcript_state
                    .agy_transcript_page(
                        Path::new(path),
                        &projection,
                        page,
                        options.codex_home.map(Path::new),
                        authorized,
                    )
                    .map_err(ConvDispatcherError::from_pagination)?
            }
            other => {
                let stream_source = other
                    .stream_source()
                    .ok_or_else(|| ConvDispatcherError::unavailable("no_recognized_transcript"))?;
                let effective_codex_home = match other {
                    NativeTranscript::Codex { codex_home, .. } => {
                        codex_home.as_deref().or(options.codex_home)
                    }
                    _ => options.codex_home,
                };
                let pi_agent_dir = match other {
                    NativeTranscript::Pi { agent_dir, .. } => {
                        Some(agent_dir.as_deref().map(Path::new))
                    }
                    _ => None,
                };
                ovis_conv_pagination::global_state()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remember_pane_read(pane_id, &path_buf.to_string_lossy());
                ovis_conv_pagination::transcript_page(
                    stream_source,
                    &path_buf,
                    page,
                    effective_codex_home.map(Path::new),
                    pi_agent_dir,
                )
                .map_err(ConvDispatcherError::from_pagination)?
            }
        };

        let is_live = self.runtime.herdr_socket_path() == socket
            && !self.forgotten_since(pane_id, forgets_before);
        if !is_live || self.rebound(pane_id, &resolved) {
            return Err(ConvDispatcherError::unavailable("no_session_id"));
        }

        // Re-verify pane binding after read (mirrors conversation.ts:2553-2565).
        let fresh_opts = DispatchOptions {
            fresh_kimi: true,
            ..options.clone()
        };
        let fresh = match self.pane_transcript(pane_id, None, &fresh_opts) {
            Ok(t) => t,
            Err(ConvDispatcherError::NotStarted {
                session_id,
                transcript_source,
                identity,
            }) => {
                return self.on_not_started(
                    pane_id,
                    &snapshot,
                    page,
                    session_id,
                    transcript_source,
                    identity,
                );
            }
            Err(err) => return Err(err),
        };
        let still_live = self.runtime.herdr_socket_path() == socket
            && !self.forgotten_since(pane_id, forgets_before);
        if fresh.source() != resolved.source() || fresh.path() != resolved.path() || !still_live {
            return Err(ConvDispatcherError::unavailable("no_session_id"));
        }
        if let (NativeTranscript::Kimi { owner: o1, .. }, NativeTranscript::Kimi { owner: o2, .. }) =
            (&resolved, &fresh)
            && o1 != o2
        {
            return Err(ConvDispatcherError::unavailable("no_session_id"));
        }

        // Session identity for writtenSessions tracking.
        let identity: Option<String> = match &resolved {
            NativeTranscript::Agy { path, .. } | NativeTranscript::Kimi { path, .. } => {
                Some(path.clone())
            }
            NativeTranscript::Claude { path, .. } => Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(String::from),
            NativeTranscript::Pi { path, .. } | NativeTranscript::Omp { path, .. } => {
                fs::canonicalize(path)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            }
            _ => None,
        };

        let pane_status = snapshot
            .panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.agent_status.clone());

        // Grok working/blocked empty-turns revision guard.
        if let NativeTranscript::Grok { ref path } = resolved
            && answer.turns.is_empty()
            && page.before.is_none()
            && matches!(
                pane_status,
                Some(AgentStatus::Working | AgentStatus::Blocked)
            )
        {
            let rev = grok_stat(Path::new(path))
                .and_then(|st| grok_projection(Path::new(path), st).ok())
                .map(|p| p.revision);
            if rev.is_none() || rev.as_deref() == Some("0") {
                return Err(ConvDispatcherError::unavailable("transcript_missing"));
            }
        }

        // Agy live screen metadata + store verification.
        let agy_screen = if matches!(resolved, NativeTranscript::Agy { .. }) {
            Some(self.screen_metadata(pane_id, ConversationSource::AgyTranscript))
        } else {
            None
        };
        if let NativeTranscript::Agy { ref store, .. } = resolved {
            let pane = snapshot
                .panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .ok_or_else(|| ConvDispatcherError::unavailable("no_session_path"))?;
            if self.runtime.agy_store(pane).as_ref() != Some(store) {
                return Err(ConvDispatcherError::unavailable("no_session_path"));
            }
        }
        if agy_screen.is_some()
            && (self.runtime.herdr_socket_path() != socket
                || self.forgotten_since(pane_id, forgets_before)
                || self.rebound(pane_id, &resolved))
        {
            return Err(ConvDispatcherError::unavailable("no_session_id"));
        }

        if let Some(ref id) = identity {
            self.remember_pane_session(pane_id, format!("{}\0{id}", resolved.source().as_str()));
        }

        // Claude told_mode & statusline context window enrichment.
        if matches!(resolved, NativeTranscript::Claude { .. })
            && let Some(ref id) = identity
        {
            let told = self.runtime.told_mode(pane_id);
            answer = with_told_mode(answer, told.as_ref(), id);
            if let Some(ref mut ctx) = answer.metadata.context
                && let Some(window) = self.runtime.statusline_context_window(
                    id,
                    answer.metadata.model.as_deref(),
                    Path::new(resolved.path()),
                )
            {
                ctx.window = Some(window);
                answer.version = answer_version(&answer.version, &window.to_string());
                return Ok(answer);
            }
        }

        // Codex served_status enrichment.
        if matches!(resolved, NativeTranscript::Codex { .. })
            && let Some(served) = self.runtime.served_status(pane_id)
            && rollout_thread(resolved.path())
                .is_some_and(|t| t == served.thread_id.to_ascii_lowercase())
        {
            answer = with_served_codex(answer, served.settings.as_ref(), served.model.as_deref());
        }

        // Grok activity enrichment.
        if let NativeTranscript::Grok { ref path } = resolved {
            let st = grok_stat(Path::new(path))
                .ok_or_else(|| ConvDispatcherError::unavailable("transcript_missing"))?;
            let proj = grok_projection(Path::new(path), st)
                .map_err(|_| ConvDispatcherError::unavailable("transcript_missing"))?;
            answer.activity = Some(grok_activity_str(proj.activity).to_string());
            return Ok(answer);
        }

        // Agy live screen overlay.
        if let Some(screen) = agy_screen {
            let model = screen
                .model
                .clone()
                .or_else(|| answer.metadata.model.clone());
            let reasoning_effort = if screen.model.is_some() {
                screen.reasoning_effort.clone()
            } else {
                screen
                    .reasoning_effort
                    .clone()
                    .or_else(|| answer.metadata.reasoning_effort.clone())
            };
            answer.screen = Some(true);
            answer.metadata.model = model.clone();
            answer.metadata.reasoning_effort = reasoning_effort.clone();
            let model_sig = model.as_deref().unwrap_or("null");
            let effort_sig = reasoning_effort.as_deref().unwrap_or("null");
            answer.version = answer_version(&answer.version, &format!("{model_sig}\0{effort_sig}"));
            return Ok(answer);
        }

        Ok(answer)
    }

    /// Reads the windowed command transcript for `pane_id`.
    ///
    /// Mirrors `readCommandTranscript` in `ovis/server/conversation.ts:2685-2776`.
    pub fn read_command_transcript(
        &mut self,
        pane_id: &str,
        options: &DispatchOptions<'_>,
    ) -> Result<Option<CommandTranscript>> {
        let resolved = self.pane_transcript(pane_id, None, options)?;
        let Some(stream_source) = resolved.stream_source() else {
            return Ok(None);
        };
        let path = Path::new(resolved.path());
        let auth_id = resolved.file_identity();
        Ok(self.command_cache.read(stream_source, path, auth_id))
    }

    /// Reads a tool output by reference for `pane_id` across all 9 supported engines.
    ///
    /// Mirrors `toolOutput` in `ovis/server/conversation.ts:3481-3565`.
    pub fn tool_output(
        &mut self,
        pane_id: &str,
        ref_id: &str,
        options: &DispatchOptions<'_>,
    ) -> Option<String> {
        if let Some(asset) = self.runtime.acp_asset(pane_id, ref_id) {
            return match asset {
                AcpAsset::Text(t) => Some(t),
                AcpAsset::Picture(_) => None,
            };
        }
        if !is_valid_tool_ref(ref_id) {
            return None;
        }
        let socket = self.runtime.herdr_socket_path();
        let forgets_before = self.forgets;
        let snapshot = self.runtime.session_snapshot().ok()?;
        let pane = snapshot.panes.iter().find(|p| p.pane_id == pane_id)?;
        if pane.cwd.as_deref().unwrap_or("").is_empty() {
            return None;
        }

        let resolved = self
            .pane_transcript(pane_id, Some(&snapshot), options)
            .ok()?;
        if let NativeTranscript::Opencode {
            ref path,
            ref session,
        } = resolved
        {
            return self
                .runtime
                .opencode_tool_output(path, session, ref_id)
                .map(trim_tool_output);
        }

        let output = match &resolved {
            NativeTranscript::Agy { path, .. } => {
                self.runtime.agy_tool_output(Path::new(path), ref_id)
            }
            NativeTranscript::Codex {
                path, codex_home, ..
            } => {
                let effective_home = codex_home.as_deref().or(options.codex_home).map(Path::new);
                read_authorized(Path::new(path), || {
                    transcript_tool_output(
                        StreamSource::CodexTranscript,
                        Path::new(path),
                        ref_id,
                        effective_home,
                    )
                })
            }
            NativeTranscript::Pi { path, .. } => read_authorized(Path::new(path), || {
                transcript_tool_output(StreamSource::PiTranscript, Path::new(path), ref_id, None)
            }),
            other => {
                let stream_source = other.stream_source()?;
                transcript_tool_output(
                    stream_source,
                    Path::new(other.path()),
                    ref_id,
                    options.codex_home.map(Path::new),
                )
            }
        };

        if let NativeTranscript::Kimi { ref owner, .. } = resolved
            && output.is_some()
        {
            if self.rebound(pane_id, &resolved) {
                return None;
            }
            let fresh_opts = DispatchOptions {
                fresh_kimi: true,
                ..options.clone()
            };
            let fresh = self.pane_transcript(pane_id, None, &fresh_opts).ok()?;
            if fresh.source() != resolved.source()
                || fresh.path() != resolved.path()
                || self.rebound(pane_id, &resolved)
            {
                return None;
            }
            if let NativeTranscript::Kimi {
                owner: fresh_owner, ..
            } = fresh
                && fresh_owner != *owner
            {
                return None;
            }
        }

        if let NativeTranscript::Agy { ref store, .. } = resolved
            && self.runtime.agy_store(pane).as_ref() != Some(store)
        {
            return None;
        }

        let live = self.runtime.herdr_socket_path() == socket
            && !self.forgotten_since(pane_id, forgets_before);
        if live { output } else { None }
    }

    /// Reads an image asset by reference for `pane_id` across all 9 supported engines.
    ///
    /// Mirrors `conversationImage` in `ovis/server/conversation.ts:2930-2961`.
    pub fn conversation_image(
        &mut self,
        pane_id: &str,
        ref_id: &str,
        options: &DispatchOptions<'_>,
    ) -> Option<TranscriptPicture> {
        if let Some(asset) = self.runtime.acp_asset(pane_id, ref_id) {
            return match asset {
                AcpAsset::Picture(p) => Some(p),
                AcpAsset::Text(_) => None,
            };
        }
        if !is_supported_image_ref(ref_id) {
            return None;
        }
        let snapshot = self.runtime.session_snapshot().ok()?;
        let pane = snapshot.panes.iter().find(|p| p.pane_id == pane_id)?;
        let cwd = pane.cwd.as_deref().filter(|s| !s.is_empty())?;
        let resolved = self
            .pane_transcript(pane_id, Some(&snapshot), options)
            .ok()?;

        match resolved {
            NativeTranscript::Opencode { path, session } => {
                self.runtime.opencode_image(&path, &session, ref_id)
            }
            NativeTranscript::Codex {
                path, codex_home, ..
            } => {
                let effective_home = codex_home.as_deref().or(options.codex_home).map(Path::new);
                if ovis_conversation_and_ledgers::codex_images::parse_codex_tool_image_ref(ref_id)
                    .is_some()
                {
                    codex_tool_image(Path::new(&path), ref_id, effective_home)
                } else {
                    codex_prompt_image(Path::new(&path), ref_id, Path::new(cwd), effective_home)
                }
            }
            NativeTranscript::Pi { path, .. } => read_authorized(Path::new(&path), || {
                pi_transcript_image(Path::new(&path), ref_id)
            }),
            NativeTranscript::Grok { path } => {
                grok_image(Path::new(&path), ref_id).map(|g| TranscriptPicture {
                    media_type: g.media_type,
                    bytes: g.bytes,
                })
            }
            NativeTranscript::Agy { path, .. } => self.runtime.agy_image(Path::new(&path), ref_id),
            NativeTranscript::Omp { path, blobs, .. } => {
                omp_transcript_image(Path::new(&path), ref_id, Some(blobs.as_deref()))
            }
            NativeTranscript::Claude { path, .. } => transcript_image(Path::new(&path), ref_id),
            NativeTranscript::Kimi { .. }
            | NativeTranscript::Acp { .. }
            | NativeTranscript::Copilot { .. }
            | NativeTranscript::Devin { .. }
            | NativeTranscript::Muse { .. }
            | NativeTranscript::Cmd { .. } => None,
        }
    }
}

fn apply_hc_notes(turns: Vec<ConversationTurn>) -> Vec<ConversationTurn> {
    turns
        .into_iter()
        .map(|mut turn| {
            if turn.role != TurnRole::User || turn.parts.len() != 1 {
                return turn;
            }
            let text = turn.parts[0]
                .as_object()
                .filter(|obj| obj.get("kind").and_then(Value::as_str) == Some("text"))
                .and_then(|obj| obj.get("text").and_then(Value::as_str));
            if let Some(t) = text
                && let Some(notices) = hc_notes(t)
            {
                turn.parts = notices
                    .into_iter()
                    .map(|n| {
                        let mut map = serde_json::Map::new();
                        map.insert("kind".to_owned(), Value::String("notice".to_owned()));
                        map.insert("text".to_owned(), Value::String(n.text));
                        if let Some(src) = n.source {
                            map.insert("source".to_owned(), Value::String(src));
                        }
                        Value::Object(map)
                    })
                    .collect();
            }
            turn
        })
        .collect()
}

const fn grok_activity_str(activity: GrokActivity) -> &'static str {
    match activity {
        GrokActivity::Thinking => "thinking",
        GrokActivity::Working => "working",
        GrokActivity::Idle => "idle",
    }
}

fn grok_stat(path: &Path) -> Option<GrokFileStat> {
    let st = RevisionStat::from_path(path).ok()?;
    Some(GrokFileStat {
        dev: st.dev,
        ino: st.ino,
        size: st.size,
        mtime_ms: i64::try_from(st.mtime_ns / 1_000_000).unwrap_or(0),
        ctime_ms: i64::try_from(st.ctime_ns / 1_000_000).unwrap_or(0),
    })
}
