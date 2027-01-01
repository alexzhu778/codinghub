//! 1:1 Rust port of `ovis/server/opencode-native.ts`.
//!
//! Tracks verified OpenCode v2 panes, shared event stream lifecycle, catalog caching,
//! live conversation deltas, prompt change wakes, skill attachment filtering, and
//! native command outcome watches (`session.inbox.*`, `session.execution.*`, `session.compaction.*`).

use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::{IndexMap, IndexSet};
use js_blank::js_trim;
use ovis_conversation_delta::{ConversationDeltaEvent, DeltaKind};
use ovis_grok_omp_acp_readers::opencode_skill_attach::{PromptPiece, skill_tokens};
use ovis_outcome::{
    CommandForm, CommandFormMatch, CommandInteraction, CommandProvenance,
    CommandProvenanceTransport, CommandSend, CommandSource, CommandTrigger, CommandVisibility,
    ExternalEvidence, ExternalEvidenceKind, SkillOrigin, SlashCommand,
};
use ovis_pane_state::HerdrPane;
use ovis_skills_scanner::agent_source;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::opencode::opencode_session_id;

/// How long a pane's OpenCode v2 verification stays fresh (`5_000` ms).
pub const PANE_VERIFIED_MS: i64 = 5_000;

/// Maximum lifetime of an active command watch (`10 * 60_000` ms).
pub const WATCH_MS: i64 = 10 * 60_000;

/// Maximum concurrent active command watches (`64`).
pub const WATCH_MAX: usize = 64;

/// Maximum buffered early events per watch (`256`).
pub const EARLY_MAX: usize = 256;

/// Maximum cached directory catalogs (`64`).
pub const CATALOG_MAX: usize = 64;

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Connection configuration for a running OpenCode v2 background service (`service.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeServiceConfig {
    pub base_url: String,
    pub port: u16,
    pub pid: i64,
    pub password: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Verified OpenCode background service info.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeService {
    pub config: OpenCodeServiceConfig,
    pub version: String,
}

/// One event received from OpenCode's `/api/event` stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(default)]
    pub data: Map<String, Value>,
}

/// Command entry returned by OpenCode's catalog endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeCatalogCommand {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Skill entry returned by OpenCode's catalog endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeCatalogSkill {
    pub id: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Combined commands + skills catalog returned by OpenCode v2.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeCatalog {
    #[serde(default)]
    pub commands: Vec<OpenCodeCatalogCommand>,
    #[serde(default)]
    pub skills: Vec<OpenCodeCatalogSkill>,
}

/// Foreground process root summary for a pane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneProcessSummary {
    /// Foreground process PID (`<= 0` means unknown).
    pub pid: Option<i64>,
    /// True when a non-OpenCode harness holds the pane despite the herdr label.
    pub overridden_by_other_agent: bool,
}

/// Snapshot of [`OpenCodeNativeRuntime`] state (`openCodeNativeState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCodeNativeState {
    pub stream: bool,
    pub panes: Vec<String>,
}

/// Result of [`OpenCodeNativeRuntime::open_code_pane_service`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundOpenCodeService {
    pub service: OpenCodeService,
    pub session_id: String,
}

/// Result of [`OpenCodeNativeRuntime::open_code_skills_to_type`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillsToTypeResult {
    pub sent: Option<CommandSend>,
    pub skills: Vec<String>,
}

/// Injectable I/O and callback backend for [`OpenCodeNativeRuntime`].
pub trait OpenCodeNativeBackend {
    /// Reads current epoch time in milliseconds.
    fn now_ms(&self) -> i64;
    /// Looks up foreground process summary for `pane_id`.
    fn pane_process_roots(&mut self, pane_id: &str, label: &str) -> Option<PaneProcessSummary>;
    /// Probes the verified running OpenCode service from `state_dir`.
    fn open_code_service(&mut self, state_dir: Option<&str>) -> Option<OpenCodeService>;
    /// Checks whether the running OpenCode service hosts `session_id`.
    fn open_code_has_session(&mut self, config: &OpenCodeServiceConfig, session_id: &str) -> bool;
    /// Lists commands and skills for `directory` from the running OpenCode service.
    fn list_open_code_catalog(
        &mut self,
        config: &OpenCodeServiceConfig,
        directory: &str,
    ) -> Option<OpenCodeCatalog>;
    /// Called when the runtime opens a new event stream for `config` (returns a stream handle id).
    fn open_event_stream(&mut self, config: &OpenCodeServiceConfig) -> u64;
    /// Called when the runtime closes a previously opened event stream.
    fn close_event_stream(&mut self, stream_id: u64);
    /// Records native command completion evidence (`noteCommandEvidence`).
    fn note_command_evidence(&mut self, pane_id: &str, send_id: &str, evidence: ExternalEvidence);
    /// Publishes a live conversation delta (`publishConversationDelta`).
    fn publish_conversation_delta(&mut self, pane_id: &str, event: ConversationDeltaEvent);
    /// Notifies prompt-change listeners (`onOpenCodePromptChange`).
    fn on_prompt_change(&mut self, pane_id: &str);
    /// Notifies verified-pane trackers (`trackVerifiedOpenCodePanes`).
    fn on_verified_pane(&mut self, pane_id: &str);
}

