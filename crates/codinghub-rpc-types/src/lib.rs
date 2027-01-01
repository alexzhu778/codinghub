//! CodingHub core RPC protocol types (Stage 185).
//!
//! Lossless serde DTOs for the core NDJSON RPC envelope, the Stage 184
//! native methods, and the Stage 185 mail / gate / lifecycle / subcli /
//! portal surfaces. Ground truth: `crates/codinghub-core` (baseline
//! `4678645e9cc3bd22d54d1966ff28d15eeb71d97e`), the JS L2/L3 layers under
//! `core/`, `scripts/*.mjs`, `initializer/src/server.mjs`, and the real
//! on-disk files under `work/mail/**`, `work/runtime/**`,
//! `work/subcli/jobs/**` and `work/status/mail-stuck.json`.
//!
//! Losslessness rules enforced throughout:
//! - unknown enum strings (mail types, states, trigger kinds, ...) are
//!   preserved verbatim instead of erroring;
//! - unknown object fields land in the flattened `extra` bag, in order;
//! - optional fields use `double_option` to distinguish absent keys from
//!   explicit `null` from present values.

pub mod caller;
pub mod common;
pub mod core;
pub mod error;
pub mod gate;
pub mod lifecycle;
pub mod mail;
pub mod portal;
pub mod runtime_dir;
pub mod subcli;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Core RPC protocol version (`crates/codinghub-core/src/lib.rs:17`).
pub const CORE_PROTOCOL_VERSION: u32 = 1;

/// Core version tag for this wave (Stage 185; Stage 184 shipped `"1B"` in
/// `crates/codinghub-core/src/lib.rs:18`).
pub const CORE_VERSION_TAG: &str = "1C";

/// Maximum NDJSON request/response frame size in bytes (1 MiB stream cap;
/// `crates/codinghub-core/src/rpc_server.rs` stream handling).
pub const MAX_NDJSON_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum concurrent `seat.events.subscribe` stream subscribers
/// (`crates/codinghub-core/src/rpc_server.rs` subscriber accounting).
pub const MAX_STREAM_SUBSCRIBERS: usize = 64;

/// Maximum per-subscriber pending write buffer in bytes
/// (`crates/codinghub-core/src/rpc_server.rs` `enqueue_stream_frame`).
pub const MAX_STREAM_WRITE_BUFFER_BYTES: usize = 256 * 1024;

/// Seat-event stream heartbeat interval in ms
/// (`crates/codinghub-core/src/rpc_server.rs` `STREAM_HEARTBEAT_MS`).
pub const STREAM_HEARTBEAT_MS: u64 = 15_000;

/// All 69 core RPC methods of Stage 185 (design §3.1's 55 items plus
/// `ops.exec` restored by erratum 3, plus the 11 CLI-parity methods added
/// under `C1400`, plus `mail.state` and `mail.systemNow` added under
/// `C1459`), grouped as: base+read-only (10), mail & coordination-number
/// (14), gate (3), lifecycle (24), decision (3), subcli (15).
pub const CORE_RPC_METHODS: &[&str] = &[
    // Base & read-only (10)
    "core.health",
    "hc.list",
    "hc.get",
    "project.resolve",
    "who.list",
    "ledger.read",
    "ops.exec",
    "seat.state.list",
    "seat.state.get",
    "seat.events.subscribe",
    // Mail & coordination-number allocation (14)
    "coord.nextId",
    "mail.send",
    "mail.read",
    "mail.inbox",
    "mail.state",
    "mail.systemNow",
    "mail.admin.list",
    "mail.admin.retry",
    "mail.admin.requeue",
    "mail.admin.dead",
    "mail.admin.clearStash",
    "mail.admin.manualSend",
    "mail.admin.recall",
    "mail.admin.copied",
    // Dialogue lock (3)
    "gate.list",
    "gate.events.subscribe",
    "gate.reportHumanInput",
    // Lifecycle (24)
    "schedule.list",
    "schedule.upsert",
    "schedule.delete",
    "schedule.toggle",
    "schedule.runNow",
    "watchdog.status",
    "watchdog.tick",
    "watchdog.start",
    "watchdog.stop",
    "watchdog.alerts",
    "seat.revive",
    "seat.env",
    "rotate.capabilities",
    "rotate.settingsGet",
    "rotate.settingsSave",
    "rotate.settingsReset",
    "rotate.active",
    "rotate.search",
    "rotate.prepare",
    "rotate.exec",
    "rotate.complete",
    "rotate.cancel",
    "rotate.force",
    "rotate.adopt",
    // Decision ledger (3)
    "decision.nextId",
    "decision.append",
    "decision.amend",
    // Subcli (15)
    "subcli.spawn",
    "subcli.run",
    "subcli.status",
    "subcli.resume",
    "subcli.cancel",
    "subcli.merge",
    "subcli.discard",
    "subcli.rollback",
    "subcli.reap",
    "subcli.kickoff",
    "subcli.adopt",
    "subcli.worktree",
    "subcli.worktrees",
    "subcli.attachInfo",
    "subcli.gc",
];

