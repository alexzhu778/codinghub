//! Core interface contracts, transport abstractions, and injectable host traits for `ovis-session-core`.
//!
//! Aligned directly with `codinghub-ovisd/src/{state,session_hub,herdr_stream}.rs` so the
//! daemon can swap in [`crate::SessionCore`] without redefining transport, sink, or HTTP types.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use ovis_conv_aux::pane_model::ModelControl;
use ovis_herdr_client::PaneProcessInfo;
use ovis_pane_state::types::SessionSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Boxed `Send` future matching `codinghub-ovisd/src/state.rs`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Exact 20 RPC methods exported by real `herdr-core` (`hc-api.generated.ts` & `herdr_stream.rs`).
pub const STRICT_HERDR_METHODS: [&str; 20] = [
    "doc.get",
    "doc.set",
    "events.subscribe",
    "hello",
    "machine.exec",
    "machine.list",
    "server.restart",
    "server.status",
    "terminal.attach",
    "terminal.get",
    "terminal.interrupt",
    "terminal.keys",
    "terminal.kill",
    "terminal.label",
    "terminal.list",
    "terminal.put",
    "terminal.read",
    "terminal.rm",
    "terminal.run",
    "terminal.send",
];

/// Returns `true` iff `method` is one of the 20 real `herdr-core` RPC methods.
#[must_use]
pub fn is_strict_herdr_method(method: &str) -> bool {
    STRICT_HERDR_METHODS.contains(&method)
}

/// 12 retained dedicated engines plus the `gemini` exception (D-083).
pub const RETAINED_ENGINES: [&str; 13] = [
    "agy", "claude", "codex", "copilot", "devin", "grok", "kimi", "muse", "omp", "opencode", "pi",
    "zcode", "gemini",
];

/// 10 pruned engines excluded from this assembly (D-083).
pub const EXCLUDED_ENGINES: [&str; 10] = [
    "omo-holder",
    "gjc",
    "hermes",
    "kiro",
    "letta",
    "dsh-tui",
    "cmd",
    "droid",
    "qwen",
    "prime-agent",
];

/// Returns `true` iff `engine` is retained under D-083 (12 dedicated + `gemini`).
#[must_use]
pub fn is_retained_engine(engine: &str) -> bool {
    RETAINED_ENGINES.contains(&engine)
}

/// Stream of server-pushed events from `herdr-core`.
pub struct HerdrEventStream {
    pub rx: mpsc::Receiver<Value>,
}

/// Options for attaching a live PTY byte stream to a `herdr-core` pane.
#[derive(Debug, Clone, Default)]
pub struct PtyAttachOpts {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub read_only: bool,
}

/// Control messages written toward an attached PTY stream.
#[derive(Debug, Clone)]
pub enum PtyInbound {
    Data(Bytes),
    Resize { cols: u16, rows: u16 },
    Detach,
}

/// Bidirectional handle for an attached `herdr-core` pane PTY stream.
pub struct PtyStreamHandle {
    pub output_rx: mpsc::Receiver<Bytes>,
    pub input_tx: mpsc::Sender<PtyInbound>,
}

/// Abstract transport to `herdr-core` (real UDS or sandbox fake `herdr-core`).
pub trait HerdrTransport: Send + Sync {
    /// Invoke a JSON-RPC 2.0 method against `herdr-core` (must be in [`STRICT_HERDR_METHODS`]).
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;

    /// Return the configured/discovered `herdr-core` socket path if known.
    fn socket_path(&self) -> Option<PathBuf>;

    /// Subscribe to `herdr-core` server event stream.
    fn subscribe_events(&self) -> BoxFuture<'_, Result<HerdrEventStream>>;

    /// Open a bidirectional live PTY attach stream for the specified pane.
    fn attach_pane(
        &self,
        pane_id: &str,
        opts: PtyAttachOpts,
    ) -> BoxFuture<'_, Result<PtyStreamHandle>>;

    /// Write raw bytes to `pane_id`'s PTY stream (`FRAME_DATA` / `FRAME_AUTOMATIC_INPUT`)
    /// without invoking `terminal.send` (which pastes and presses Enter).
    fn write_pane_raw(
        &self,
        pane_id: &str,
        bytes: Bytes,
        _automatic: bool,
    ) -> BoxFuture<'_, Result<()>> {
        let pane = pane_id.to_string();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Box::pin(async move {
            let _ = self
                .call("terminal.send", json!({ "terminal": pane, "text": text }))
                .await?;
            Ok(())
        })
    }
}

/// Opaque connected client identifier supplied by the outer connection manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientId(pub u64);

/// Connection metadata provided when a client is registered with `SessionCore`.
#[derive(Debug, Clone, Default)]
pub struct ClientMeta {
    pub connection_id: String,
    pub device_id: Option<String>,
    pub read_only: bool,
    pub bridge: bool,
    pub open: bool,
    pub recheck_ms: Option<u64>,
    pub surface: Option<String>,
    pub ingress: Option<String>,
}

