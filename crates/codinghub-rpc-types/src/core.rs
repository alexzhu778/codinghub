//! DTOs for the 10 native Stage 184 core RPC methods (including `ops.exec`),
//! aligned field-by-field with `crates/codinghub-core`:
//! `src/rpc_server.rs:636-849,1048-1222`, `src/resolver.rs:10-61,212-257`,
//! `src/who.rs:12-45,94-99`, `src/ledger_read.rs:14-62`,
//! `src/ops_runner.rs:27-73,184-197,226-259`, `src/seat_state/mod.rs:46-100`.
//!
//! Unknown fields are preserved through the flattened `extra` bag; optional
//! fields that may be absent or explicit `null` on the wire use
//! `double_option` so neither state is lost.

use crate::common::{ExtraFields, double_option};
use crate::extensible_string_enum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default protocol version for RPC envelopes (`v`).
pub(crate) fn default_v() -> u32 {
    1
}

/// Default `method` label for seat event stream frames
/// (`crates/codinghub-core/src/rpc_server.rs` stream loop).
pub(crate) fn default_seat_event_method() -> String {
    "seat.event".to_string()
}

/// Default `method` label for seat heartbeat stream frames
/// (`crates/codinghub-core/src/rpc_server.rs` stream loop).
pub(crate) fn default_seat_heartbeat_method() -> String {
    "seat.heartbeat".to_string()
}

/// Default `event` label for seat lag snapshot frames
/// (`crates/codinghub-core/src/rpc_server.rs` stream loop).
pub(crate) fn default_seat_snapshot_event() -> String {
    "seat.snapshot".to_string()
}

