//! Pane delivery-gate DTOs (`initializer/src/ws-gate.mjs` gate state machine
//! and `initializer/src/server.mjs:5511-5621` HTTP guard endpoints).
//!
//! Compatibility note: the ws-gate wire/JS surface uses snake_case `pane_id`
//! for the pane address, while the internal JS function parameters are
//! camelCase `paneId`. The DTOs below keep the wire name `pane_id` verbatim
//! (with a `paneId` deserialize alias) so both spellings parse losslessly.

use crate::common::{ExtraFields, double_option};
use crate::extensible_string_enum;
use serde::{Deserialize, Serialize};

extensible_string_enum! {
    /// Pane gate phases (`initializer/src/ws-gate.mjs` `setPhase`: `""` for
    /// no gate, plus `preview` / `locked` / `manual_clear`). Unknown phases
    /// are preserved as `Other`.
    pub enum GatePhase {
        Empty => "",
        Preview => "preview",
        Locked => "locked",
        ManualClear => "manual_clear"
    }
}

/// Per-pane gate state inside a gate snapshot
/// (`initializer/src/ws-gate.mjs:1145-1179` `snapshot()` pane entries).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PaneGateState {
    /// Current gate phase.
    #[serde(default)]
    pub phase: GatePhase,
    /// Phase expiry timestamp (explicit `null` when open-ended).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Option<i64>>,
    /// Whether the pane is currently locked for delivery.
    #[serde(default)]
    pub locked: bool,
    /// Lock-transitions epoch counter.
    #[serde(default)]
    pub epoch: i64,
    /// Last human-typed input timestamp (explicit `null` when never typed).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_typed_at: Option<Option<i64>>,
    /// Whether a rotate is in progress on this pane (orthogonal to phase).
    #[serde(default)]
    pub rotating: bool,
    /// Lock reason code (`mail_delivering` when locked, else explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub lock_code: Option<Option<String>>,
    /// Whether this pane is a read-only subcli pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Owning subcli job id for read-only panes.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub job_id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One browser/App connection in a gate snapshot
/// (`initializer/src/ws-gate.mjs:1160-1179` `snapshot()` connections).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GateConnectionInfo {
    /// Connection id.
    pub id: String,
    /// Whether the connection claims wall-clock presence.
    #[serde(default)]
    pub presence_active: bool,
    /// Pane ids this connection is attached to.
    #[serde(default)]
    pub attached: Vec<String>,
    /// Pane ids this connection watches.
    #[serde(default)]
    pub watched: Vec<String>,
    /// Conversation panes this connection watches.
    #[serde(default)]
    pub conversation_watch: Vec<String>,
    /// Last frame timestamp (explicit `null` when none).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_frame_at: Option<Option<i64>>,
    /// Whether the connection is marked failed.
    #[serde(default)]
    pub failed: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Diagnostic gate snapshot (`initializer/src/ws-gate.mjs:1145-1179`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GateSnapshot {
    /// Snapshot generation timestamp (ms).
    pub now: i64,
    /// Per-pane gate states keyed by pane id.
    #[serde(default)]
    pub panes: indexmap::IndexMap<String, PaneGateState>,
    /// Registered connections.
    #[serde(default)]
    pub connections: Vec<GateConnectionInfo>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `gate.setPhase` params (RPC name `gate.setPhase` family in Stage 185;
/// wire pane key is snake_case `pane_id`, `paneId` accepted on read).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSetPhaseParams {
    /// Pane address (wire key `pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Target phase.
    #[serde(default)]
    pub phase: GatePhase,
    /// Phase expiry timestamp (ms).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `gate.setPhase` result (`initializer/src/ws-gate.mjs:1106-1122` return).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSetPhaseResult {
    /// Pane address (`pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Phase after the transition.
    #[serde(default)]
    pub phase: GatePhase,
    /// Lock-transitions epoch after the transition.
    #[serde(default)]
    pub epoch: i64,
    /// Phase expiry timestamp (explicit `null` when open-ended).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Option<i64>>,
    /// Whether a rotate is in progress on the pane.
    #[serde(default)]
    pub rotating: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `gate.setRotating` params (`initializer/src/ws-gate.mjs:1124-1143`
/// `setRotating` plus its meta inputs).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSetRotatingParams {
    /// Pane address (wire key `pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Whether the rotate lock should engage.
    #[serde(default)]
    pub rotating: bool,
    /// Blocked-rotate flag from the lifecycle label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    /// Raw lifecycle label (`rotating` / `rotating_blocked`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub lifecycle: Option<Option<String>>,
    /// Rotate pid used for liveness checks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<i64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `gate.setRotating` result (`initializer/src/ws-gate.mjs:1140-1143`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateSetRotatingResult {
    /// Pane address (`pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Rotating state after the transition.
    #[serde(default)]
    pub rotating: bool,
    /// Phase after the transition.
    #[serde(default)]
    pub phase: GatePhase,
    /// Lock-transitions epoch after the transition.
    #[serde(default)]
    pub epoch: i64,
    /// Phase expiry timestamp (explicit `null` when open-ended).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Option<i64>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `gate.reportHumanInput` params: records that a human typed into the pane
/// (`initializer/src/ws-gate.mjs:411-415` `markTypedInput` surface).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GateReportHumanInputParams {
    /// Pane address (wire key `pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Input timestamp (ms); defaults to server now when absent.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub at: Option<Option<i64>>,
    /// Look-back window used by the typed-input probe (ms).
    #[serde(rename = "sinceMs", alias = "since_ms")]
    pub since_ms: Option<i64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// HTTP guard verdict for gated POSTs (`initializer/src/ws-gate.mjs`
/// `httpGuard` result and its 423 translation in
/// `initializer/src/server.mjs:5511-5621`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GateHttpGuardResult {
    /// Whether the request path is guarded at all.
    #[serde(default)]
    pub engaged: bool,
    /// Whether the pane is locked (423) for this request.
    #[serde(default)]
    pub locked: bool,
    /// Guard reason code (e.g. `mail_delivering`, `payload_too_large`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<Option<String>>,
    /// HTTP status implied by the guard (413/423).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Whether a read-only subcli pane blocked the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Human-readable guard error text.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<Option<String>>,
    /// Owning subcli job id for read-only blocks.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub job_id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/pane/keys` params (`{pane_id, action, key}`;
/// `initializer/src/server.mjs:5545-5621`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PortalPaneKeysParams {
    /// Pane address (wire key `pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Action verb (`key` or `steer`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Shortcut key name for `action=key` (allowlisted server-side).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `POST /_portal/api/pane/keys` result (`{ok, pane_id, engine, key}` plus
/// the steer-skip variant; `initializer/src/server.mjs:5615-5621`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PortalPaneKeysResult {
    /// Whether the keypress was sent.
    #[serde(default)]
    pub ok: bool,
    /// Pane address (`pane_id`).
    #[serde(rename = "pane_id", alias = "paneId")]
    pub pane_id: String,
    /// Detected pane engine (steer path).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub engine: Option<Option<String>>,
    /// Resolved shortcut key that was sent.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub key: Option<Option<String>>,
    /// Whether nothing was sent because steering is not needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
    /// Human-readable skip explanation.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}