/// Outbound frame emitted toward a client sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundFrame {
    Text(String),
    Binary(Bytes),
    Close { code: u16, reason: String },
}

/// Result of attempting a non-blocking send to a [`ClientSink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    Backpressured,
    Closed,
}

/// Non-blocking write handle for one client connection.
pub trait ClientSink: Send + Sync {
    fn try_send(&self, frame: OutboundFrame) -> SendOutcome;
    fn buffered_bytes(&self) -> usize;
    fn close(&self, code: u16, reason: &str);
}

/// Structured HTTP response preserving status code, headers, and body bytes.
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl HttpReply {
    /// Builds a JSON response with `Content-Type: application/json; charset=utf-8` and `Cache-Control: no-store`.
    #[must_use]
    pub fn json<T: Serialize>(status: StatusCode, value: &T) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let body = Bytes::from(serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()));
        Self {
            status,
            headers,
            body,
        }
    }

    /// Builds a canonical Ovis API error payload `{ "error": { "code", "message" } }`.
    #[must_use]
    pub fn api_error(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self::json(
            status,
            &json!({
                "error": {
                    "code": code,
                    "message": message.into(),
                }
            }),
        )
    }

    /// Converts into an `axum::response::Response`.
    #[must_use]
    pub fn into_response(self) -> Response {
        let mut builder = Response::builder().status(self.status);
        for (k, v) in &self.headers {
            builder = builder.header(k, v);
        }
        builder
            .body(Body::from(self.body))
            .unwrap_or_else(|_| Response::new(Body::empty()))
    }
}

/// Injectable clock for deterministic offline testing.
pub trait SessionClock: Send + Sync {
    /// Wall-clock milliseconds since UNIX epoch.
    fn now_ms(&self) -> u64;

    /// Monotonic elapsed milliseconds.
    fn elapsed_ms(&self) -> u64;

    /// Asynchronous sleep of `ms` milliseconds.
    fn sleep_ms(&self, ms: u64) -> BoxFuture<'_, ()>;
}

/// Production wall/monotonic clock backed by `SystemTime` and `tokio::time`.
#[derive(Debug, Clone)]
pub struct SystemClock {
    origin: std::time::Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl SessionClock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn sleep_ms(&self, ms: u64) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        })
    }
}

/// Injectable filesystem for `SeenStore`, transcript reads, and state persistence.
pub trait SessionFs: Send + Sync {
    fn read_to_string(&self, path: &Path) -> std::io::Result<String>;
    fn write_atomic(&self, path: &Path, content: &str, backup_damaged: bool)
    -> std::io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
}

/// Real OS filesystem implementation using POSIX `libc::O_*` atomic temp-file writes.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealSessionFs;

impl SessionFs for RealSessionFs {
    fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn write_atomic(
        &self,
        path: &Path,
        content: &str,
        backup_damaged: bool,
    ) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if backup_damaged && path.exists() {
            let damaged = PathBuf::from(format!("{}.damaged", path.display()));
            let _ = std::fs::copy(path, &damaged);
        }
        let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), uuid::Uuid::new_v4()));
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, content)?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Injectable process probe for pane process trees and Copilot/Codex live detection.
pub trait ProcessProbe: Send + Sync {
    /// Returns foreground/descendant process info for `pane_id`, if known.
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo>;

    /// Returns whether a Copilot UI process on `pane_id` is actively processing.
    fn copilot_processing(&self, _pane_id: &str) -> Option<bool> {
        None
    }
}

/// Default no-op process probe for offline environments without live OS process inspection.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullProcessProbe;

impl ProcessProbe for NullProcessProbe {
    fn pane_process_info(&self, _pane_id: &str) -> Option<PaneProcessInfo> {
        None
    }
}

/// Snapshot of a connected ACP child managed by [`AcpHost`].
#[derive(Debug, Clone)]
pub struct AcpChildView {
    pub id: String,
    pub terminal: String,
    pub harness: String,
    pub connected: bool,
    pub session: Option<String>,
    pub hold_generation: Option<i64>,
}

/// Children spawned by a parent pane (`POST /api/pane/turn/cancel-children`).
#[derive(Debug, Clone, Default)]
pub struct AcpChildrenSnapshot {
    pub ready: Vec<AcpChildView>,
    pub opening: Vec<String>,
}

/// Injectable ACP child host for `/api/pane/turn/*`, ACP prompt cards, and ACP model controls.
pub trait AcpHost: Send + Sync {
    fn for_pane(&self, pane_id: &str) -> Option<AcpChildView>;

    fn children_of(&self, pane_id: &str) -> BoxFuture<'_, Result<AcpChildrenSnapshot>>;

    fn hold(&self, pane_id: &str, session_id: &str) -> BoxFuture<'_, Result<i64>>;

    fn release(
        &self,
        pane_id: &str,
        session_id: &str,
        generation: i64,
    ) -> BoxFuture<'_, Result<Value>>;