// ---------------------------------------------------------------------------
// Pure functions (directly testable & diff-tested)
// ---------------------------------------------------------------------------

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn line_ends(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The prompt texts OpenCode 2.0.32 stores for `prompt` pieces (`openCodePromptTexts`).
///
/// Returns both the full expanded form and the collapsed-paste form (deduplicated, preserving order).
#[must_use]
pub fn open_code_prompt_texts(prompt: &[PromptPiece]) -> Vec<String> {
    let mut full = String::new();
    let mut collapsed = String::new();
    for piece in prompt {
        match piece {
            PromptPiece::Typed { typed } => {
                full.push_str(typed);
                collapsed.push_str(typed);
            }
            PromptPiece::Pasted { pasted } => {
                let text = line_ends(pasted);
                full.push_str(&text);
                let content = js_trim(&text);
                let lines = content.matches('\n').count() + 1;
                if lines >= 3 || utf16_len(content) > 150 {
                    collapsed.push_str(content);
                    collapsed.push(' ');
                } else {
                    collapsed.push_str(&text);
                }
            }
        }
    }
    let mut set = IndexSet::new();
    set.insert(full);
    set.insert(collapsed);
    set.into_iter().collect()
}

/// Extracts the session ID from a prompt-change event (`permission.*` / `form.*`).
#[must_use]
pub fn prompt_event_session(event: &OpenCodeEvent) -> Option<&str> {
    if let Some(form) = event.data.get("form").and_then(Value::as_object) {
        return form.get("sessionID").and_then(Value::as_str);
    }
    event.data.get("sessionID").and_then(Value::as_str)
}

/// Returns `true` if `event_type` is one of the 5 OpenCode prompt-change event types.
#[must_use]
pub fn is_prompt_change_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "permission.asked"
            | "permission.replied"
            | "form.created"
            | "form.replied"
            | "form.cancelled"
    )
}

/// Translates an OpenCode stream event into a [`ConversationDeltaEvent`] (`deltaFromOpenCodeEvent`).
#[must_use]
pub fn delta_from_open_code_event(event: &OpenCodeEvent) -> Option<ConversationDeltaEvent> {
    match event.event_type.as_str() {
        "session.execution.started" => Some(ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        }),
        "session.execution.succeeded"
        | "session.execution.failed"
        | "session.execution.interrupted" => Some(ConversationDeltaEvent::Reset {
            kind: None,
            is_final: true,
        }),
        "session.text.delta" | "session.reasoning.delta" => {
            let delta = event.data.get("delta").and_then(Value::as_str)?;
            let msg_id = event
                .data
                .get("assistantMessageID")
                .and_then(Value::as_str)?;
            let ord_val = event.data.get("ordinal")?;
            let ordinal = parse_safe_nonneg_int(ord_val)?;
            if delta.is_empty() || msg_id.is_empty() {
                return None;
            }
            let kind = if event.event_type == "session.text.delta" {
                DeltaKind::Text
            } else {
                DeltaKind::Thinking
            };
            Some(ConversationDeltaEvent::Delta {
                kind,
                delta: delta.to_owned(),
                item_id: Some(format!("{msg_id}:{ordinal}")),
            })
        }
        "message.part.delta" => {
            let delta = event.data.get("delta").and_then(Value::as_str)?;
            if delta.is_empty() {
                return None;
            }
            let field = event.data.get("field").and_then(Value::as_str);
            let part_type = event
                .data
                .get("partType")
                .and_then(Value::as_str)
                .or_else(|| event.data.get("type").and_then(Value::as_str));
            let kind = if matches!(field, Some("reasoning" | "thinking"))
                || matches!(part_type, Some("reasoning" | "thinking"))
            {
                DeltaKind::Thinking
            } else if field.is_none() || field == Some("text") || part_type == Some("text") {
                DeltaKind::Text
            } else {
                return None;
            };
            let item_id = event
                .data
                .get("partID")
                .and_then(Value::as_str)
                .or_else(|| event.data.get("messageID").and_then(Value::as_str))
                .map(str::to_owned);
            Some(ConversationDeltaEvent::Delta {
                kind,
                delta: delta.to_owned(),
                item_id,
            })
        }
        _ => None,
    }
}

