//! Protocol frames, client state, snapshot structures, and input-guard sighting facts.

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};

use crate::output::OutputWindow;

/// Unique identifier for a connected client.
pub type ClientId = String;

/// Unique identifier for a pane.
pub type PaneId = String;

/// Connection authority mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientRole {
    Interact,
    Observe,
}

/// Terminal grid dimensions in cells (`1..=1000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Geometry {
    pub cols: u16,
    pub rows: u16,
}

impl Geometry {
    /// Creates a new geometry without validation (caller validates via `valid_geometry`).
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self { cols, rows }
    }

    /// Formats as `"<cols>x<rows>"` matching Ovis `resizedTo` entries.
    #[must_use]
    pub fn label(self) -> String {
        format!("{}x{}", self.cols, self.rows)
    }
}

/// Dimensions returned by `pane_grid` (`width` and `height` in cells).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneDimensions {
    pub width: u16,
    pub height: u16,
}

/// Layout rectangle for a pane inside a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutRect {
    pub width: u16,
    pub height: u16,
}

/// A pane entry inside a layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutPaneEntry {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<LayoutRect>,
}

/// A layout entry inside a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotLayout {
    #[serde(default)]
    pub panes: Vec<LayoutPaneEntry>,
}

/// A pane record inside a `SessionSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrPane {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid: Option<Geometry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default)]
    pub focused: bool,
}

/// Snapshot returned by the herdr session probe.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default)]
    pub panes: Vec<HerdrPane>,
    #[serde(default)]
    pub layouts: Vec<SnapshotLayout>,
}

/// Windows fit grid claim state attached to a client's pane claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitGrid {
    pub cols: u16,
    pub rows: u16,
    pub drives: bool,
}

/// Per-pane attach claim held by a client.
///
/// Each attach lifetime receives a monotonically increasing `claim_id` so
/// deleting and re-attaching invalidates queued terminal keys (mirroring JS
/// object identity on `client.data.attached.get(paneId)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachClaim {
    pub claim_id: u64,
    pub keep_size: bool,
    pub receipt_resume_id: Option<String>,
    pub fit_grid: Option<FitGrid>,
}

/// Per-client connection and terminal tracking state.
#[derive(Debug)]
pub struct ClientState {
    pub id: ClientId,
    pub read_only: bool,
    pub mode: ClientRole,
    pub closing: bool,
    pub open: bool,
    pub buffered_amount: usize,
    pub excused_bytes: usize,
    pub accept_send: bool,
    pub attached: IndexMap<PaneId, AttachClaim>,
    pub conversation_interests: IndexSet<PaneId>,
    pub conversation_watches: IndexSet<PaneId>,
    pub output: IndexMap<PaneId, OutputWindow>,
    pub sent_frames: Vec<ServerMessage>,
}

impl ClientState {
    /// Creates a new open client with either `Interact` or `Observe` mode.
    #[must_use]
    pub fn new(id: impl Into<String>, read_only: bool) -> Self {
        Self {
            id: id.into(),
            read_only,
            mode: if read_only {
                ClientRole::Observe
            } else {
                ClientRole::Interact
            },
            closing: false,
            open: true,
            buffered_amount: 0,
            excused_bytes: 0,
            accept_send: true,
            attached: IndexMap::new(),
            conversation_interests: IndexSet::new(),
            conversation_watches: IndexSet::new(),
            output: IndexMap::new(),
            sent_frames: Vec::new(),
        }
    }

    /// Returns the non-excused WebSocket send backlog (`buffered_amount - excused_bytes`).
    #[must_use]
    pub fn backlog(&self) -> usize {
        self.buffered_amount.saturating_sub(self.excused_bytes)
    }

    /// Returns the large-frame excused bytes ahead of terminal output.
    #[must_use]
    pub fn large_ahead(&self) -> usize {
        self.buffered_amount.saturating_sub(self.backlog())
    }
}

/// Flow-control metadata attached to `pty-data` server messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowMeta {
    pub stream_id: String,
    pub offset: usize,
}

/// Conversation delta payload forwarded by `notify_conversation_delta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationDeltaFrame {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync: Option<bool>,
}