/// Herdr adapter health block inside `core.health`
/// (`crates/codinghub-core/src/rpc_server.rs:636-664`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HerdrHealthInfo {
    /// Whether the herdr adapter is connected.
    pub connected: bool,
    /// Timestamp (ms) of the last herdr event.
    pub last_event_ms: i64,
    /// Number of herdr reconnects so far.
    pub reconnects: u64,
    /// Herdr event sequence number.
    pub seq: u64,
    /// Number of terminals currently known.
    pub terminal_count: u64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `core.health` result (`crates/codinghub-core/src/rpc_server.rs:636-664`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CoreHealthResult {
    /// Always `true` on success.
    pub ok: bool,
    /// Core daemon pid.
    pub pid: u32,
    /// Core unix socket path.
    pub socket_path: String,
    /// Herdr adapter health block.
    pub herdr: HerdrHealthInfo,
    /// Active RPC method names, in wire order.
    pub methods: Vec<String>,
    /// Scripts directory of the running core.
    pub scripts_dir: String,
    /// Core version tag (`CORE_VERSION_TAG`).
    pub version: String,
    /// Core protocol version (`CORE_PROTOCOL_VERSION`).
    pub protocol_version: u32,
    /// Active capability names.
    pub capabilities: Vec<String>,
    /// Engine capabilities summary (engine-defined object).
    pub engines: Value,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Foreground process info attached to a terminal view when
/// `includeForeground` is set (`crates/codinghub-core/src/rpc_server.rs:1181-1222`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcForegroundInfo {
    /// Foreground process name (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<Value>>,
    /// Foreground argv.
    pub argv: Vec<String>,
    /// Foreground pid (may be explicit `null`).
    pub pid: Option<u32>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Enriched herdr terminal view returned by `hc.list` / `hc.get`
/// (`crates/codinghub-core/src/rpc_server.rs:666-849,1181-1222`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcTerminalView {
    /// Terminal address (`null` when unknown).
    pub address: Option<String>,
    /// Terminal name.
    pub name: Option<String>,
    /// Raw herdr terminal state.
    pub state: Option<String>,
    /// Terminal pid.
    pub pid: Option<u32>,
    /// Foreground pid (`fgPid`).
    pub fg_pid: Option<u32>,
    /// Terminal working directory.
    pub cwd: Option<String>,
    /// Raw herdr status object (may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<Option<Value>>,
    /// Status timestamp in ms (`statusMs`).
    pub status_ms: Option<i64>,
    /// Herdr turn marker (opaque, may be explicit `null`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub turn: Option<Option<Value>>,
    /// Herdr labels.
    pub labels: serde_json::Map<String, Value>,
    /// Effective seat state computed by the core.
    pub effective_state: String,
    /// Whether a watch self-report is armed (`watchArmed`).
    pub watch_armed: bool,
    /// Core seat-state record, present only with `includeCoreSeatState`
    /// (explicit `null` when no record matches).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub core_seat_state: Option<Option<SeatStateRecord>>,
    /// Raw agent string, present only with `includeForeground`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent: Option<Option<Value>>,
    /// Terminal title, present only with `includeForeground`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<Option<String>>,
    /// Foreground info, present only with `includeForeground`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub foreground: Option<Option<HcForegroundInfo>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `hc.list` params (`crates/codinghub-core/src/rpc_server.rs:666-672`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcListParams {
    /// Include non-live terminals.
    pub all: Option<bool>,
    /// Bypass the terminal snapshot cache.
    pub fresh: Option<bool>,
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Attach core seat-state records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_core_seat_state: Option<bool>,
    /// Attach foreground info.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_foreground: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `hc.list` result (`crates/codinghub-core/src/rpc_server.rs:737-745`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcListResult {
    /// Whether the terminal list came from the snapshot cache.
    pub from_cache: bool,
    /// Herdr event sequence at read time.
    pub seq: u64,
    /// Enriched terminal views.
    pub terminals: Vec<HcTerminalView>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `hc.get` params; the terminal may be addressed by `terminal`, `id` or
/// `address` (`crates/codinghub-core/src/rpc_server.rs:747-849`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcGetParams {
    /// Terminal name/address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Terminal id alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Terminal address alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Bypass the terminal snapshot cache.
    pub fresh: Option<bool>,
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Attach the core seat-state record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_core_seat_state: Option<bool>,
    /// Attach foreground info.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_foreground: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `hc.get` result (`crates/codinghub-core/src/rpc_server.rs:840-849`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HcGetResult {
    /// Whether the terminal came from the snapshot cache.
    pub from_cache: bool,
    /// The enriched terminal view.
    pub terminal: HcTerminalView,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `project.resolve` params (`crates/codinghub-core/src/resolver.rs:42-61`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectResolveParams {
    /// Explicit project root to resolve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// The `caller` object inside the `project.resolve` wire result
/// (`crates/codinghub-core/src/resolver.rs:212-257`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ResolvedCaller {
    /// Resolved role (host callers resolve as `human`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<String>>,
    /// Resolved seat name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<Option<String>>,
    /// Resolved roster position.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub position: Option<Option<String>>,
    /// Caller herdr terminal.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Whether the caller is inside herdr.
    pub in_hc: Option<bool>,
    /// Whether the terminal is present but unmapped to a roster seat.
    pub unmapped: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `project.resolve` result. Accepts both the wire shape
/// (`{projectRoot, via, caller}` from `to_rpc_value`) and the internal
/// resolver shape (`{ok, projectRoot, source, role, seat, ...}`) from
/// `crates/codinghub-core/src/resolver.rs:42-61,212-257`; every field is
/// optional so either shape round-trips without inventing keys.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectResolveResult {
    /// Internal-shape success flag (wire shape omits it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Resolved project root (explicit `null` when unresolved).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_root: Option<Option<String>>,
    /// Wire-shape resolution channel (`via`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// Internal-shape resolution source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Internal-shape resolved role.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<Option<String>>,
    /// Internal-shape resolved seat.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub seat: Option<Option<String>>,
    /// Internal-shape resolved position.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub position: Option<Option<String>>,
    /// Internal-shape caller terminal (`hcTerm`).
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_term: Option<Option<String>>,
    /// Internal-shape subcli marker (`isSubcli`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_subcli: Option<bool>,
    /// Internal-shape subcli job id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub subcli_job: Option<Option<String>>,
    /// Internal-shape subcli name.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub subcli_name: Option<Option<String>>,
    /// Failure reason when resolution did not succeed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Wire-shape caller object.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub caller: Option<Option<ResolvedCaller>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `who.list` params (`crates/codinghub-core/src/who.rs:94-99` call site,
/// `core/l3/methods.mjs` `validateWhoList`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhoListParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Runtime snapshot attached to a who member, matched from
/// `work/runtime/seat-runtime.json`
/// (`crates/codinghub-core/src/who.rs:94-99`); each scalar is a normalized
/// string or explicit `null`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhoMemberRuntime {
    /// Engine model.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Option<String>>,
    /// Thinking effort.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub effort: Option<Option<String>>,
    /// Runtime read timestamp.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub read_at: Option<Option<String>>,
    /// Native session id.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub native_id: Option<Option<String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// One roster member in the `who.list` result
/// (`crates/codinghub-core/src/who.rs:12-29`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhoMemberView {
    /// Roster position/role.
    pub role: String,
    /// Member name (unique identifier).
    pub name: String,
    /// Roster position column.
    pub position: String,
    /// Engine id.
    pub engine: Option<String>,
    /// Locked herdr terminal (`hcTerm`).
    pub hc_term: Option<String>,
    /// Native session id (`nativeId`).
    pub native_id: Option<String>,
    /// Seat home/account directory.
    pub home: Option<String>,
    /// Workspace/space label.
    pub space: Option<String>,
    /// Run ownership (`runOwner`).
    pub run_owner: String,
    /// Roster status column.
    pub status: Option<String>,
    /// Roster note column.
    pub note: String,
    /// Matched seat-runtime snapshot, or explicit `null`.
    pub runtime: Option<WhoMemberRuntime>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `who.list` result (`crates/codinghub-core/src/who.rs:31-45`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhoListResult {
    /// Project root the roster was read from.
    pub project_root: String,
    /// Resolution channel (`via`).
    pub via: String,
    /// Roster mode (`S`/`M`).
    pub mode: String,
    /// Whether full-access mode is on (`fullAccess`).
    pub full_access: bool,
    /// Verifier placement mode (`verifierMode`).
    pub verifier_mode: String,
    /// Roster members with runtime snapshots attached.
    pub members: Vec<WhoMemberView>,
    /// Live terminal views keyed by terminal address (`liveByTerm`).
    pub live_by_term: indexmap::IndexMap<String, Value>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

extensible_string_enum! {
    /// Ledger file categories for `ledger.read`
    /// (`crates/codinghub-core/src/ledger_read.rs:14-62`,
    /// `core/l2/ledger-read.mjs::LEDGER_CATEGORIES`). Unknown categories are
    /// preserved as `Other` instead of erroring, per the lossless rule.
    pub enum LedgerCategory {
        Tasks => "tasks",
        Log => "log",
        Decisions => "decisions",
        Gotchas => "gotchas",
        Issues => "issues",
        Params => "params",
        Experiments => "experiments",
        Research => "research",
        Roster => "roster"
    }
}

/// `ledger.read` params (`crates/codinghub-core/src/ledger_read.rs:14-62`
/// result-side contract, `core/l3/methods.mjs` `validateLedgerRead`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LedgerReadParams {
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Ledger category (unknown values preserved as `Other`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<LedgerCategory>,
    /// Selector: id `#`/`G-###`/heading or latest-row count, string or
    /// number (`optionalScalar`, `core/l3/methods.mjs:86`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<crate::common::ScalarValue>,
    /// Return only the latest N table rows (positive integer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<u64>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `ledger.read` result (`crates/codinghub-core/src/ledger_read.rs:36-45`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LedgerReadResult {
    /// Project root the ledger was read from.
    pub project_root: String,
    /// Ledger category name.
    pub category: String,
    /// Ledger file path relative to the project root.
    pub file: String,
    /// Applied selector, or explicit `null`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub selector: Option<Option<String>>,
    /// Applied latest-N limit, or explicit `null`.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub latest: Option<Option<u64>>,
    /// Rendered ledger output text.
    pub output: String,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Allowlisted `ops.exec` operations
/// (`crates/codinghub-core/src/ops_runner.rs:27-73`).
pub const ALLOWED_OPS: &[&str] = &[
    "subcli",
    "rotate",
    "revive",
    "watchdog",
    "watchdog-start",
    "watchdog-stop",
    "seat-env",
    "mail-admin",
    "decision",
];

/// `ops.exec` params (`crates/codinghub-core/src/ops_runner.rs:226-259`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpsExecParams {
    /// Operation name (one of [`ALLOWED_OPS`], preserved verbatim otherwise).
    pub op: String,
    /// Script arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Per-call timeout in ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Explicit project root override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Idempotency key for replay-safe execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `ops.exec` result (`crates/codinghub-core/src/ops_runner.rs:184-197`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OpsExecResult {
    /// Executed operation name.
    pub op: String,
    /// Child process exit code (`exitCode`).
    pub exit_code: i32,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Whether stdout was truncated (`stdoutTruncated`).
    pub stdout_truncated: bool,
    /// Whether stderr was truncated (`stderrTruncated`).
    pub stderr_truncated: bool,
    /// Whether the child timed out (`timedOut`).
    pub timed_out: bool,
    /// Whether this result was replayed from the idempotency store.
    #[serde(default)]
    pub replayed: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

extensible_string_enum! {
    /// Seat activity states reported by the seat state machine
    /// (`crates/codinghub-core/src/seat_state/mod.rs:46-100`). Unknown states
    /// are preserved as `Other` instead of erroring.
    pub enum SeatState {
        Offline => "offline",
        Working => "working",
        Done => "done",
        Idle => "idle",
        Blocked => "blocked",
        Error => "error",
        Unknown => "unknown"
    }
}

/// Per-terminal seat state record
/// (`crates/codinghub-core/src/seat_state/mod.rs:46-100`, all fields).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatStateRecord {
    /// Project root the seat belongs to.
    pub project_root: Option<String>,
    /// Seat (member) name.
    pub seat: Option<String>,
    /// Roster position.
    pub position: Option<String>,
    /// Terminal address key.
    pub terminal: Option<String>,
    /// Terminal display name.
    pub terminal_name: Option<String>,
    /// Engine id.
    pub engine: Option<String>,
    /// Native session id.
    pub native_id: Option<String>,
    /// Whether the terminal is live.
    pub terminal_live: bool,
    /// Computed seat state (unknown values preserved as `Other`).
    #[serde(default)]
    pub state: SeatState,
    /// Reason tags behind the computed state.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Whether the foreground process is busy.
    pub foreground_busy: bool,
    /// Whether mail may be delivered to this seat right now.
    pub mail_deliverable: bool,
    /// Blocker explanation when blocked.
    pub blocked_reason: Option<String>,
    /// Error detail when in error state.
    pub error_detail: Option<String>,
    /// Explanation when the state is unknown.
    pub unknown_reason: Option<String>,
    /// Raw herdr-side state string.
    pub herdr_raw_state: Option<String>,
    /// Herdr record ids backing this terminal.
    #[serde(default)]
    pub herdr_record_ids: Vec<String>,
    /// Whether a watch self-report is armed.
    pub watch_armed: bool,
    /// Running subcli children count.
    pub running_subclis: u32,
    /// Running native subagents count.
    pub running_native_subagents: u32,
    /// Running background commands count.
    pub running_bg_commands: u32,
    /// Unattributed pids count/list size source.
    #[serde(default)]
    pub unattributed_pids: Vec<u32>,
    /// State-since timestamp (ms).
    pub state_since_ms: i64,
    /// Last stopped timestamp (ms), or explicit `null`.
    pub last_stopped_at_ms: Option<i64>,
    /// Record update timestamp (ms).
    pub updated_at_ms: i64,
    /// Probe tier that produced this record.
    pub probe_tier: String,
    /// Whether a decision is needed from the user.
    pub needs_decision: bool,
    /// Decision question text when `needsDecision`.
    pub decision_question: Option<String>,
    /// Transcript evidence flag (local-only, never serialized).
    #[serde(skip)]
    pub has_transcript_evidence: bool,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.state.list` params (`crates/codinghub-core/src/rpc_server.rs:969-975`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatStateListParams {
    /// Project-root filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Force a fresh tick before reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.state.list` / initial-subscribe snapshot result:
/// `{baselineReady, seq, seats, records, byTerminal, updatedAtMs}`
/// (`crates/codinghub-core/src/seat_state/mod.rs:1879-1910`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatStateListResult {
    /// Whether the first full baseline scan has completed.
    pub baseline_ready: bool,
    /// Monotonic seat-event sequence.
    pub seq: u64,
    /// Seat records (sorted by terminal).
    #[serde(default)]
    pub seats: Vec<SeatStateRecord>,
    /// Same records under the `records` alias key.
    #[serde(default)]
    pub records: Vec<SeatStateRecord>,
    /// Records keyed by terminal address (`byTerminal`).
    #[serde(default)]
    pub by_terminal: indexmap::IndexMap<String, SeatStateRecord>,
    /// Snapshot generation timestamp (ms).
    pub updated_at_ms: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.state.get` params; at least one of `seat` / `terminal`
/// (`crates/codinghub-core/src/rpc_server.rs:977-1000`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatStateGetParams {
    /// Project-root filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Seat (member) name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Terminal address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// Terminal address alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Force a fresh tick before reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.state.get` result: the record under both `seat` and `record` keys
/// (`crates/codinghub-core/src/rpc_server.rs:1001-1005`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatStateGetResult {
    /// The matched record (`seat` key).
    pub seat: SeatStateRecord,
    /// The same matched record (`record` key).
    pub record: SeatStateRecord,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.events.subscribe` params
/// (`crates/codinghub-core/src/rpc_server.rs:443-455`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEventsSubscribeParams {
    /// Project-root filter for streamed events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// Parameters of a `seat.event` stream frame
/// (`crates/codinghub-core/src/rpc_server.rs:512-528`): the changed record
/// travels under the `seat` key.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEventFrameParams {
    /// Event sequence number.
    pub seq: u64,
    /// Event kind (e.g. upsert).
    pub kind: String,
    /// Previous state, or explicit `null` on first sight.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub prev_state: Option<Option<SeatState>>,
    /// Current state after the event.
    #[serde(default)]
    pub curr_state: SeatState,
    /// The changed seat record (`seat` key; internal frames call it `record`).
    #[serde(default, alias = "record")]
    pub seat: SeatStateRecord,
    /// Emission timestamp (ms).
    pub emitted_at_ms: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.event` stream frame envelope
/// (`crates/codinghub-core/src/rpc_server.rs:512-540`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatEventFrame {
    /// Protocol version (defaults to 1).
    #[serde(default = "default_v")]
    pub v: u32,
    /// Frame method label (`seat.event`).
    #[serde(default = "default_seat_event_method")]
    pub method: String,
    /// Event parameters.
    pub params: SeatEventFrameParams,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Default for SeatEventFrame {
    fn default() -> Self {
        Self {
            v: default_v(),
            method: default_seat_event_method(),
            params: SeatEventFrameParams::default(),
            extra: ExtraFields::new(),
        }
    }
}

/// Parameters of a `seat.heartbeat` stream frame
/// (`crates/codinghub-core/src/rpc_server.rs:490-500`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatHeartbeatFrameParams {
    /// Current seat-event sequence.
    pub seq: u64,
    /// Heartbeat timestamp (ms).
    pub ts: i64,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// `seat.heartbeat` stream frame envelope
/// (`crates/codinghub-core/src/rpc_server.rs:490-500`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatHeartbeatFrame {
    /// Protocol version (defaults to 1).
    #[serde(default = "default_v")]
    pub v: u32,
    /// Frame method label (`seat.heartbeat`).
    #[serde(default = "default_seat_heartbeat_method")]
    pub method: String,
    /// Heartbeat parameters.
    pub params: SeatHeartbeatFrameParams,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Default for SeatHeartbeatFrame {
    fn default() -> Self {
        Self {
            v: default_v(),
            method: default_seat_heartbeat_method(),
            params: SeatHeartbeatFrameParams::default(),
            extra: ExtraFields::new(),
        }
    }
}

/// Lagged-consumer snapshot frame. Unlike the other stream frames this one
/// uses the `{event, data}` envelope instead of `{method, params}`
/// (`crates/codinghub-core/src/rpc_server.rs:529-540`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SeatLagSnapshotFrame {
    /// Protocol version (defaults to 1).
    #[serde(default = "default_v")]
    pub v: u32,
    /// Frame event label (`seat.snapshot`).
    #[serde(default = "default_seat_snapshot_event")]
    pub event: String,
    /// Fresh full snapshot payload.
    pub data: SeatStateListResult,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl Default for SeatLagSnapshotFrame {
    fn default() -> Self {
        Self {
            v: default_v(),
            event: default_seat_snapshot_event(),
            data: SeatStateListResult::default(),
            extra: ExtraFields::new(),
        }
    }
}