/// High-privilege write methods requiring a verified live caller (§3.1
/// write surface plus `ops.exec` and `C1400` additions: `mail.read`,
/// `mail.admin.requeue`, `watchdog.start/stop`, `seat.env`, and
/// `subcli.{cancel,reap,kickoff,adopt,worktree}`). Read-only methods
/// (`mail.inbox`, `mail.state`, `rotate.search`, `subcli.attachInfo`) are excluded.
pub const HIGH_PRIV_WRITE_METHODS: &[&str] = &[
    "ops.exec",
    "coord.nextId",
    "mail.send",
    "mail.read",
    "mail.systemNow",
    "mail.admin.retry",
    "mail.admin.requeue",
    "mail.admin.dead",
    "mail.admin.clearStash",
    "mail.admin.manualSend",
    "mail.admin.recall",
    "mail.admin.copied",
    "gate.reportHumanInput",
    "schedule.upsert",
    "schedule.delete",
    "schedule.toggle",
    "schedule.runNow",
    "watchdog.tick",
    "watchdog.start",
    "watchdog.stop",
    "seat.revive",
    "seat.env",
    "rotate.settingsSave",
    "rotate.settingsReset",
    "rotate.prepare",
    "rotate.exec",
    "rotate.complete",
    "rotate.cancel",
    "rotate.force",
    "rotate.adopt",
    "decision.nextId",
    "decision.append",
    "decision.amend",
    "subcli.spawn",
    "subcli.run",
    "subcli.resume",
    "subcli.cancel",
    "subcli.merge",
    "subcli.discard",
    "subcli.rollback",
    "subcli.reap",
    "subcli.kickoff",
    "subcli.adopt",
    "subcli.worktree",
    "subcli.gc",
];

/// RPC caller identity block (`crates/codinghub-core/src/resolver.rs:10-30`
/// `CallerContext`). The terminal id accepts the `hcTerminalId` wire key
/// plus the `hcTermId` / `hcTerm` aliases.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RpcCaller {
    /// Caller process pid (verified alive for high-privilege writes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Caller working directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Caller herdr terminal id (`hcTerminalId`; aliases `hcTermId`, `hcTerm`).
    #[serde(
        rename = "hcTerminalId",
        alias = "hcTermId",
        alias = "hcTerm",
        skip_serializing_if = "Option::is_none"
    )]
    pub hc_terminal_id: Option<String>,
    /// Caller-claimed project root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    /// Caller seat name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Owning subcli job when called from a subcli pane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subcli_job: Option<String>,
    /// Owning subcli config name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subcli_name: Option<String>,
    /// Caller language (`zh`/`en` after normalization).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    /// Caller environment overrides (string map).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<indexmap::IndexMap<String, String>>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

/// NDJSON RPC request envelope (`crates/codinghub-core/src/rpc_server.rs`
/// request handling): `{v, id, method, caller, idempotencyKey, timeoutMs,
/// params}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest<P = Value> {
    /// Protocol version (defaults to 1 when absent).
    #[serde(default = "core::default_v")]
    pub v: u32,
    /// Request id (number or string, echoed back verbatim).
    #[serde(default)]
    pub id: Value,
    /// RPC method name.
    #[serde(default)]
    pub method: String,
    /// Caller identity block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<RpcCaller>,
    /// Idempotency key for replay-safe execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Per-call timeout in ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Method params (object for all current methods).
    #[serde(default)]
    pub params: P,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl<P> Default for RpcRequest<P>
where
    P: Default,
{
    fn default() -> Self {
        Self {
            v: core::default_v(),
            id: Value::Null,
            method: String::new(),
            caller: None,
            idempotency_key: None,
            timeout_ms: None,
            params: P::default(),
            extra: ExtraFields::new(),
        }
    }
}

impl<P> fmt::Display for RpcRequest<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.method, self.id)
    }
}

/// NDJSON RPC response envelope (`crates/codinghub-core/src/rpc_server.rs`
/// `ok_response`/error responses): `{v, id, ok, result?, error?, replayed?}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse<R = Value> {
    /// Protocol version (defaults to 1 when absent).
    #[serde(default = "core::default_v")]
    pub v: u32,
    /// Echoed request id.
    #[serde(default)]
    pub id: Value,
    /// Whether the call succeeded.
    #[serde(default)]
    pub ok: bool,
    /// Success payload (absent on errors).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<R>,
    /// Structured error (absent on success).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<CoreRpcError>,
    /// Whether the payload was replayed from the idempotency store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed: Option<bool>,
    /// Unknown fields preserved verbatim.
    #[serde(flatten)]
    pub extra: ExtraFields,
}

impl<R> Default for RpcResponse<R>
where
    R: Default,
{
    fn default() -> Self {
        Self {
            v: core::default_v(),
            id: Value::Null,
            ok: false,
            result: None,
            error: None,
            replayed: None,
            extra: ExtraFields::new(),
        }
    }
}

impl<R> RpcResponse<R> {
    /// Builds a success envelope carrying `result` for request `id`.
    pub fn ok(id: Value, result: R) -> Self {
        Self {
            v: core::default_v(),
            id,
            ok: true,
            result: Some(result),
            error: None,
            replayed: None,
            extra: ExtraFields::new(),
        }
    }

    /// Builds an error envelope carrying `error` for request `id`.
    pub fn err(id: Value, error: CoreRpcError) -> Self {
        Self {
            v: core::default_v(),
            id,
            ok: false,
            result: None,
            error: Some(error),
            replayed: None,
            extra: ExtraFields::new(),
        }
    }
}

pub use caller::*;
pub use common::{ExtraFields, ScalarValue, SignedValue, TimestampValue};
pub use core::*;
pub use error::{CoreRpcError, codes, exit_code_for_code};
pub use gate::*;
pub use lifecycle::*;
pub use mail::*;
pub use portal::*;
pub use subcli::*;