    /// Optional model control for an ACP-managed pane.
    fn model_control(&self, _pane_id: &str) -> Option<Box<dyn ModelControl + Send + Sync>> {
        None
    }
}

/// Result of taking a browser tab in [`BrowserHost::take`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserTakeOutcome {
    Taken,
    Busy,
    Gone,
}

/// Result of forwarding a [`crate::browser_control::BrowserInput`] event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserInputOutcome {
    NotHeld,
    Applied { copied: Option<String> },
}

/// Injectable host for the PC's agent browser (`server/core/browser-control.ts`).
pub trait BrowserHost: Send + Sync {
    fn take(&self, tab: &str, holder: ClientId) -> BoxFuture<'_, BrowserTakeOutcome>;

    fn give(&self, tab: &str, holder: ClientId) -> BoxFuture<'_, ()>;

    fn leave(&self, holder: ClientId);

    fn input(
        &self,
        tab: &str,
        holder: ClientId,
        input: Value,
    ) -> BoxFuture<'_, Result<BrowserInputOutcome>>;
}

/// Cursor for `fap-events` subscriptions (`after: { epoch, seq }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FapCursor {
    pub epoch: String,
    pub seq: i64,
}

/// Injectable host for FAP event streaming (`server/core/fap-events.ts`).
pub trait FapEventsHost: Send + Sync {
    fn subscribe(
        &self,
        device_id: &str,
        after: Option<FapCursor>,
    ) -> BoxFuture<'_, Result<mpsc::Receiver<Value>>>;
}

/// Injectable host for conversation snapshots / model control when backed by external stores.
pub trait ConversationHost: Send + Sync {
    fn terminal_model_control(
        &self,
        _pane_id: &str,
    ) -> BoxFuture<'_, Option<Box<dyn ModelControl + Send + Sync>>> {
        Box::pin(async { None })
    }

    fn terminal_model_reason(&self, _pane_id: &str) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }

    fn on_snapshot_refreshed(&self, _snapshot: &SessionSnapshot) {}
}

/// Immutable configuration for [`crate::SessionCore`].
#[derive(Debug, Clone)]
pub struct SessionCoreConfig {
    pub pc_id: String,
    pub state_dir: PathBuf,
    pub approvals_dir: PathBuf,
    pub codex_home: Option<PathBuf>,
    pub opencode_state_dir: Option<PathBuf>,
    pub herdr_config_path: Option<PathBuf>,
    pub paste_dir: Option<String>,
    pub typed_settle_ms: u64,
    pub key_settle_ms: u64,
    pub submit_deadline_ms: u64,
    pub submit_delay_ms: u64,
    pub draft_clear_wait_ms: u64,
    pub draft_clear_poll_ms: u64,
    pub prompt_poll_ms: u64,
    /// Timeout for acquiring per-pane async write locks (`pane_locks`) before returning HTTP 408.
    pub pane_lock_timeout: Duration,
    /// Per-call timeout for `herdr` RPCs inside `SyncHerdrBridge` so a wedged pane never stalls others.
    pub herdr_call_timeout: Duration,
    /// Short cooldown window after a per-pane `herdr` read RPC timeout before retrying that pane.
    pub herdr_circuit_cooldown: Duration,
    /// Timeout for enqueuing a command into the bounded actor channel before returning 503 `overloaded` (S25).
    pub actor_send_timeout: Duration,
    pub env_overrides: HashMap<String, String>,
}

impl Default for SessionCoreConfig {
    fn default() -> Self {
        Self {
            pc_id: "local".to_owned(),
            state_dir: PathBuf::from("state"),
            approvals_dir: PathBuf::from("approvals"),
            codex_home: None,
            opencode_state_dir: None,
            herdr_config_path: None,
            paste_dir: None,
            typed_settle_ms: 40,
            key_settle_ms: 40,
            submit_deadline_ms: 15_000,
            submit_delay_ms: 120,
            draft_clear_wait_ms: 500,
            draft_clear_poll_ms: 25,
            prompt_poll_ms: 500,
            pane_lock_timeout: Duration::from_secs(30),
            herdr_call_timeout: Duration::from_millis(1_500),
            herdr_circuit_cooldown: Duration::from_millis(2_000),
            actor_send_timeout: Duration::from_millis(500),
            env_overrides: HashMap::new(),
        }
    }
}

/// Helper to wrap an error when a non-existent `herdr-core` RPC method is attempted.
#[must_use]
pub fn unsupported_herdr_method_error(method: &str) -> anyhow::Error {
    anyhow!("RPC method `{method}` is not in STRICT_HERDR_METHODS (20 real herdr-core methods)")
}

/// Type alias for a shared `SessionClock`.
pub type SharedClock = Arc<dyn SessionClock>;
/// Type alias for a shared `SessionFs`.
pub type SharedFs = Arc<dyn SessionFs>;
/// Type alias for a shared `ProcessProbe`.
pub type SharedProcessProbe = Arc<dyn ProcessProbe>;