fn parse_safe_nonneg_int(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return (0..=MAX_SAFE_INTEGER).contains(&n).then_some(n);
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f.fract() == 0.0
        && f >= 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as i64);
    }
    None
}

/// Marks a [`CommandSend`] as having unattached `@skill` tokens (`skillsNotAttached`).
#[must_use]
pub fn skills_not_attached(mut sent: CommandSend, missed: &[String]) -> CommandSend {
    if missed.is_empty() {
        return sent;
    }
    let formatted = missed
        .iter()
        .map(|id| format!("@{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    sent.form = Some(CommandForm {
        match_kind: CommandFormMatch::Bare,
        interaction: CommandInteraction::Terminal,
        dialog: None,
    });
    sent.unattached = Some(missed.to_vec());
    sent.note = Some(format!(
        "OpenCode did not attach {formatted}; it was sent as plain text"
    ));
    sent
}

fn within_directory(path: &str, directory: &str) -> bool {
    if path == directory {
        return true;
    }
    if directory.ends_with('/') {
        path.starts_with(directory)
    } else {
        path.starts_with(directory) && path.as_bytes().get(directory.len()) == Some(&b'/')
    }
}

/// Converts a raw [`OpenCodeCatalog`] into [`SlashCommand`] rows (`openCodeCatalogRows` mapping).
#[must_use]
pub fn open_code_catalog_rows_from_catalog(
    catalog: &OpenCodeCatalog,
    directory: &str,
) -> Vec<SlashCommand> {
    let builtins: HashSet<String> = agent_source("opencode")
        .map(|src| src.builtins.into_iter().collect())
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(catalog.commands.len() + catalog.skills.len());
    for cmd in &catalog.commands {
        rows.push(SlashCommand {
            name: cmd.name.clone(),
            description: cmd.description.clone().unwrap_or_default(),
            source: if builtins.contains(cmd.name.as_str()) {
                CommandSource::Builtin
            } else {
                CommandSource::User
            },
            trigger: None,
            id: None,
            origin: None,
            forms: None,
            visibility: None,
            chat_palette_hidden: None,
            provenance: None,
            shadows: None,
        });
    }
    for skill in &catalog.skills {
        let origin = if skill.path.starts_with("/builtin/") {
            SkillOrigin::Bundled
        } else if within_directory(&skill.path, directory) {
            SkillOrigin::Project
        } else {
            SkillOrigin::User
        };
        rows.push(SlashCommand {
            name: skill.id.clone(),
            description: skill
                .description
                .as_deref()
                .map(js_trim)
                .unwrap_or("")
                .to_owned(),
            source: CommandSource::Skill,
            trigger: Some(CommandTrigger::At),
            id: Some(skill.path.clone()),
            origin: Some(origin),
            forms: None,
            visibility: None,
            chat_palette_hidden: None,
            provenance: None,
            shadows: None,
        });
    }
    rows
}

fn major_version(version: &str) -> u64 {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(\d+)\.").ok()).as_ref();
    re.and_then(|r| r.captures(version))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
        .unwrap_or(0)
}

fn has_at_mention(text: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:^|\s)@\S").ok()).as_ref();
    re.is_some_and(|r| r.is_match(text))
}

fn pane_agent_label(pane: &HerdrPane) -> Option<&str> {
    pane.agent
        .as_deref()
        .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.as_str()))
}

// ---------------------------------------------------------------------------
// Watch & Verified Pane state machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StreamState {
    id: u64,
    key: String,
    connected: bool,
}

#[derive(Debug, Clone)]
struct VerifiedPane {
    session_id: String,
    key: String,
    until: i64,
    generation: u64,
    pid: Option<i64>,
    started: u64,
}

#[derive(Debug, Clone)]
struct WatchEntry {
    watch_id: u64,
    pane_id: String,
    session_id: String,
    at: i64,
    send_id: Option<String>,
    texts: HashSet<String>,
    skills: HashSet<String>,
    compact: Option<CompactWatch>,
    early: Vec<OpenCodeEvent>,
    inbox_id: Option<String>,
    delivered: bool,
    verified: bool,
}

#[derive(Debug, Clone, Default)]
struct CompactWatch {
    input_id: Option<String>,
}