/// Server-to-client protocol frames emitted by the terminal registry and process machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerMessage {
    #[serde(rename = "pty-data")]
    PtyData {
        pane_id: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zstd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<FlowMeta>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<bool>,
    },
    #[serde(rename = "pty-exit")]
    PtyExit { pane_id: String, code: Option<i32> },
    #[serde(rename = "pane-geometry")]
    PaneGeometry {
        pane_id: String,
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fixed: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        windows_fit: Option<bool>,
    },
    #[serde(rename = "input-ready")]
    InputReady {
        pane_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready: Option<bool>,
    },
    #[serde(rename = "output-recovering")]
    OutputRecovering { pane_id: String },
    #[serde(rename = "attach-resumed")]
    AttachResumed { pane_id: String },
    #[serde(rename = "conversation-changed")]
    ConversationChanged { pane_id: String, signature: String },
    #[serde(rename = "conversation-delta")]
    ConversationDelta {
        pane_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delta: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reset: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resync: Option<bool>,
    },
    #[serde(rename = "error")]
    Error {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pane_id: Option<String>,
    },
}

/// Client-to-server `attach` frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachRequest {
    pub pane_id: String,
    pub cols: f64,
    pub rows: f64,
    #[serde(default)]
    pub keep_size: bool,
    #[serde(default)]
    pub windows_fit: bool,
    #[serde(default)]
    pub flow_control: Option<String>,
    #[serde(default)]
    pub compress: Option<String>,
    #[serde(default)]
    pub receipt_resume_id: Option<String>,
}

/// Client-to-server `resize` frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResizeRequest {
    pub pane_id: String,
    pub cols: f64,
    pub rows: f64,
}

/// Client-to-server `conversation-watch` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationWatchRequest {
    pub pane_id: String,
    pub enabled: bool,
    #[serde(default)]
    pub detached: Option<bool>,
}

/// Client-to-server `pty-ack` frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyAckRequest {
    pub pane_id: String,
    pub stream_id: String,
    pub offset: i64,
}

/// Read-only view of a live attachment (`AttachmentView` in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentView {
    pub cols: u16,
    pub rows: u16,
    pub held: bool,
}

/// Reason a client connection is ended by the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndReason {
    Stalled,
    Revoked,
    Closed,
}

/// Input-guard sighting facts (`SightingFacts` from `server/input-guard.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SightingFacts {
    pub attached: bool,
    pub origin: bool,
    pub same_attachment: bool,
    pub same_pty: bool,
    pub same_claim: bool,
    pub claimed: bool,
    pub member: bool,
    pub ready: bool,
    pub held: bool,
    pub current_held: bool,
    pub mirror: bool,
    pub cols: Option<u16>,
}

/// Snapshot of a terminal sighting captured at input arrival time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSighting {
    pub client_id: ClientId,
    pub pane_id: PaneId,
    pub origin_attachment_id: Option<u64>,
    pub pty_session_id: Option<u64>,
    pub claim_id: Option<u64>,
    pub windows: bool,
    pub fit_epoch: Option<u64>,
    pub fit_lease_id: Option<u64>,
    pub seen_member: bool,
}

/// Input-guard helpers mirroring `sameOrigin` and `typingGuards` in `server/input-guard.ts`.
#[must_use]
pub fn same_origin(facts: &SightingFacts) -> bool {
    if facts.origin {
        facts.same_attachment && facts.member
    } else {
        !facts.attached
    }
}

/// Typing guard for `herdrTyping`.
#[must_use]
pub fn guard_herdr_typing(facts: &SightingFacts) -> bool {
    facts.same_claim && same_origin(facts)
}

/// Typing guard for `queuedTyping`.
#[must_use]
pub fn guard_queued_typing(facts: &SightingFacts) -> bool {
    facts.same_attachment
        && facts.same_pty
        && facts.same_claim
        && facts.member
        && facts.ready
        && !facts.held
}

/// Typing guard for `keys`.
#[must_use]
pub fn guard_keys(facts: &SightingFacts) -> bool {
    !facts.current_held
        && (!facts.origin
            || (facts.same_attachment
                && facts.same_pty
                && facts.ready
                && facts.same_claim
                && facts.member))
}

/// Typing guard for `mirrorSecret`.
#[must_use]
pub fn guard_mirror_secret(facts: &SightingFacts) -> bool {
    facts.same_attachment && facts.same_pty && facts.same_claim && facts.member
}

/// Typing guard for `pendingLease`.
#[must_use]
pub fn guard_pending_lease(facts: &SightingFacts) -> bool {
    facts.same_attachment && facts.same_pty && facts.claimed && facts.member && facts.ready
}
