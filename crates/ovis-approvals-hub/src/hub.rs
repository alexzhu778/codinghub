//! Port of `server/approvals/hub.ts`.
//!
//! Central approval hub: launch key management, sealed single-request and persistent
//! delta-stream connection state machine, held approval lifecycle, screen dialog binding
//! (`shown`, `holds`, `only_open`, `shows_only`, `answer`, `answer_question`), and
//! restart recovery (`resume`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use indexmap::{IndexMap, IndexSet};
use js_blank::{is_js_whitespace, js_trim};
use ovis_agent_rules::entries::{project_safe_command, EntryName};
use ovis_approvals_ext::extension::ContextUsageResult;
pub use ovis_approvals_ext::types::{
    ApprovalDecision, ConversationDeltaEvent, DeltaKind, HookCommand, PaneContext,
};
use ovis_config_readers::settings_file;
use ovis_launch_process_utils::process_owner::{
    read_process_birth, BirthReading, ProcessOwnerHost,
};
use ovis_store_primitives::{read_state_document, write_state_document, StateDocument};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::ApprovalHubError;
use crate::relay::{
    fill_random_bytes, format_answer_line, hex_encode, is_nonce_str, key_digest, line_object,
    pid_value, unseal, RelaySide, LINE_MAX,
};

/// The most of an event the hub reads, in UTF-8 bytes.
pub const EVENT_MAX: usize = 256 * 1024;
/// A read of the screen just before the agent draws its dialog must not release the hook it sent with it.
pub const GRACE_MS: i64 = 3_000;
/// Claude Code's own default for a command hook: past it the agent has stopped waiting on the request.
pub const HELD_MS: u64 = 600_000;
/// Under the shortest limit on a socket's path (104 bytes on macOS), with room for its terminating byte.
pub const SOCKET_PATH_MAX: usize = 100;
/// Maximum active launches remembered in the hub.
pub const LAUNCHES_MAX: usize = 256;
/// The most concurrent persistent delta stream sockets kept for a single launch.
pub const STREAMS_PER_LAUNCH_MAX: usize = 4;
/// The most concurrent unauthenticated connections awaiting their first newline.
pub const INITIAL_SOCKETS_MAX: usize = 64;
/// Unauthenticated connections that send no complete line within this window are closed.
pub const INITIAL_TIMEOUT_MS: u64 = 5_000;
/// Bounded per-stream-socket nonce history to block non-consecutive replays (A, B, A).
pub const STREAM_NONCES_MAX: usize = 4_096;
/// The most of a card's body the bridge and the card show (in UTF-16 code units).
pub const CARD_BODY_MAX: usize = 12_000;

pub const SOCKET_NAME: &str = "hub.sock";
pub const KEY_SUFFIX: &str = ".key";
pub const LAUNCH_LIST: &str = "launches.json";

// ===========================================================================
// Public data types
// ===========================================================================

/// One approval an agent asks, as a card shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub command: String,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<HeldQuestion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Map<String, Value>>,
}

impl ApprovalRequest {
    #[must_use]
    pub fn simple(command: impl Into<String>, description: Option<String>) -> Self {
        Self {
            command: command.into(),
            description,
            subject: None,
            dialog: None,
            question: None,
            input: None,
        }
    }
}

/// One question a held request asks, of one pick: its words, and its options' labels in their order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldQuestion {
    pub text: String,
    pub options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiple: Option<bool>,
}

/// What a question's card answered, keyed by the question's words, with the input its request was sent with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub input: Map<String, Value>,
    pub answers: IndexMap<String, String>,
}

/// What a read of the screen found of the agent's approval dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDialog {
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

impl ApprovalDialog {
    #[must_use]
    pub fn new(command: Option<String>) -> Self {
        Self {
            command,
            kind: None,
        }
    }

    #[must_use]
    pub fn with_kind(command: Option<String>, kind: impl Into<String>) -> Self {
        Self {
            command,
            kind: Some(kind.into()),
        }
    }
}

/// A turn the agent told began or ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "turn", rename_all = "lowercase")]
pub enum TurnEvent {
    Began {
        prompt: Option<String>,
    },
    Ended {
        prompt: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        failed: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transcript: Option<String>,
    },
}

/// A command the agent's hook told it ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEvent {
    pub name: String,
    pub builtin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

/// A permission mode an agent's hook told, with the session it told it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldMode {
    pub mode: String,
    pub session: String,
}

/// What an agent's hook says of the session it runs: that session, or that it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SessionEvent {
    Session { session: String },
    Ended { ended: Option<String> },
}

/// The session the agent started in a pane last told it runs, and the process that ran the hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToldSession {
    pub session: String,
    pub pid: u64,
    pub birth: Option<String>,
}

/// Public snapshot of a held approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldApproval {
    pub id: String,
    pub kind: String,
    pub command: String,
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<HeldQuestion>,
}

/// Who asks a held request: the agent kind its card names, and which card option is a decision.
pub trait ApprovalSource: Send + Sync {
    fn kind(&self) -> &str;
    fn decision(&self, label: &str) -> Option<ApprovalDecision>;
}

/// Function-backed [`ApprovalSource`] implementation (handy for direct `hold()` callers such as Codex).
#[derive(Clone)]
pub struct SimpleApprovalSource {
    kind: String,
    decision_fn: fn(&str) -> Option<ApprovalDecision>,
}

impl SimpleApprovalSource {
    #[must_use]
    pub fn new(kind: impl Into<String>, decision_fn: fn(&str) -> Option<ApprovalDecision>) -> Self {
        Self {
            kind: kind.into(),
            decision_fn,
        }
    }
}

impl ApprovalSource for SimpleApprovalSource {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        (self.decision_fn)(label)
    }
}

/// What an agent's adapter fills in.
pub trait ApprovalAdapter: Send + Sync {
    fn kind(&self) -> &str;

    fn told_only(&self) -> bool {
        false
    }

    fn chat_wait_ms(&self) -> Option<u64> {
        None
    }

    fn supports(&self, version: &str) -> bool;

    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
        cwd: Option<&Path>,
    ) -> Result<Option<Vec<String>>, ApprovalHubError>;

    fn to_card(&self, event: &Value) -> Option<ApprovalRequest>;

    fn turn(&self, _event: &Value) -> Option<TurnEvent> {
        None
    }

    fn mode(&self, _event: &Value) -> Option<ToldMode> {
        None
    }

    fn refuse_prompt(&self, _reason: &str) -> Option<String> {
        None
    }

    fn command(&self, _event: &Value) -> Option<CommandEvent> {
        None
    }

    fn session(&self, _event: &Value) -> Option<SessionEvent> {
        None
    }

    fn context(&self, _event: &Value) -> Option<ContextUsageResult> {
        None
    }

    fn delta(&self, _event: &Value) -> Option<ConversationDeltaEvent> {
        None
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision>;

    fn to_answer(
        &self,
        decision: Option<ApprovalDecision>,
        answered: Option<&QuestionAnswer>,
    ) -> String;
}

impl<T: ApprovalAdapter + ?Sized> ApprovalSource for T {
    fn kind(&self) -> &str {
        ApprovalAdapter::kind(self)
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        ApprovalAdapter::decision(self, label)
    }
}

// ===========================================================================
// Pure helper functions (`showable`, `shows`, `heldBody`, `hubAddress`, `relayCommand`)
// ===========================================================================