struct EnqueuedMessage {
    inbox_id: String,
    text: String,
    skills: HashSet<String>,
}

fn enqueued_message(data: &Map<String, Value>) -> Option<EnqueuedMessage> {
    let item = data.get("item")?.as_object()?;
    let payload = item.get("payload")?.as_object()?;
    if item.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let inbox_id = data.get("inboxID").and_then(Value::as_str)?.to_owned();
    let text = payload.get("text").and_then(Value::as_str)?.to_owned();
    let skills = payload
        .get("skills")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.as_object()?.get("id")?.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(EnqueuedMessage {
        inbox_id,
        text,
        skills,
    })
}

/// Handle returned by [`OpenCodeNativeRuntime::start_open_code_watch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WatchHandle {
    watch_id: u64,
}

/// Handle returned by [`OpenCodeNativeRuntime::hold_open_code_native`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeHold {
    hold_id: u64,
}

/// Stateful OpenCode v2 native runtime managing verified panes, event stream,
/// catalog LRU cache, and command outcome watches.
#[derive(Debug, Default)]
pub struct OpenCodeNativeRuntime {
    stream: Option<StreamState>,
    catalogs: IndexMap<String, Vec<SlashCommand>>,
    watches: Vec<WatchEntry>,
    verified_panes: IndexMap<String, VerifiedPane>,
    verification_generation: u64,
    active_holds: HashSet<u64>,
    next_hold_id: u64,
    next_watch_id: u64,
    released: bool,
}

impl OpenCodeNativeRuntime {
    /// Creates a fresh native runtime instance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current monotonic verification checkpoint (`openCodeVerificationCheckpoint`).
    #[must_use]
    pub fn verification_checkpoint(&self) -> u64 {
        self.verification_generation
    }

    /// Returns whether a shared event stream is open and the list of verified panes (`openCodeNativeState`).
    #[must_use]
    pub fn state(&self) -> OpenCodeNativeState {
        OpenCodeNativeState {
            stream: self.stream.is_some(),
            panes: self.verified_panes.keys().cloned().collect(),
        }
    }

    /// Returns the last verified foreground PID for `pane_id`, if known (`openCodePanePid`).
    #[must_use]
    pub fn pane_pid(&self, pane_id: &str) -> Option<i64> {
        self.verified_panes.get(pane_id).and_then(|v| v.pid)
    }

    /// Acquires a hold on the native runtime (`holdOpenCodeNative`).
    pub fn hold(&mut self) -> NativeHold {
        self.next_hold_id += 1;
        let id = self.next_hold_id;
        self.active_holds.insert(id);
        self.released = false;
        NativeHold { hold_id: id }
    }

    /// Releases a previously acquired hold; closes the runtime when the last hold drops.
    pub fn release_hold(&mut self, hold: NativeHold, backend: &mut dyn OpenCodeNativeBackend) {
        if !self.active_holds.remove(&hold.hold_id) {
            return;
        }
        if self.active_holds.is_empty() {
            self.close(backend);
            self.released = true;
        }
    }

    /// Closes the event stream and clears all verified panes, catalogs, and watches (`closeOpenCodeNative`).
    pub fn close(&mut self, backend: &mut dyn OpenCodeNativeBackend) {
        self.released = false;
        if let Some(st) = self.stream.take() {
            backend.close_event_stream(st.id);
        }
        self.catalogs.clear();
        self.watches.clear();
        self.verified_panes.clear();
    }

    /// Releases a pane if its verification generation is `<= checkpoint` (`releaseOpenCodePane`).
    pub fn release_pane(
        &mut self,
        pane_id: &str,
        checkpoint: u64,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        if self
            .verified_panes
            .get(pane_id)
            .is_some_and(|v| v.generation > checkpoint)
        {
            return;
        }
        if self.verified_panes.shift_remove(pane_id).is_some() {
            backend.publish_conversation_delta(
                pane_id,
                ConversationDeltaEvent::Reset {
                    kind: None,
                    is_final: false,
                },
            );
        }
        self.watches.retain(|w| w.pane_id != pane_id);
        if let Some(ref st) = self.stream
            && !self.verified_panes.values().any(|v| v.key == st.key)
        {
            let closed = self.stream.take();
            if let Some(s) = closed {
                backend.close_event_stream(s.id);
            }
            self.catalogs.clear();
        }
    }