/// Collapses JS whitespace runs to a single ASCII space and trims ends (`spaced` in `hub.ts`).
#[must_use]
pub fn spaced(text: &str) -> String {
    let trimmed = js_trim(text);
    let mut out = String::with_capacity(trimmed.len());
    let mut in_space = false;
    for ch in trimmed.chars() {
        if is_js_whitespace(ch) {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

/// Whether a dialog whose panel shows `screen` as its command shows `command` whole (`shows` in `hub.ts`).
///
/// Runs of JS whitespace count as one; a line break on the screen is where the pane wrapped,
/// which takes the space it broke at, or breaks a word.
#[must_use]
pub fn shows(screen: &str, command: &str) -> bool {
    let lines: Vec<String> = screen
        .split('\n')
        .map(spaced)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let target = spaced(command);
    let target_bytes = target.as_bytes();

    let mut positions = HashSet::new();
    positions.insert(0usize);

    for (idx, line) in lines.iter().enumerate() {
        let mut next = HashSet::new();
        let lb = line.as_bytes();
        for pos in positions {
            if idx == 0 {
                if target_bytes.get(pos..pos + lb.len()) == Some(lb) {
                    next.insert(pos + lb.len());
                }
            } else {
                // Without optional space between wrapped lines
                if target_bytes.get(pos..pos + lb.len()) == Some(lb) {
                    next.insert(pos + lb.len());
                }
                // With optional single ASCII space between wrapped lines
                if target_bytes.get(pos) == Some(&b' ')
                    && target_bytes.get(pos + 1..pos + 1 + lb.len()) == Some(lb)
                {
                    next.insert(pos + 1 + lb.len());
                }
            }
        }
        if next.is_empty() {
            return false;
        }
        positions = next;
    }

    positions.contains(&target_bytes.len())
}

fn forbidden_unicode_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").ok())
        .as_ref()
}

/// Whether the card can show `text` as it is (`showable` in `hub.ts`).
///
/// Rejects:
/// - Any Unicode control (`Cc`), format (`Cf`), line separator (`Zl`), or paragraph separator (`Zp`)
///   character except `\n` and `\t` (Rust `&str` already excludes lone surrogates `Cs`).
/// - Three or more consecutive blank lines (`(?:^|\n)(?:[^\S\n]*\n){3}`).
/// - A run of 40 or more consecutive non-`\n` JS whitespace characters (`/[^\S\n]{40,}/`).
#[must_use]
pub fn showable(text: &str) -> bool {
    if let Some(re) = forbidden_unicode_re() {
        for m in re.find_iter(text) {
            let s = m.as_str();
            if s != "\n" && s != "\t" {
                return false;
            }
        }
    }

    // Check for 40+ consecutive non-\n JS whitespace characters
    let mut horiz_ws = 0usize;
    for ch in text.chars() {
        if ch != '\n' && is_js_whitespace(ch) {
            horiz_ws += 1;
            if horiz_ws >= 40 {
                return false;
            }
        } else {
            horiz_ws = 0;
        }
    }

    // Check for (?:^|\n)(?:[^\S\n]*\n){3}
    let mut consecutive_blank_lines = 0usize;
    let mut line_has_non_ws = false;
    for ch in text.chars() {
        if ch == '\n' {
            if !line_has_non_ws {
                consecutive_blank_lines += 1;
                if consecutive_blank_lines >= 3 {
                    return false;
                }
            } else {
                consecutive_blank_lines = 0;
            }
            line_has_non_ws = false;
        } else if !is_js_whitespace(ch) {
            line_has_non_ws = true;
            consecutive_blank_lines = 0;
        }
    }

    true
}

/// Formats a held request's body in the order the agent's dialog draws them (`heldBody` in `hub.ts`).
#[must_use]
pub fn held_body(command: &str, description: Option<&str>) -> String {
    match description {
        None => command.to_owned(),
        Some(desc) => format!("{desc}\n{command}"),
    }
}

/// Convenience wrapper for [`held_body`] taking an [`ApprovalRequest`].
#[must_use]
pub fn held_request_body(held: &ApprovalRequest) -> String {
    held_body(&held.command, held.description.as_deref())
}

/// Convenience wrapper for [`held_body`] taking a [`HeldApproval`].
#[must_use]
pub fn held_approval_body(held: &HeldApproval) -> String {
    held_body(&held.command, held.description.as_deref())
}

/// Computes the hub listen address (`hubAddress` in `hub.ts`).
#[must_use]
pub fn hub_address(dir: &Path, platform: &str) -> String {
    if platform == "win32" {
        let mut bytes = [0u8; 16];
        let _ = fill_random_bytes(&mut bytes);
        format!("\\\\.\\pipe\\ovis-approvals-{}", hex_encode(&bytes))
    } else {
        dir.join(SOCKET_NAME).to_string_lossy().into_owned()
    }
}

/// Returns the project-safe relay command (`relayCommand` in `hub.ts`).
#[must_use]
pub fn relay_command(exec_path: &str, root: &str, compiled: bool) -> Vec<String> {
    project_safe_command(EntryName::ApprovalHook, exec_path, root, compiled)
}

/// Computes the 16-hex-char public card id of a pending entry (`idOf` in `hub.ts`).
#[must_use]
pub fn pending_id(nonce: &str, command: &str, description: Option<&str>) -> String {
    let payload = serde_json::json!([nonce, command, description]).to_string();
    let digest = Sha256::digest(payload.as_bytes());
    hex_encode(&digest[..8])
}

// ===========================================================================
// Injectable runtime abstractions (clock, RNG, callbacks, process owner)
// ===========================================================================

/// Injectable clock for deterministic `GRACE_MS` and timestamp behavior.
pub trait HubClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Real wall-clock implementation of [`HubClock`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl HubClock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Deterministic manually-controlled clock for tests.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now: Arc<Mutex<i64>>,
}

impl ManualClock {
    #[must_use]
    pub fn new(initial_ms: i64) -> Self {
        Self {
            now: Arc::new(Mutex::new(initial_ms)),
        }
    }

    pub fn set(&self, ms: i64) {
        if let Ok(mut guard) = self.now.lock() {
            *guard = ms;
        }
    }

    pub fn advance(&self, delta_ms: i64) {
        if let Ok(mut guard) = self.now.lock() {
            *guard = guard.saturating_add(delta_ms);
        }
    }
}

impl HubClock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now.lock().map(|g| *g).unwrap_or(0)
    }
}

/// Injectable randomness source for deterministic keys and nonces in tests.
pub trait HubRandom: Send + Sync {
    fn fill_bytes(&self, buf: &mut [u8]) -> Result<(), ApprovalHubError>;
}

/// OS entropy implementation of [`HubRandom`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OsRandom;

impl HubRandom for OsRandom {
    fn fill_bytes(&self, buf: &mut [u8]) -> Result<(), ApprovalHubError> {
        fill_random_bytes(buf)
    }
}

/// Event callbacks emitted by [`ApprovalHub`].
pub trait HubCallbacks: Send + Sync {
    fn on_held(&self, _pane_id: &str) {}
    fn on_settled(&self, _pane_id: &str) {}
    fn on_turn(&self, _pane_id: &str, _kind: &str, _turn: &TurnEvent) {}
    fn on_command(&self, _pane_id: &str, _kind: &str, _command: &CommandEvent) {}
    fn on_context(&self, _pane_id: &str, _context: Option<&PaneContext>) {}
    fn on_delta(&self, _pane_id: &str, _kind: &str, _delta: &ConversationDeltaEvent) {}
    fn chat_connected(&self, _pane_id: &str) -> bool {
        false
    }
    fn wanted(&self, _kind: &str) -> bool {
        true
    }
}

/// No-op default [`HubCallbacks`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCallbacks;

impl HubCallbacks for NoopCallbacks {}

/// Construction options for [`ApprovalHub`].
pub struct HubOptions {
    pub clock: Arc<dyn HubClock>,
    pub random: Arc<dyn HubRandom>,
    pub callbacks: Arc<dyn HubCallbacks>,
    pub process_owner: Option<Arc<dyn ProcessOwnerHost>>,
    pub held_ms: Option<u64>,
    pub platform: String,
    pub relay: Option<Vec<String>>,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            random: Arc::new(OsRandom),
            callbacks: Arc::new(NoopCallbacks),
            process_owner: None,
            held_ms: None,
            platform: default_platform().to_owned(),
            relay: None,
        }
    }
}

#[must_use]
pub fn default_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

// ===========================================================================
// Socket state machine actions (deterministic, zero real network required)
// ===========================================================================

/// Opaque connection identifier for the hub's connection state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SocketId(pub u64);

/// Side-effect emitted by [`ApprovalHub`] for the transport layer to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketAction {
    /// Write `payload` (sealed JSON line) to `socket_id` and close the connection.
    WriteAndClose {
        socket_id: SocketId,
        payload: String,
    },
    /// Immediately destroy `socket_id` without writing anything.
    Destroy { socket_id: SocketId },
    /// Schedule a timeout for a held approval request.
    StartPendingTimer {
        pane_id: String,
        id: String,
        timeout_ms: u64,
    },
}

/// Handle returned by [`ApprovalHub::hold`] so callers can release a pinned request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldHandle {
    pub pane_id: String,
    pub id: String,
    token: u64,
}

// ===========================================================================
// Internal hub state structures
// ===========================================================================

struct Launch {
    key: String,
    pane_id: String,
    adapter_kind: String,
    pinned: Option<String>,
    files: Vec<String>,
    streams: IndexSet<SocketId>,
    active_stream: Option<SocketId>,
    stream_active: bool,
    streamed: bool,
    delta_retired: bool,
}

struct ContextLaunch {
    launch_digest: String,
    adapter_kind: String,
    seen: bool,
    sample: Option<Option<PaneContext>>,
}