    fn ensure_stream(
        &mut self,
        service: &OpenCodeService,
        backend: &mut dyn OpenCodeNativeBackend,
    ) -> String {
        let key = serde_json::to_string(&service.config).unwrap_or_default();
        if let Some(ref st) = self.stream
            && st.key == key
        {
            return key;
        }
        if let Some(old) = self.stream.take() {
            backend.close_event_stream(old.id);
        }
        self.catalogs.clear();
        self.verified_panes.retain(|_, v| v.key == key);
        let id = backend.open_event_stream(&service.config);
        self.stream = Some(StreamState {
            id,
            key: key.clone(),
            connected: false,
        });
        key
    }

    /// Verifies that `pane` runs OpenCode v2 (`version >= 2.x`) and hosts its exact session (`openCodePaneService`).
    pub fn pane_service(
        &mut self,
        pane: &HerdrPane,
        state_dir: Option<&str>,
        backend: &mut dyn OpenCodeNativeBackend,
    ) -> Option<BoundOpenCodeService> {
        if pane_agent_label(pane) != Some("opencode") {
            return None;
        }
        self.verification_generation += 1;
        let started = self.verification_generation;
        let pane_id = if pane.pane_id.is_empty() {
            None
        } else {
            Some(pane.pane_id.as_str())
        };
        let found = pane_id.and_then(|id| backend.pane_process_roots(id, "opencode"));
        let pid = found.as_ref().and_then(|f| f.pid).filter(|&p| p > 0);
        if found.as_ref().is_some_and(|f| f.overridden_by_other_agent) {
            return None;
        }
        let session_id = opencode_session_id(pane)?;
        let service = backend.open_code_service(state_dir);
        let held = service.as_ref().is_some_and(|svc| {
            major_version(&svc.version) >= 2
                && backend.open_code_has_session(&svc.config, &session_id)
        });
        if self.released {
            return None;
        }
        let superseded = pane_id.is_some_and(|id| {
            self.verified_panes
                .get(id)
                .is_some_and(|v| v.started > started)
        });
        if !held {
            if let Some(id) = pane_id
                && self.verified_panes.contains_key(id)
                && !superseded
            {
                self.release_pane(id, u64::MAX, backend);
            }
            return None;
        }
        let service = service?;
        let Some(id) = pane_id else {
            return Some(BoundOpenCodeService {
                service,
                session_id,
            });
        };
        if superseded {
            return Some(BoundOpenCodeService {
                service,
                session_id,
            });
        }
        let key = self.ensure_stream(&service, backend);
        let binding_changed = self.verified_panes.get(id).is_some_and(|prev| {
            prev.session_id != session_id || prev.key != key || prev.pid != pid
        });
        self.verified_panes.shift_remove(id);
        if binding_changed {
            backend.publish_conversation_delta(
                id,
                ConversationDeltaEvent::Reset {
                    kind: None,
                    is_final: false,
                },
            );
        }
        self.verification_generation += 1;
        let now = backend.now_ms();
        self.verified_panes.insert(
            id.to_owned(),
            VerifiedPane {
                session_id: session_id.clone(),
                key,
                until: now + PANE_VERIFIED_MS,
                generation: self.verification_generation,
                pid,
                started,
            },
        );
        backend.on_verified_pane(id);
        Some(BoundOpenCodeService {
            service,
            session_id,
        })
    }

    /// Reads (and caches when stream is connected) the command/skill catalog rows (`openCodeCatalogRows`).
    pub fn catalog_rows(
        &mut self,
        service: &OpenCodeService,
        directory: &str,
        backend: &mut dyn OpenCodeNativeBackend,
    ) -> Option<Vec<SlashCommand>> {
        let cfg_key = serde_json::to_string(&service.config).unwrap_or_default();
        let cache_key = format!("{cfg_key}\0{directory}");
        if let Some(cached) = self.catalogs.get(&cache_key) {
            return Some(cached.clone());
        }
        let catalog = backend.list_open_code_catalog(&service.config, directory)?;
        let rows = open_code_catalog_rows_from_catalog(&catalog, directory);
        let connected = self
            .stream
            .as_ref()
            .is_some_and(|st| st.key == cfg_key && st.connected);
        if connected {
            if self.catalogs.len() >= CATALOG_MAX {
                self.catalogs.shift_remove_index(0);
            }
            self.catalogs.insert(cache_key, rows.clone());
        }
        Some(rows)
    }