struct SessionEntry {
    session: String,
    pid: u64,
    birth: Option<String>,
    launch_digest: String,
    adapter_kind: String,
}

enum SettlementTarget {
    Socket {
        socket_id: SocketId,
        launch_key: String,
        nonce: String,
        adapter_kind: String,
    },
    Direct {
        callback: Box<dyn FnOnce(Option<ApprovalDecision>) + Send>,
        released: bool,
    },
}

struct Pending {
    token: u64,
    request: ApprovalRequest,
    nonce: String,
    source: Arc<dyn ApprovalSource>,
    at: i64,
    pinned: bool,
    target: Option<SettlementTarget>,
}

impl Pending {
    fn id(&self) -> String {
        pending_id(
            &self.nonce,
            &self.request.command,
            self.request.description.as_deref(),
        )
    }

    fn subject(&self) -> &str {
        self.request
            .subject
            .as_deref()
            .unwrap_or(&self.request.command)
    }

    fn public_view(&self) -> HeldApproval {
        HeldApproval {
            id: self.id(),
            kind: self.source.kind().to_owned(),
            command: self.request.command.clone(),
            description: self.request.description.clone(),
            question: self.request.question.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketMode {
    Initial,
    Single,
    Stream,
}

struct SocketState {
    buffer: Vec<u8>,
    mode: SocketMode,
    stream_digest: Option<String>,
    seen_nonces: IndexSet<String>,
    destroyed: bool,
    pending_token: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedLaunch {
    digest: String,
    pane: String,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<Vec<String>>,
    #[serde(rename = "deltaRetired", skip_serializing_if = "Option::is_none")]
    delta_retired: Option<bool>,
}

// ===========================================================================
// ApprovalHub
// ===========================================================================

/// Central approval hub matching `server/approvals/hub.ts`.
pub struct ApprovalHub {
    dir: PathBuf,
    adapters: IndexMap<String, Arc<dyn ApprovalAdapter>>,
    options: HubOptions,
    address: String,
    listening: bool,
    stopped: bool,
    launches: IndexMap<String, Launch>,
    pending: HashMap<String, Vec<Pending>>,
    modes: HashMap<String, ToldMode>,
    sessions: HashMap<String, SessionEntry>,
    contexts: HashMap<String, ContextLaunch>,
    initial_sockets: IndexSet<SocketId>,
    sockets: HashMap<SocketId, SocketState>,
    next_socket_id: u64,
    next_token: u64,
    unflushed_actions: Vec<SocketAction>,
}

impl ApprovalHub {
    /// Creates a new [`ApprovalHub`] with the given state directory, adapters, and options.
    #[must_use]
    pub fn new(
        dir: impl Into<PathBuf>,
        adapters: Vec<Arc<dyn ApprovalAdapter>>,
        options: HubOptions,
    ) -> Self {
        let dir = dir.into();
        let mut map = IndexMap::with_capacity(adapters.len());
        for adapter in adapters {
            map.insert(adapter.kind().to_owned(), adapter);
        }
        let address = hub_address(&dir, &options.platform);
        Self {
            dir,
            adapters: map,
            options,
            address,
            listening: false,
            stopped: false,
            launches: IndexMap::new(),
            pending: HashMap::new(),
            modes: HashMap::new(),
            sessions: HashMap::new(),
            contexts: HashMap::new(),
            initial_sockets: IndexSet::new(),
            sockets: HashMap::new(),
            next_socket_id: 1,
            next_token: 1,
            unflushed_actions: Vec::new(),
        }
    }

    /// Drains any socket actions buffered by `answer` / `answer_question` (when called through
    /// adapters such as `ovis-prompt-answer` that only inspect the boolean outcome).
    pub fn take_unflushed_actions(&mut self) -> Vec<SocketAction> {
        std::mem::take(&mut self.unflushed_actions)
    }

    /// Returns the hub's socket or named-pipe address.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Returns the hub's state directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns `true` if the hub is currently listening.
    #[must_use]
    pub fn is_listening(&self) -> bool {
        self.listening
    }

    /// Returns `true` if `stop()` has been called.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    fn now(&self) -> i64 {
        self.options.clock.now_ms()
    }

    /// Pins the permission mode that `pane_id`'s launches must report on prompt submit.
    pub fn pin_mode(&mut self, pane_id: &str, mode: &str) {
        let mut changed = false;
        for launch in self.launches.values_mut() {
            if launch.pane_id == pane_id && launch.pinned.as_deref() != Some(mode) {
                launch.pinned = Some(mode.to_owned());
                changed = true;
            }
        }
        if changed {
            self.save_launches();
        }
    }

    /// The permission mode last told by the agent started in `pane_id`.
    #[must_use]
    pub fn told_mode(&self, pane_id: &str) -> Option<ToldMode> {
        self.modes.get(pane_id).cloned()
    }

    /// The session last told by the agent started in `pane_id`, optionally filtered by `kind`.
    #[must_use]
    pub fn told_session(&self, pane_id: &str, kind: Option<&str>) -> Option<ToldSession> {
        let told = self.sessions.get(pane_id)?;
        if let Some(expected) = kind {
            if told.adapter_kind != expected {
                return None;
            }
        }
        Some(ToldSession {
            session: told.session.clone(),
            pid: told.pid,
            birth: told.birth.clone(),
        })
    }

    fn tell_session(
        &mut self,
        launch_digest: &str,
        pane_id: &str,
        adapter_kind: &str,
        told: SessionEvent,
        pid: Option<u64>,
    ) {
        match told {
            SessionEvent::Ended { ended } => {
                let matches = self
                    .sessions
                    .get(pane_id)
                    .is_some_and(|before| ended.as_deref() == Some(before.session.as_str()));
                if matches {
                    self.sessions.remove(pane_id);
                }
            }
            SessionEvent::Session { session } => {
                let Some(pid) = pid else {
                    return;
                };
                if let Some(before) = self.sessions.get(pane_id) {
                    if before.launch_digest == launch_digest
                        && before.pid == pid
                        && before.session == session
                    {
                        return;
                    }
                }
                let birth = match self.sessions.get(pane_id) {
                    Some(before) if before.pid == pid => before.birth.clone(),
                    _ if self.options.platform == "linux" => {
                        if let Some(host) = &self.options.process_owner {
                            match read_process_birth(pid, host.as_ref()) {
                                BirthReading::Identified { birth } => Some(birth.value),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                self.sessions.insert(
                    pane_id.to_owned(),
                    SessionEntry {
                        session,
                        pid,
                        birth,
                        launch_digest: launch_digest.to_owned(),
                        adapter_kind: adapter_kind.to_owned(),
                    },
                );
            }
        }
    }

    /// Returns the last context usage sample for `pane_id` if it matches `kind`.
    ///
    /// - `None`: no report yet (TS `undefined`)
    /// - `Some(None)`: running extension reported unknown context (TS `null`)
    /// - `Some(Some(ctx))`: measured context
    #[must_use]
    pub fn context_of(&self, pane_id: &str, kind: Option<&str>) -> Option<Option<PaneContext>> {
        let report = self.contexts.get(pane_id)?;
        let expected = kind?;
        if report.adapter_kind == expected {
            report.sample.clone()
        } else {
            None
        }
    }

    /// Observes which agent kind is currently in the foreground of `pane_id`.
    pub fn observe_context_agent(
        &mut self,
        pane_id: &str,
        kind: Option<&str>,
    ) -> Vec<SocketAction> {
        let Some(ctx) = self.contexts.get_mut(pane_id) else {
            return Vec::new();
        };
        if kind == Some(ctx.adapter_kind.as_str()) {
            ctx.seen = true;
            Vec::new()
        } else if ctx.seen || kind.is_some() {
            self.drop_context(pane_id)
        } else {
            Vec::new()
        }
    }

    fn drop_context(&mut self, pane_id: &str) -> Vec<SocketAction> {
        let Some(context) = self.contexts.remove(pane_id) else {
            return Vec::new();
        };
        let actions = self.retire_delta(&context.launch_digest);
        if context.sample.is_some() {
            self.options.callbacks.on_context(pane_id, None);
        }
        actions
    }

    fn retire_delta(&mut self, digest: &str) -> Vec<SocketAction> {
        let Some(launch) = self.launches.get_mut(digest) else {
            return Vec::new();
        };
        let changed = !launch.delta_retired;
        launch.delta_retired = true;
        let actions = self.close_streams(digest, true);
        if changed && self.launches.contains_key(digest) {
            self.save_launches();
        }
        actions
    }

    fn track_stream(&mut self, digest: &str, socket_id: SocketId) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        if let Some(launch) = self.launches.get_mut(digest) {
            launch.streams.insert(socket_id);
            while launch.streams.len() > STREAMS_PER_LAUNCH_MAX {
                if let Some(oldest) = launch.streams.shift_remove_index(0) {
                    if let Some(state) = self.sockets.get_mut(&oldest) {
                        state.destroyed = true;
                    }
                    actions.push(SocketAction::Destroy { socket_id: oldest });
                }
            }
        }
        actions
    }

    fn close_streams(&mut self, digest: &str, reset: bool) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        let Some(launch) = self.launches.get_mut(digest) else {
            return actions;
        };
        let had_stream = launch.stream_active || launch.streamed;
        launch.stream_active = false;
        launch.streamed = false;
        launch.active_stream = None;
        let sockets: Vec<SocketId> = launch.streams.drain(..).collect();
        let pane_id = launch.pane_id.clone();
        let kind = launch.adapter_kind.clone();
        for sid in sockets {
            if let Some(state) = self.sockets.get_mut(&sid) {
                state.destroyed = true;
            }
            actions.push(SocketAction::Destroy { socket_id: sid });
        }
        if reset && had_stream {
            self.options.callbacks.on_delta(
                &pane_id,
                &kind,
                &ConversationDeltaEvent::Reset {
                    reset: true,
                    kind: None,
                    is_final: None,
                },
            );
        }
        actions
    }

    fn emit_delta(&mut self, digest: &str, delta: ConversationDeltaEvent, socket_id: SocketId) {
        let Some(launch) = self.launches.get_mut(digest) else {
            return;
        };
        match &delta {
            ConversationDeltaEvent::Reset { kind, is_final, .. } => {
                if kind.is_none() {
                    launch.stream_active = false;
                    launch.streamed = *is_final == Some(true);
                    launch.active_stream = None;
                }
            }
            ConversationDeltaEvent::Delta { .. } => {
                launch.stream_active = true;
                launch.streamed = true;
                launch.active_stream = Some(socket_id);
            }
        }
        let pane_id = launch.pane_id.clone();
        let kind = launch.adapter_kind.clone();
        self.options.callbacks.on_delta(&pane_id, &kind, &delta);
    }

    /// Whether an agent of this kind asks its approvals through the hub.
    #[must_use]
    pub fn handles(&self, kind: &str) -> bool {
        self.adapters.contains_key(kind)
    }

    /// Whether the hook of an agent of this kind started now can answer an approval.
    #[must_use]
    pub fn answers(&self, kind: &str) -> bool {
        let Some(adapter) = self.adapters.get(kind) else {
            return false;
        };
        !adapter.told_only() && self.options.callbacks.wanted(kind)
    }

    /// Maps a card option label to a decision for the held request `id` on `pane_id`.
    #[must_use]
    pub fn decision(&self, pane_id: &str, id: &str, label: &str) -> Option<ApprovalDecision> {
        let entry = self.pending.get(pane_id)?.iter().find(|e| e.id() == id)?;
        if entry.request.question.is_some() {
            return None;
        }
        entry.source.decision(label)
    }

    /// Prepares the private hub folder (0700, owned by current account, not a symlink) and
    /// removes stale files from earlier runs.
    /// Prepares the private directory, prunes stale files, and marks the hub listening
    /// so external async UDS listeners can bind `hub.sock` without `launch_args` later unlinking it.
    pub fn ensure_listening(&mut self) -> Result<(), ApprovalHubError> {
        self.listen()
    }

    fn listen(&mut self) -> Result<(), ApprovalHubError> {
        if self.listening {
            return Ok(());
        }
        ensure_private_dir(&self.dir)?;

        let mut kept: HashSet<String> = HashSet::new();
        kept.insert(LAUNCH_LIST.to_owned());
        for (digest, launch) in &self.launches {
            kept.insert(format!("{digest}{KEY_SUFFIX}"));
            for file in &launch.files {
                kept.insert(file.clone());
            }
        }

        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if kept.contains(&name) {
                    continue;
                }
                let is_stale = name == SOCKET_NAME
                    || name.ends_with(".js")
                    || name.ends_with(".json")
                    || name.ends_with(".key")
                    || name.ends_with(".plugin");
                if is_stale {
                    let path = self.dir.join(&name);
                    let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir_all(&path));
                }
            }
        }

        self.listening = true;
        Ok(())
    }

    /// Adds the hub's hook arguments to an agent launch (`launchArgs` in `hub.ts`).
    pub fn launch_args(
        &mut self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        cwd: Option<&Path>,
    ) -> Option<Vec<String>> {
        self.forget(pane_id);
        let unchanged = args.map(|a| a.to_vec());
        let Some(adapter) = self.adapters.get(kind).cloned() else {
            return unchanged;
        };
        if self.stopped || !self.options.callbacks.wanted(kind) {
            return unchanged;
        }
        let Some(version) = version else {
            return unchanged;
        };
        if !adapter.supports(version) {
            return unchanged;
        }
        if self.options.platform != "win32" && self.address.len() > SOCKET_PATH_MAX {
            return unchanged;
        }
        if self.listen().is_err() {
            return unchanged;
        }

        let mut key_bytes = [0u8; 32];
        if self.options.random.fill_bytes(&mut key_bytes).is_err() {
            return unchanged;
        }
        let key = URL_SAFE_NO_PAD.encode(key_bytes);
        let digest = key_digest(&key);

        let relay_cmd = self
            .options
            .relay
            .clone()
            .unwrap_or_else(|| relay_command("ovis-server", "", true));
        let Some((command, relay_rest)) = relay_cmd.split_first() else {
            return unchanged;
        };

        let key_file = match settings_file(&key, &self.dir, KEY_SUFFIX) {
            Ok(p) => p,
            Err(_) => {
                self.drop_key(&digest);
                return unchanged;
            }
        };

        let mut hook_args = relay_rest.to_vec();
        hook_args.push("--socket".to_owned());
        hook_args.push(self.address.clone());
        hook_args.push("--launch-file".to_owned());
        hook_args.push(key_file.to_string_lossy().into_owned());
        let hook = HookCommand {
            command: command.clone(),
            args: hook_args,
        };

        let hooked = match adapter.launch_args(args, &hook, &self.dir, cwd) {
            Ok(Some(h)) => h,
            Ok(None) | Err(_) => {
                self.drop_key(&digest);
                return unchanged;
            }
        };

        let resolved_dir = resolve_dir(&self.dir);
        let files: Vec<String> = hooked
            .iter()
            .filter_map(|arg| {
                let p = Path::new(arg);
                if p.is_absolute() && p.parent() == Some(resolved_dir.as_path()) {
                    p.file_name().map(|n| n.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();

        let adapter_kind = adapter.kind().to_owned();
        let tracks_context =
            adapter.context(&Value::Null).is_some() || adapter.delta(&Value::Null).is_some();
        // Also check whether the adapter supports context/delta by convention:
        // in TS, `adapter.context !== undefined || adapter.delta !== undefined`.
        // We track context for any adapter that is not `told_only` (or specifically supports context/delta).
        let _ = tracks_context;

        let launch = Launch {
            key,
            pane_id: pane_id.to_owned(),
            adapter_kind: adapter_kind.clone(),
            pinned: None,
            files,
            streams: IndexSet::new(),
            active_stream: None,
            stream_active: false,
            streamed: false,
            delta_retired: false,
        };
        self.launches.insert(digest.clone(), launch);
        self.contexts.insert(
            pane_id.to_owned(),
            ContextLaunch {
                launch_digest: digest,
                adapter_kind,
                seen: false,
                sample: None,
            },
        );
        if self.launches.len() > LAUNCHES_MAX {
            if let Some((oldest_digest, _)) = self.launches.get_index(0) {
                let oldest = oldest_digest.clone();
                self.drop_launch(&oldest, false);
            }
        }
        self.save_launches();
        Some(hooked)
    }

    /// Takes up launches from an earlier run (`resume` in `hub.ts`).
    pub fn resume(&mut self) {
        if self.stopped || self.listening || self.options.platform == "win32" {
            return;
        }
        let doc = match read_state_document(&self.dir.join(LAUNCH_LIST)) {
            Ok(StateDocument::Json { value: val }) => val,
            _ => return,
        };
        let Some(entries) = doc.as_array() else {
            return;
        };
        let start = entries.len().saturating_sub(LAUNCHES_MAX);
        for entry in &entries[start..] {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(digest) = obj.get("digest").and_then(Value::as_str) else {
                continue;
            };
            if !is_sha256_hex(digest) {
                continue;
            }
            let Some(pane) = obj.get("pane").and_then(Value::as_str) else {
                continue;
            };
            if pane.is_empty() {
                continue;
            }
            let Some(kind) = obj.get("kind").and_then(Value::as_str) else {
                continue;
            };
            if !self.adapters.contains_key(kind) {
                continue;
            }
            let key_path = self.dir.join(format!("{digest}{KEY_SUFFIX}"));
            let Ok(key) = fs::read_to_string(&key_path) else {
                continue;
            };
            if key_digest(&key) != digest {
                continue;
            }
            let files: Vec<String> = obj
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|file| {
                            !file.is_empty()
                                && Path::new(file).file_name().and_then(|n| n.to_str())
                                    == Some(*file)
                                && *file != LAUNCH_LIST
                                && !file.ends_with(KEY_SUFFIX)
                        })
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let pinned = obj.get("pinned").and_then(Value::as_str).map(str::to_owned);
            let retired = obj.get("deltaRetired").and_then(Value::as_bool) == Some(true);

            self.launches.insert(
                digest.to_owned(),
                Launch {
                    key,
                    pane_id: pane.to_owned(),
                    adapter_kind: kind.to_owned(),
                    pinned,
                    files,
                    streams: IndexSet::new(),
                    active_stream: None,
                    stream_active: false,
                    streamed: false,
                    delta_retired: retired,
                },
            );
            if !retired {
                self.contexts.insert(
                    pane.to_owned(),
                    ContextLaunch {
                        launch_digest: digest.to_owned(),
                        adapter_kind: kind.to_owned(),
                        seen: false,
                        sample: None,
                    },
                );
            }
        }
        if self.launches.is_empty() {
            return;
        }
        if self.listen().is_err() {
            return;
        }
        self.save_launches();
    }

    fn save_launches(&self) {
        if !self.listening {
            return;
        }
        let list: Vec<SavedLaunch> = self
            .launches
            .iter()
            .map(|(digest, launch)| SavedLaunch {
                digest: digest.clone(),
                pane: launch.pane_id.clone(),
                kind: launch.adapter_kind.clone(),
                pinned: launch.pinned.clone(),
                files: (!launch.files.is_empty()).then(|| launch.files.clone()),
                delta_retired: launch.delta_retired.then_some(true),
            })
            .collect();
        if let Ok(json) = serde_json::to_string(&list) {
            let _ = write_state_document(&self.dir.join(LAUNCH_LIST), &json, false);
        }
    }

    /// Moves launches, context, modes, sessions, and held approvals from `from` to `to` (`rebind` in `hub.ts`).
    pub fn rebind(&mut self, from: &str, to: &str) -> Vec<SocketAction> {
        if from == to {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if self.contexts.contains_key(to) {
            actions.extend(self.drop_context(to));
        }
        let to_digests: Vec<String> = self
            .launches
            .iter()
            .filter(|(_, l)| l.pane_id == to)
            .map(|(d, _)| d.clone())
            .collect();
        for digest in to_digests {
            actions.extend(self.retire_delta(&digest));
        }

        let mut moved = false;
        let mut reset_kinds = Vec::new();
        for launch in self.launches.values_mut() {
            if launch.pane_id != from {
                continue;
            }
            if launch.stream_active || launch.streamed {
                launch.stream_active = false;
                launch.streamed = false;
                launch.active_stream = None;
                reset_kinds.push(launch.adapter_kind.clone());
            }
            launch.pane_id = to.to_owned();
            moved = true;
        }
        if moved {
            self.save_launches();
        }
        for kind in reset_kinds {
            self.options.callbacks.on_delta(
                from,
                &kind,
                &ConversationDeltaEvent::Reset {
                    reset: true,
                    kind: None,
                    is_final: None,
                },
            );
        }

        if let Some(v) = self.contexts.remove(from) {
            self.contexts.insert(to.to_owned(), v);
        }
        if let Some(v) = self.modes.remove(from) {
            self.modes.insert(to.to_owned(), v);
        }
        if let Some(v) = self.sessions.remove(from) {
            self.sessions.insert(to.to_owned(), v);
        }
        if let Some(held) = self.pending.remove(from) {
            self.pending.entry(to.to_owned()).or_default().extend(held);
            self.options.callbacks.on_held(to);
        }
        actions
    }

    // =======================================================================
    // Deterministic connection state machine (`receive`, `request`, `streamDelta`)
    // =======================================================================

    /// Registers a new incoming connection. Returns `None` if stopped or at `INITIAL_SOCKETS_MAX`.
    pub fn accept_connection(&mut self) -> Option<SocketId> {
        if self.stopped || self.initial_sockets.len() >= INITIAL_SOCKETS_MAX {
            return None;
        }
        let id = SocketId(self.next_socket_id);
        self.next_socket_id = self.next_socket_id.wrapping_add(1);
        self.initial_sockets.insert(id);
        self.sockets.insert(
            id,
            SocketState {
                buffer: Vec::new(),
                mode: SocketMode::Initial,
                stream_digest: None,
                seen_nonces: IndexSet::new(),
                destroyed: false,
                pending_token: None,
            },
        );
        Some(id)
    }

    /// Feeds incoming bytes for `socket_id` and returns any resulting [`SocketAction`]s.
    pub fn on_socket_data(&mut self, socket_id: SocketId, chunk: &[u8]) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        let Some(state) = self.sockets.get(&socket_id) else {
            return actions;
        };
        if state.mode == SocketMode::Single || state.destroyed {
            return actions;
        }

        let mut offset = 0usize;
        while offset < chunk.len() {
            let destroyed = self.sockets.get(&socket_id).is_none_or(|s| s.destroyed);
            if destroyed {
                break;
            }
            let remaining = &chunk[offset..];
            let Some(nl_rel) = remaining.iter().position(|&b| b == b'\n') else {
                let Some(state) = self.sockets.get_mut(&socket_id) else {
                    break;
                };
                if state.buffer.len() + remaining.len() > LINE_MAX {
                    state.buffer.clear();
                    state.destroyed = true;
                    actions.push(SocketAction::Destroy { socket_id });
                    break;
                }
                state.buffer.extend_from_slice(remaining);
                break;
            };

            let part = &remaining[..nl_rel];
            let line_bytes = {
                let Some(state) = self.sockets.get_mut(&socket_id) else {
                    break;
                };
                if state.buffer.len() + part.len() > LINE_MAX {
                    state.buffer.clear();
                    state.destroyed = true;
                    actions.push(SocketAction::Destroy { socket_id });
                    break;
                }
                let mut full = std::mem::take(&mut state.buffer);
                full.extend_from_slice(part);
                full
            };
            offset += nl_rel + 1;

            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            let mode = self
                .sockets
                .get(&socket_id)
                .map(|s| s.mode)
                .unwrap_or(SocketMode::Single);

            if mode == SocketMode::Initial {
                self.initial_sockets.shift_remove(&socket_id);
                let bound = self.handle_initial_request(socket_id, &line, &mut actions);
                match bound {
                    None => {
                        if let Some(state) = self.sockets.get_mut(&socket_id) {
                            state.mode = SocketMode::Single;
                        }
                        break;
                    }
                    Some((digest, nonce, delta)) => {
                        if let Some(state) = self.sockets.get_mut(&socket_id) {
                            state.mode = SocketMode::Stream;
                            state.stream_digest = Some(digest.clone());
                            remember_nonce(&mut state.seen_nonces, nonce);
                        }
                        actions.extend(self.track_stream(&digest, socket_id));
                        self.emit_delta(&digest, delta, socket_id);
                    }
                }
            } else if mode == SocketMode::Stream {
                let stream_digest = self
                    .sockets
                    .get(&socket_id)
                    .and_then(|s| s.stream_digest.clone());
                let Some(expected_digest) = stream_digest else {
                    self.destroy_socket(socket_id, &mut actions);
                    break;
                };
                let parsed = self.handle_stream_delta(&expected_digest, socket_id, &line);
                match parsed {
                    None => {
                        self.destroy_socket(socket_id, &mut actions);
                        break;
                    }
                    Some((nonce, delta)) => {
                        let inserted = self
                            .sockets
                            .get_mut(&socket_id)
                            .is_some_and(|s| remember_nonce(&mut s.seen_nonces, nonce));
                        if !inserted {
                            self.destroy_socket(socket_id, &mut actions);
                            break;
                        }
                        self.emit_delta(&expected_digest, delta, socket_id);
                    }
                }
            }
        }

        actions
    }

    /// Handles initial unauthenticated timeout for `socket_id`.
    pub fn on_socket_initial_timeout(&mut self, socket_id: SocketId) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        if self.initial_sockets.shift_remove(&socket_id) {
            self.destroy_socket(socket_id, &mut actions);
        }
        actions
    }

    /// Handles socket close / EOF (`socket.on("close")` in `hub.ts`).
    pub fn on_socket_close(&mut self, socket_id: SocketId) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        self.initial_sockets.shift_remove(&socket_id);
        let Some(state) = self.sockets.remove(&socket_id) else {
            return actions;
        };

        if let Some(token) = state.pending_token {
            self.settle_by_token(token, None, None, &mut actions);
        }

        if let Some(digest) = state.stream_digest {
            if let Some(launch) = self.launches.get_mut(&digest) {
                launch.streams.shift_remove(&socket_id);
                if launch.active_stream == Some(socket_id) && launch.stream_active {
                    launch.stream_active = false;
                    launch.streamed = false;
                    launch.active_stream = None;
                    let pane_id = launch.pane_id.clone();
                    let kind = launch.adapter_kind.clone();
                    self.options.callbacks.on_delta(
                        &pane_id,
                        &kind,
                        &ConversationDeltaEvent::Reset {
                            reset: true,
                            kind: None,
                            is_final: None,
                        },
                    );
                }
            }
        }
        actions
    }

    /// Handles pending approval timer expiration.
    pub fn on_pending_timeout(&mut self, pane_id: &str, id: &str) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        let token = self
            .pending
            .get(pane_id)
            .and_then(|list| list.iter().find(|e| e.id() == id).map(|e| e.token));
        if let Some(token) = token {
            self.settle_by_token(token, None, None, &mut actions);
        }
        actions
    }

    fn destroy_socket(&mut self, socket_id: SocketId, actions: &mut Vec<SocketAction>) {
        if let Some(state) = self.sockets.get_mut(&socket_id) {
            state.destroyed = true;
        }
        actions.push(SocketAction::Destroy { socket_id });
    }

    fn handle_stream_delta(
        &self,
        expected_digest: &str,
        socket_id: SocketId,
        line: &str,
    ) -> Option<(String, ConversationDeltaEvent)> {
        let launch = self.launches.get(expected_digest)?;
        if launch.delta_retired {
            return None;
        }
        let envelope = line_object(line)?;
        let launch_field = envelope.get("launch")?.as_str()?;
        if launch_field != expected_digest {
            return None;
        }
        let nonce = envelope.get("nonce")?.as_str()?;
        if !is_nonce_str(nonce) {
            return None;
        }
        if self
            .sockets
            .get(&socket_id)
            .is_some_and(|s| s.seen_nonces.contains(nonce))
        {
            return None;
        }
        let pid = match envelope.get("pid") {
            None => None,
            Some(v) => Some(pid_value(v)?),
        };
        let sealed = envelope.get("sealed")?;
        let event = unseal(&launch.key, RelaySide::Request, nonce, sealed, pid)?;
        if event.len() > EVENT_MAX {
            return None;
        }
        let parsed: Value = serde_json::from_str(&event).ok()?;
        let adapter = self.adapters.get(&launch.adapter_kind)?;
        let delta = adapter.delta(&parsed)?;
        Some((nonce.to_owned(), delta))
    }

    fn handle_initial_request(
        &mut self,
        socket_id: SocketId,
        line: &str,
        actions: &mut Vec<SocketAction>,
    ) -> Option<(String, String, ConversationDeltaEvent)> {
        let Some(envelope) = line_object(line) else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        let Some(nonce) = envelope.get("nonce").and_then(Value::as_str) else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        if !is_nonce_str(nonce) {
            self.destroy_socket(socket_id, actions);
            return None;
        }
        let Some(digest) = envelope.get("launch").and_then(Value::as_str) else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        let (launch_key, pane_id, adapter_kind, pinned, delta_retired) = {
            let Some(launch) = self.launches.get(digest) else {
                self.destroy_socket(socket_id, actions);
                return None;
            };
            (
                launch.key.clone(),
                launch.pane_id.clone(),
                launch.adapter_kind.clone(),
                launch.pinned.clone(),
                launch.delta_retired,
            )
        };
        let pid = match envelope.get("pid") {
            None => None,
            Some(v) => match pid_value(v) {
                Some(p) => Some(p),
                None => {
                    self.destroy_socket(socket_id, actions);
                    return None;
                }
            },
        };
        let Some(sealed) = envelope.get("sealed") else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        let Some(event) = unseal(&launch_key, RelaySide::Request, nonce, sealed, pid) else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        if event.len() > EVENT_MAX {
            self.destroy_socket(socket_id, actions);
            return None;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(&event) else {
            self.destroy_socket(socket_id, actions);
            return None;
        };
        let Some(adapter) = self.adapters.get(&adapter_kind).cloned() else {
            self.destroy_socket(socket_id, actions);
            return None;
        };

        // 1. Live conversation delta stream
        if let Some(delta) = adapter.delta(&parsed) {
            if delta_retired {
                self.destroy_socket(socket_id, actions);
                return None;
            }
            return Some((digest.to_owned(), nonce.to_owned(), delta));
        }

        // 2. Mode and session metadata
        let mode = adapter.mode(&parsed);
        if let Some(ref m) = mode {
            self.modes.insert(pane_id.clone(), m.clone());
        }
        let session = adapter.session(&parsed);
        let has_session = session.is_some();
        if let Some(s) = session {
            self.tell_session(digest, &pane_id, &adapter_kind, s, pid);
        }

        // 3. Turn, pinned mode refusal, command, and context notifications
        let turn = adapter.turn(&parsed);
        if let Some(TurnEvent::Began { .. }) = &turn {
            if let Some(ref pinned_mode) = pinned {
                if mode.as_ref().map(|m| m.mode.as_str()) != Some(pinned_mode.as_str()) {
                    let reported = mode.as_ref().map(|m| m.mode.as_str()).unwrap_or("no mode");
                    let reason = format!(
                        "Ovis started this agent in its {pinned_mode} mode, and it reports {reported}: this prompt was not run."
                    );
                    if let Some(refused) = adapter.refuse_prompt(&reason) {
                        if let Ok(payload) = format_answer_line(&launch_key, nonce, &refused) {
                            actions.push(SocketAction::WriteAndClose { socket_id, payload });
                        }
                        return None;
                    }
                }
            }
        }

        let command = if turn.is_none() {
            adapter.command(&parsed)
        } else {
            None
        };
        let context = adapter.context(&parsed).and_then(|res| match res {
            ContextUsageResult::NotContextEvent => None,
            ContextUsageResult::Unknown => Some(None),
            ContextUsageResult::Measured(ctx) => Some(Some(ctx)),
        });

        if context.is_some() || turn.is_some() || command.is_some() || has_session {
            if let Ok(payload) = format_answer_line(&launch_key, nonce, "") {
                actions.push(SocketAction::WriteAndClose { socket_id, payload });
            }
            if let Some(ctx_val) = context {
                if let Some(report) = self.contexts.get_mut(&pane_id) {
                    if report.launch_digest == digest {
                        let changed = match &report.sample {
                            None => true,
                            Some(before) => before != &ctx_val,
                        };
                        if changed {
                            report.sample = Some(ctx_val.clone());
                            self.options
                                .callbacks
                                .on_context(&pane_id, ctx_val.as_ref());
                        }
                    }
                }
            }
            if let Some(t) = turn {
                self.tell_turn(&pane_id, &adapter_kind, &t);
            } else if let Some(cmd) = command {
                self.options
                    .callbacks
                    .on_command(&pane_id, &adapter_kind, &cmd);
            }
            return None;
        }

        // 4. Approval request
        let wait = adapter.chat_wait_ms();
        if wait.is_some() && !self.options.callbacks.chat_connected(&pane_id) {
            let answer = adapter.to_answer(None, None);
            if let Ok(payload) = format_answer_line(&launch_key, nonce, &answer) {
                actions.push(SocketAction::WriteAndClose { socket_id, payload });
            }
            return None;
        }

        let card = adapter.to_card(&parsed);
        let target = SettlementTarget::Socket {
            socket_id,
            launch_key: launch_key.clone(),
            nonce: nonce.to_owned(),
            adapter_kind: adapter_kind.clone(),
        };
        let source: Arc<dyn ApprovalSource> = Arc::new(AdapterSource(adapter.clone()));
        let added = card.and_then(|c| self.add(&pane_id, c, source, wait.is_some(), target));
        let Some((token, id)) = added else {
            let answer = adapter.to_answer(None, None);
            if let Ok(payload) = format_answer_line(&launch_key, nonce, &answer) {
                actions.push(SocketAction::WriteAndClose { socket_id, payload });
            }
            return None;
        };

        if let Some(state) = self.sockets.get_mut(&socket_id) {
            state.pending_token = Some(token);
        }
        let timeout_ms = self.options.held_ms.or(wait).unwrap_or(HELD_MS);
        actions.push(SocketAction::StartPendingTimer {
            pane_id,
            id,
            timeout_ms,
        });
        None
    }

    /// Emits a turn event (also used by app-server connections such as Codex).
    pub fn tell_turn(&self, pane_id: &str, kind: &str, turn: &TurnEvent) {
        self.options.callbacks.on_turn(pane_id, kind, turn);
    }

    fn add(
        &mut self,
        pane_id: &str,
        card: ApprovalRequest,
        source: Arc<dyn ApprovalSource>,
        pinned: bool,
        target: SettlementTarget,
    ) -> Option<(u64, String)> {
        let body = held_request_body(&card);
        if body.encode_utf16().count() > CARD_BODY_MAX || !showable(&body) {
            return None;
        }
        if let Some(ref question) = card.question {
            if !question
                .options
                .iter()
                .all(|label| label.encode_utf16().count() <= CARD_BODY_MAX && showable(label))
            {
                return None;
            }
        }

        let mut nonce_bytes = [0u8; 16];
        if self.options.random.fill_bytes(&mut nonce_bytes).is_err() {
            return None;
        }
        let nonce = hex_encode(&nonce_bytes);
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);

        let entry = Pending {
            token,
            request: card,
            nonce,
            source,
            at: self.now(),
            pinned,
            target: Some(target),
        };
        let id = entry.id();
        self.pending
            .entry(pane_id.to_owned())
            .or_default()
            .push(entry);
        self.options.callbacks.on_held(pane_id);
        Some((token, id))
    }

    /// Holds a request an agent asks Ovis directly (e.g. Codex app server) (`hold` in `hub.ts`).
    pub fn hold<F>(
        &mut self,
        pane_id: &str,
        source: Arc<dyn ApprovalSource>,
        card: ApprovalRequest,
        answer: F,
    ) -> Option<HeldHandle>
    where
        F: FnOnce(Option<ApprovalDecision>) + Send + 'static,
    {
        if self.stopped {
            return None;
        }
        let target = SettlementTarget::Direct {
            callback: Box::new(answer),
            released: false,
        };
        let (token, id) = self.add(pane_id, card, source, true, target)?;
        Some(HeldHandle {
            pane_id: pane_id.to_owned(),
            id,
            token,
        })
    }

    /// Releases a request previously held via [`ApprovalHub::hold`], suppressing its answer callback.
    pub fn release_hold(&mut self, handle: &HeldHandle) -> bool {
        let mut found_pane = None;
        for (pane, list) in &mut self.pending {
            if let Some(entry) = list.iter_mut().find(|e| e.token == handle.token) {
                if let Some(SettlementTarget::Direct { released, .. }) = entry.target.as_mut() {
                    *released = true;
                }
                found_pane = Some(pane.clone());
                break;
            }
        }
        if found_pane.is_some() {
            let mut actions = Vec::new();
            self.settle_by_token(handle.token, None, None, &mut actions);
            true
        } else {
            false
        }
    }

    /// The requests `pane_id` holds, oldest first (`held` in `hub.ts`).
    #[must_use]
    pub fn held(&self, pane_id: &str) -> Vec<HeldApproval> {
        self.pending
            .get(pane_id)
            .map(|list| list.iter().map(Pending::public_view).collect())
            .unwrap_or_default()
    }

    /// Losing the last viewer hands only Chat-first requests back to the terminal (`releaseUnwatched` in `hub.ts`).
    pub fn release_unwatched(&mut self) -> Vec<SocketAction> {
        let mut tokens = Vec::new();
        for (pane_id, list) in &self.pending {
            let connected = self.options.callbacks.chat_connected(pane_id);
            if connected {
                continue;
            }
            for entry in list {
                let is_chat_first = self
                    .adapters
                    .get(entry.source.kind())
                    .and_then(|a| a.chat_wait_ms())
                    .is_some();
                if is_chat_first {
                    tokens.push(entry.token);
                }
            }
        }
        let mut actions = Vec::new();
        for token in tokens {
            self.settle_by_token(token, None, None, &mut actions);
        }
        actions
    }

    /// Settles the request of `pane_id` whose id is `id` (`settle` in `hub.ts`).
    pub fn settle(
        &mut self,
        pane_id: &str,
        id: &str,
        decision: Option<ApprovalDecision>,
        answered: Option<QuestionAnswer>,
    ) -> (bool, Vec<SocketAction>) {
        let token = self
            .pending
            .get(pane_id)
            .and_then(|list| list.iter().find(|e| e.id() == id).map(|e| e.token));
        let Some(token) = token else {
            return (false, Vec::new());
        };
        let mut actions = Vec::new();
        self.settle_by_token(token, decision, answered, &mut actions);
        (true, actions)
    }

    fn settle_by_token(
        &mut self,
        token: u64,
        decision: Option<ApprovalDecision>,
        answered: Option<QuestionAnswer>,
        actions: &mut Vec<SocketAction>,
    ) {
        let mut target_pane: Option<String> = None;
        let mut removed: Option<Pending> = None;

        for (pane, list) in &mut self.pending {
            if let Some(pos) = list.iter().position(|e| e.token == token) {
                removed = Some(list.remove(pos));
                target_pane = Some(pane.clone());
                break;
            }
        }
        let Some(pane) = target_pane else {
            return;
        };
        if self.pending.get(&pane).is_some_and(Vec::is_empty) {
            self.pending.remove(&pane);
        }
        let Some(mut entry) = removed else {
            return;
        };

        if let Some(target) = entry.target.take() {
            match target {
                SettlementTarget::Socket {
                    socket_id,
                    launch_key,
                    nonce,
                    adapter_kind,
                } => {
                    let is_destroyed = self.sockets.get(&socket_id).is_none_or(|s| s.destroyed);
                    if let Some(state) = self.sockets.get_mut(&socket_id) {
                        state.pending_token = None;
                    }
                    if !is_destroyed {
                        if let Some(adapter) = self.adapters.get(&adapter_kind) {
                            let answer_text = adapter.to_answer(decision, answered.as_ref());
                            if let Ok(payload) =
                                format_answer_line(&launch_key, &nonce, &answer_text)
                            {
                                actions.push(SocketAction::WriteAndClose { socket_id, payload });
                            }
                        }
                    }
                }
                SettlementTarget::Direct { callback, released } => {
                    if !released {
                        callback(decision);
                    }
                }
            }
        }

        self.options.callbacks.on_settled(&pane);
    }

    fn open_tokens(&self, pane_id: &str, dialog: Option<&ApprovalDialog>) -> Vec<u64> {
        let Some(dialog) = dialog else {
            return Vec::new();
        };
        let Some(list) = self.pending.get(pane_id) else {
            return Vec::new();
        };
        let open: Vec<&Pending> = list
            .iter()
            .filter(|entry| {
                entry.request.dialog == dialog.kind
                    && match &dialog.command {
                        None => true,
                        Some(cmd) => shows(cmd, entry.subject()),
                    }
            })
            .collect();
        if dialog.command.is_none() && open.len() > 1 && open.iter().any(|e| e.pinned) {
            return Vec::new();
        }
        open.into_iter().map(|e| e.token).collect()
    }

    /// Reconciles held requests against the approval dialog currently shown on screen (`shown` in `hub.ts`).
    pub fn shown(
        &mut self,
        pane_id: &str,
        dialog: Option<&ApprovalDialog>,
    ) -> (Option<HeldApproval>, Vec<SocketAction>) {
        let open = self.open_tokens(pane_id, dialog);
        let open_set: HashSet<u64> = open.iter().copied().collect();
        let now = self.now();
        let stale: Vec<u64> = self
            .pending
            .get(pane_id)
            .map(|list| {
                list.iter()
                    .filter(|e| !e.pinned && !open_set.contains(&e.token) && now - e.at >= GRACE_MS)
                    .map(|e| e.token)
                    .collect()
            })
            .unwrap_or_default();

        let mut actions = Vec::new();
        for token in stale {
            self.settle_by_token(token, None, None, &mut actions);
        }

        let latest = open.last().and_then(|&tok| {
            self.pending.get(pane_id).and_then(|list| {
                list.iter()
                    .find(|e| e.token == tok)
                    .map(Pending::public_view)
            })
        });
        (latest, actions)
    }

    fn bound_token(&self, pane_id: &str, dialog: &ApprovalDialog, id: &str) -> Option<u64> {
        let open = self.open_tokens(pane_id, Some(dialog));
        let latest_tok = *open.last()?;
        let entry = self
            .pending
            .get(pane_id)?
            .iter()
            .find(|e| e.token == latest_tok)?;
        (entry.id() == id).then_some(latest_tok)
    }

    /// Whether `id` is still held and currently bound to `dialog` on `pane_id` (`holds` in `hub.ts`).
    #[must_use]
    pub fn holds(&self, pane_id: &str, dialog: &ApprovalDialog, id: &str) -> bool {
        self.bound_token(pane_id, dialog, id).is_some()
    }

    /// Whether `id` is the sole open request matching `dialog` on `pane_id` (`onlyOpen` in `hub.ts`).
    #[must_use]
    pub fn only_open(&self, pane_id: &str, dialog: &ApprovalDialog, id: &str) -> bool {
        let open = self.open_tokens(pane_id, Some(dialog));
        if open.len() != 1 {
            return false;
        }
        let tok = open[0];
        self.pending
            .get(pane_id)
            .and_then(|list| list.iter().find(|e| e.token == tok))
            .is_some_and(|e| e.id() == id)
    }

    /// Whether `dialog` shows the subject of `id` whole and of no distinct held request (`showsOnly` in `hub.ts`).
    #[must_use]
    pub fn shows_only(&self, pane_id: &str, dialog: &ApprovalDialog, id: &str) -> bool {
        if dialog.command.is_none() {
            return false;
        }
        let open = self.open_tokens(pane_id, Some(dialog));
        let Some(&latest_tok) = open.last() else {
            return false;
        };
        let Some(list) = self.pending.get(pane_id) else {
            return false;
        };
        let Some(latest) = list.iter().find(|e| e.token == latest_tok) else {
            return false;
        };
        if latest.id() != id {
            return false;
        }
        open.iter().all(|&tok| {
            list.iter().find(|e| e.token == tok).is_some_and(|entry| {
                entry.request.command == latest.request.command
                    && entry.subject() == latest.subject()
                    && entry.request.description == latest.request.description
            })
        })
    }

    /// Answers a bound approval card (`answer` in `hub.ts`).
    pub fn answer(
        &mut self,
        pane_id: &str,
        dialog: &ApprovalDialog,
        id: &str,
        decision: ApprovalDecision,
    ) -> (bool, Vec<SocketAction>) {
        let Some(tok) = self.bound_token(pane_id, dialog, id) else {
            return (false, Vec::new());
        };
        let is_question = self
            .pending
            .get(pane_id)
            .and_then(|list| list.iter().find(|e| e.token == tok))
            .is_none_or(|e| e.request.question.is_some());
        if is_question {
            return (false, Vec::new());
        }
        let mut actions = Vec::new();
        self.settle_by_token(tok, Some(decision), None, &mut actions);
        self.unflushed_actions.extend(actions.iter().cloned());
        (true, actions)
    }

    /// Answers a bound held question (`answerQuestion` in `hub.ts`).
    pub fn answer_question(
        &mut self,
        pane_id: &str,
        dialog: &ApprovalDialog,
        id: &str,
        answer: &str,
    ) -> (bool, Vec<SocketAction>) {
        let Some(tok) = self.bound_token(pane_id, dialog, id) else {
            return (false, Vec::new());
        };
        if !self.only_open(pane_id, dialog, id) {
            return (false, Vec::new());
        }
        let qa = {
            let Some(entry) = self
                .pending
                .get(pane_id)
                .and_then(|list| list.iter().find(|e| e.token == tok))
            else {
                return (false, Vec::new());
            };
            let (Some(question), Some(input)) = (&entry.request.question, &entry.request.input)
            else {
                return (false, Vec::new());
            };
            let mut answers = IndexMap::new();
            answers.insert(question.text.clone(), answer.to_owned());
            QuestionAnswer {
                input: input.clone(),
                answers,
            }
        };
        let mut actions = Vec::new();
        self.settle_by_token(tok, Some(ApprovalDecision::Allow), Some(qa), &mut actions);
        self.unflushed_actions.extend(actions.iter().cloned());
        (true, actions)
    }

    /// Forgets `pane_id`: settles its held requests with `None` and drops its launches (`forget` in `hub.ts`).
    pub fn forget(&mut self, pane_id: &str) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        self.modes.remove(pane_id);
        self.sessions.remove(pane_id);
        let tokens: Vec<u64> = self
            .pending
            .get(pane_id)
            .map(|list| list.iter().map(|e| e.token).collect())
            .unwrap_or_default();
        for token in tokens {
            self.settle_by_token(token, None, None, &mut actions);
        }
        let digests: Vec<String> = self
            .launches
            .iter()
            .filter(|(_, l)| l.pane_id == pane_id)
            .map(|(d, _)| d.clone())
            .collect();
        let dropped = !digests.is_empty();
        for digest in digests {
            actions.extend(self.drop_launch(&digest, false));
        }
        if dropped {
            self.save_launches();
        }
        actions
    }

    fn drop_launch(&mut self, digest: &str, save: bool) -> Vec<SocketAction> {
        let mut actions = Vec::new();
        if self.launches.contains_key(digest) {
            actions.extend(self.close_streams(digest, true));
        }
        let removed = self.launches.shift_remove(digest);
        self.drop_key(digest);
        if save && removed.is_some() {
            self.save_launches();
        }
        if let Some(launch) = removed {
            if self
                .sessions
                .get(&launch.pane_id)
                .is_some_and(|s| s.launch_digest == digest)
            {
                self.sessions.remove(&launch.pane_id);
            }
            if self
                .contexts
                .get(&launch.pane_id)
                .is_some_and(|c| c.launch_digest == digest)
            {
                actions.extend(self.drop_context(&launch.pane_id));
            }
        }
        actions
    }

    fn drop_key(&self, digest: &str) {
        let _ = fs::remove_file(self.dir.join(format!("{digest}{KEY_SUFFIX}")));
    }

    /// Stops the hub, closing streams, settling all held requests with `None`, and removing the socket file.
    pub fn stop(&mut self) -> Vec<SocketAction> {
        self.stopped = true;
        let mut actions = Vec::new();
        let digests: Vec<String> = self.launches.keys().cloned().collect();
        for digest in digests {
            actions.extend(self.close_streams(&digest, true));
        }
        let init: Vec<SocketId> = self.initial_sockets.drain(..).collect();
        for sid in init {
            self.destroy_socket(sid, &mut actions);
        }
        self.contexts.clear();
        self.sessions.clear();

        let all_tokens: Vec<u64> = self
            .pending
            .values()
            .flat_map(|list| list.iter().map(|e| e.token))
            .collect();
        for token in all_tokens {
            self.settle_by_token(token, None, None, &mut actions);
        }

        if self.listening {
            self.listening = false;
            if self.options.platform != "win32" {
                let _ = fs::remove_file(&self.address);
            }
        }
        actions
    }
}

fn remember_nonce(seen: &mut IndexSet<String>, nonce: String) -> bool {
    if !seen.insert(nonce) {
        return false;
    }
    if seen.len() > STREAM_NONCES_MAX {
        seen.shift_remove_index(0);
    }
    true
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn resolve_dir(dir: &Path) -> PathBuf {
    if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), ApprovalHubError> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ApprovalHubError::UntrustedHubDir {
                path: dir.to_path_buf(),
            });
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let current_uid = ovis_claude_store_uid();
            if let Some(uid) = current_uid {
                if meta.uid() != uid {
                    return Err(ApprovalHubError::UntrustedHubDir {
                        path: dir.to_path_buf(),
                    });
                }
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
                ApprovalHubError::Io {
                    path: dir.to_path_buf(),
                    source,
                }
            })?;
        }
        return Ok(());
    }

    fs::create_dir_all(dir).map_err(|source| ApprovalHubError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
            ApprovalHubError::Io {
                path: dir.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(())
}

#[cfg(unix)]
fn ovis_claude_store_uid() -> Option<u32> {
    // Reuse UID check from /proc/self/status or metadata without unsafe code.
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_ascii_whitespace().next() {
                    if let Ok(uid) = first.parse::<u32>() {
                        return Some(uid);
                    }
                }
            }
        }
    }
    None
}

struct AdapterSource(Arc<dyn ApprovalAdapter>);

impl ApprovalSource for AdapterSource {
    fn kind(&self) -> &str {
        self.0.kind()
    }

    fn decision(&self, label: &str) -> Option<ApprovalDecision> {
        self.0.decision(label)
    }
}