    /// Determines which `@skill` tokens in `text` should be typed through OpenCode's autocomplete (`openCodeSkillsToType`).
    #[allow(clippy::too_many_arguments)]
    pub fn skills_to_type(
        &mut self,
        pane: &HerdrPane,
        sent: Option<CommandSend>,
        text: &str,
        state_dir: Option<&str>,
        cached_commands: Option<&[SlashCommand]>,
        is_windows: bool,
        backend: &mut dyn OpenCodeNativeBackend,
    ) -> SkillsToTypeResult {
        if pane_agent_label(pane) != Some("opencode") || is_windows || !has_at_mention(text) {
            return SkillsToTypeResult {
                sent,
                skills: Vec::new(),
            };
        }
        if backend
            .pane_process_roots(&pane.pane_id, "opencode")
            .is_some_and(|r| r.overridden_by_other_agent)
        {
            return SkillsToTypeResult {
                sent,
                skills: Vec::new(),
            };
        }
        let tokens_of = |record: Option<&CommandSend>| -> Vec<String> {
            let Some(rec) = record else {
                return Vec::new();
            };
            if rec.agent != "opencode" {
                return Vec::new();
            }
            let names: Vec<&str> = rec.invocations.iter().map(|i| i.name.as_str()).collect();
            skill_tokens(text, &names)
        };
        let cold = cached_commands.is_none();
        if !cold && tokens_of(sent.as_ref()).is_empty() {
            return SkillsToTypeResult {
                sent,
                skills: Vec::new(),
            };
        }
        let cwd = pane.foreground_cwd.as_deref().or(pane.cwd.as_deref());
        let bound = self.pane_service(pane, state_dir, backend);
        if cold {
            let rows = bound.as_ref().and_then(|b| {
                let dir = cwd?;
                self.catalog_rows(&b.service, dir, backend)
            });
            let Some(rows) = rows else {
                return SkillsToTypeResult {
                    sent,
                    skills: Vec::new(),
                };
            };
            let native_skill_names: Vec<String> = rows
                .into_iter()
                .filter(|r| r.source != CommandSource::Builtin)
                .map(|mut r| {
                    if r.forms.is_none() {
                        r.forms = Some(vec![CommandForm {
                            match_kind: CommandFormMatch::Bare,
                            interaction: CommandInteraction::Unknown,
                            dialog: None,
                        }]);
                    }
                    if r.visibility.is_none() {
                        r.visibility = Some(CommandVisibility::Offered);
                    }
                    r.provenance = Some(CommandProvenance {
                        transport: CommandProvenanceTransport::Native,
                        verified: true,
                    });
                    r.name
                })
                .collect();
            let refs: Vec<&str> = native_skill_names.iter().map(String::as_str).collect();
            let tokens = skill_tokens(text, &refs);
            if tokens.is_empty() {
                return SkillsToTypeResult {
                    sent,
                    skills: Vec::new(),
                };
            }
            return SkillsToTypeResult {
                sent,
                skills: tokens,
            };
        }
        let tokens = tokens_of(sent.as_ref());
        if tokens.is_empty() {
            return SkillsToTypeResult {
                sent,
                skills: Vec::new(),
            };
        }
        if bound.is_some() {
            SkillsToTypeResult {
                sent,
                skills: tokens,
            }
        } else {
            SkillsToTypeResult {
                sent: sent.map(|s| skills_not_attached(s, &tokens)),
                skills: Vec::new(),
            }
        }
    }

    // ---- Stream callbacks ----

    /// Handles stream `onOpen` for `stream_id`.
    pub fn on_stream_open(&mut self, stream_id: u64, backend: &mut dyn OpenCodeNativeBackend) {
        let Some(ref mut st) = self.stream else {
            return;
        };
        if st.id != stream_id {
            return;
        }
        self.catalogs.clear();
        st.connected = true;
        let key = st.key.clone();
        self.wake_panes(&key, None, backend);
    }

    /// Handles stream `onClose` for `stream_id`.
    pub fn on_stream_close(&mut self, stream_id: u64, backend: &mut dyn OpenCodeNativeBackend) {
        let Some(ref mut st) = self.stream else {
            return;
        };
        if st.id != stream_id {
            return;
        }
        self.catalogs.clear();
        st.connected = false;
        let key = st.key.clone();
        let panes: Vec<String> = self
            .verified_panes
            .iter()
            .filter(|(_, v)| v.key == key)
            .map(|(id, _)| id.clone())
            .collect();
        for pane_id in panes {
            backend.publish_conversation_delta(
                &pane_id,
                ConversationDeltaEvent::Reset {
                    kind: None,
                    is_final: false,
                },
            );
        }
        self.watches.retain(|w| w.compact.is_none());
    }

    /// Handles an incoming stream event for `stream_id`.
    pub fn on_stream_event(
        &mut self,
        stream_id: u64,
        event: &OpenCodeEvent,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        self.handle_watch_event(event, backend);
        let Some(key) = self
            .stream
            .as_ref()
            .filter(|st| st.id == stream_id)
            .map(|st| st.key.clone())
        else {
            return;
        };
        if let Some(session_id) = event.data.get("sessionID").and_then(Value::as_str)
            && let Some(delta) = delta_from_open_code_event(event)
        {
            let matching: Vec<String> = self
                .verified_panes
                .iter()
                .filter(|(_, v)| v.key == key && v.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            for pane_id in matching {
                backend.publish_conversation_delta(&pane_id, delta.clone());
            }
        }
        if is_prompt_change_event(&event.event_type)
            && let Some(session_id) = prompt_event_session(event)
        {
            self.wake_panes(&key, Some(session_id), backend);
        }
    }

    fn wake_panes(
        &self,
        key: &str,
        session_id: Option<&str>,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        let matching: Vec<String> = self
            .verified_panes
            .iter()
            .filter(|(_, v)| v.key == key && session_id.is_none_or(|sid| v.session_id == sid))
            .map(|(id, _)| id.clone())
            .collect();
        for pane_id in matching {
            backend.on_prompt_change(&pane_id);
        }
    }

    // ---- Watch lifecycle ----

    /// Starts watching an OpenCode chat send or `/compact` (`startOpenCodeWatch`).
    pub fn start_watch(
        &mut self,
        pane: &HerdrPane,
        sent: Option<&CommandSend>,
        now_ms: i64,
    ) -> Option<WatchHandle> {
        let sent = sent?;
        if sent.agent != "opencode"
            || sent
                .form
                .as_ref()
                .is_some_and(|f| f.interaction == CommandInteraction::Terminal)
        {
            return None;
        }
        if pane_agent_label(pane) != Some("opencode") {
            return None;
        }
        let session_id = opencode_session_id(pane)?;
        self.watches.retain(|w| w.at + WATCH_MS > now_ms);
        if self.watches.len() >= WATCH_MAX {
            self.watches.remove(0);
        }
        let verified = self
            .verified_panes
            .get(&pane.pane_id)
            .is_some_and(|v| v.session_id == session_id && v.until > now_ms);
        self.next_watch_id += 1;
        let watch_id = self.next_watch_id;
        self.watches.push(WatchEntry {
            watch_id,
            pane_id: pane.pane_id.clone(),
            session_id,
            at: sent.at,
            send_id: None,
            texts: HashSet::new(),
            skills: HashSet::new(),
            compact: None,
            early: Vec::new(),
            inbox_id: None,
            delivered: false,
            verified,
        });
        Some(WatchHandle { watch_id })
    }

    /// Commits the final [`CommandSend`] details to an active watch (`watch.commit`).
    pub fn commit_watch(
        &mut self,
        handle: WatchHandle,
        final_send: &CommandSend,
        prompt: &[PromptPiece],
        attached: &[String],
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        let Some(pos) = self
            .watches
            .iter()
            .position(|w| w.watch_id == handle.watch_id)
        else {
            return;
        };
        if self.watches[pos].send_id.is_some() {
            return;
        }
        if final_send
            .form
            .as_ref()
            .is_some_and(|f| f.interaction == CommandInteraction::Terminal)
        {
            self.watches.remove(pos);
            return;
        }
        self.watches[pos].send_id = Some(final_send.id.clone());
        if final_send.text == "/compact" {
            self.watches[pos].compact = Some(CompactWatch::default());
        }
        self.watches[pos].texts = open_code_prompt_texts(prompt).into_iter().collect();
        self.watches[pos].skills = attached.iter().cloned().collect();
        self.flush_watch(handle.watch_id, backend);
    }

    /// Marks an unverified watch as verified (or removes it if verification failed).
    pub fn finish_watch_verification(
        &mut self,
        handle: WatchHandle,
        verified_session_id: Option<&str>,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        let Some(pos) = self
            .watches
            .iter()
            .position(|w| w.watch_id == handle.watch_id)
        else {
            return;
        };
        if verified_session_id != Some(self.watches[pos].session_id.as_str()) {
            self.watches.remove(pos);
            return;
        }
        self.watches[pos].verified = true;
        self.flush_watch(handle.watch_id, backend);
    }

    /// Cancels a watch if it has not been committed yet (`watch.cancel`).
    pub fn cancel_watch(&mut self, handle: WatchHandle) {
        if let Some(pos) = self
            .watches
            .iter()
            .position(|w| w.watch_id == handle.watch_id)
            && self.watches[pos].send_id.is_none()
        {
            self.watches.remove(pos);
        }
    }

    /// Returns the number of currently active watches (diagnostic/testing helper).
    #[must_use]
    pub fn active_watch_count(&self) -> usize {
        self.watches.len()
    }

    fn flush_watch(&mut self, watch_id: u64, backend: &mut dyn OpenCodeNativeBackend) {
        let early = {
            let Some(w) = self.watches.iter_mut().find(|w| w.watch_id == watch_id) else {
                return;
            };
            if w.send_id.is_none() || !w.verified {
                return;
            }
            std::mem::take(&mut w.early)
        };
        for event in early {
            self.step_watch(watch_id, &event, backend);
        }
    }

    fn handle_watch_event(
        &mut self,
        event: &OpenCodeEvent,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        if matches!(
            event.event_type.as_str(),
            "command.updated" | "skill.updated"
        ) {
            self.catalogs.clear();
            return;
        }
        let Some(session_id) = event.data.get("sessionID").and_then(Value::as_str) else {
            return;
        };
        let Some(created) = event.created else {
            return;
        };
        let ids: Vec<u64> = self.watches.iter().map(|w| w.watch_id).collect();
        for watch_id in ids {
            let Some(pos) = self.watches.iter().position(|w| w.watch_id == watch_id) else {
                continue;
            };
            if self.watches[pos].session_id != session_id || created <= self.watches[pos].at {
                continue;
            }
            if self.watches[pos].send_id.is_none() || !self.watches[pos].verified {
                if self.watches[pos].early.len() < EARLY_MAX {
                    self.watches[pos].early.push(event.clone());
                }
            } else {
                self.step_watch(watch_id, event, backend);
            }
        }
    }

    fn step_watch(
        &mut self,
        watch_id: u64,
        event: &OpenCodeEvent,
        backend: &mut dyn OpenCodeNativeBackend,
    ) {
        let Some(pos) = self.watches.iter().position(|w| w.watch_id == watch_id) else {
            return;
        };
        if self.watches[pos].compact.is_some() {
            if event.data.get("reason").and_then(Value::as_str) != Some("manual") {
                return;
            }
            match event.event_type.as_str() {
                "session.compaction.started" => {
                    if let Some(ref mut compact) = self.watches[pos].compact
                        && compact.input_id.is_none()
                        && let Some(input_id) = event.data.get("inputID").and_then(Value::as_str)
                    {
                        compact.input_id = Some(input_id.to_owned());
                    }
                }
                "session.compaction.failed" => {
                    let matches_input = self.watches[pos]
                        .compact
                        .as_ref()
                        .and_then(|c| c.input_id.as_deref())
                        .is_some_and(|id| {
                            event.data.get("inputID").and_then(Value::as_str) == Some(id)
                        });
                    if matches_input {
                        self.watches.remove(pos);
                    }
                }
                "session.compaction.ended" => {
                    let has_input = self.watches[pos]
                        .compact
                        .as_ref()
                        .is_some_and(|c| c.input_id.is_some());
                    if has_input {
                        let w = self.watches.remove(pos);
                        if let (Some(send_id), Some(at)) = (w.send_id, event.created) {
                            backend.note_command_evidence(
                                &w.pane_id,
                                &send_id,
                                ExternalEvidence {
                                    kind: ExternalEvidenceKind::Native,
                                    at,
                                    catalog_changed: None,
                                    named: None,
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        match event.event_type.as_str() {
            "session.inbox.enqueued" => {
                if self.watches[pos].inbox_id.is_none()
                    && let Some(msg) = enqueued_message(&event.data)
                    && self.watches[pos].texts.contains(&msg.text)
                    && msg.skills == self.watches[pos].skills
                {
                    self.watches[pos].inbox_id = Some(msg.inbox_id);
                }
            }
            "session.inbox.delivered" => {
                if let Some(ref inbox_id) = self.watches[pos].inbox_id
                    && event.data.get("inboxID").and_then(Value::as_str) == Some(inbox_id.as_str())
                {
                    self.watches[pos].delivered = true;
                }
            }
            "session.execution.succeeded" if self.watches[pos].delivered => {
                let w = self.watches.remove(pos);
                if let (Some(send_id), Some(at)) = (w.send_id, event.created) {
                    backend.note_command_evidence(
                        &w.pane_id,
                        &send_id,
                        ExternalEvidence {
                            kind: ExternalEvidenceKind::Native,
                            at,
                            catalog_changed: None,
                            named: None,
                        },
                    );
                }
            }
            "session.execution.failed" | "session.execution.interrupted"
                if self.watches[pos].delivered =>
            {
                self.watches.remove(pos);
            }
            _ => {}
        }
    }
}
