//! Track B (`supervisor2`) SessionHub for `codinghub-ovisd`.
//!
//! Covers the non-016 runtime core with 1:1 upstream Ovis (`server/core/{socket,terminals,connections,server-core}.ts`)
//! parity by reusing the already-ported Ovis Rust crates:
//! - `client_snapshot(for_browser)`: `ovis-herdr-layout::snapshot::build_snapshot` + `ovis-config-readers::herdr_sidebar::snapshot_without_hidden_tokens`
//! - Connection registration & frame routing: `ovis-core-connections::connections`
//! - Terminal attach / output replay / slow-connection backpressure (`output-recovering` before hard-limit close):
//!   `ovis-terminal-flow::{output_window, attach_output}` + `ovis-core-terminals` + `HerdrTransport::attach_pane`
//! - Conversation HTTP read (`ETag` / `304` / `503 conversation_read_pending`) & WS push (`conversation-watch` /
//!   `conversation-changed` / `conversation-delta` with `OUTPUT_LOW_BYTES` dirty-preview resync):
//!   `ovis-conv-dispatcher` + `ovis-conv-normalize` + `ovis-conv-pagination`
//!
//! Pending-input (`submit` / `pending-action`), composer input state, and status-hub judgment await Spark `016`
//! (`ovis-core-pending-status`) and return explicit `not_implemented` responses rather than placeholders.

use crate::attach_filter::{Utf8StreamDecoder, ASK_DISPLAY, CLEAR_JOINER_HISTORY, FOCUS_ON};
use crate::codex_binding::{CodexBindingCache, CODEX_LIVE_SESSION_LABEL};
use crate::conv_runtime::{
    build_scrollback_conversation, dispatch_conversation_image, dispatch_conversation_search,
    dispatch_pane_conversation, dispatch_pane_conversation_with_binding_cached,
    dispatch_pane_summary_entry, dispatch_tool_output, now_iso_ms, watched_pane_signature,
};
use crate::session_core_bridge::{
    build_production_session_core, convert_core_reply, ClientSinkBridge, LiveProcessProbeBridge,
};
use crate::socket_guard::{bind_unix_socket_safely, UnixSocketGuard};
use crate::state::{
    BackendConfig, BlockingPool, HerdrTransport, PtyAttachOpts, PtyInbound, PtyStreamHandle,
};
use anyhow::{anyhow, Result};
use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use indexmap::{IndexMap, IndexSet};
use ovis_approvals_hub::{SocketAction, SocketId, INITIAL_TIMEOUT_MS};
use ovis_session_core::{
    ClientId as CoreClientId, ClientMeta as CoreClientMeta, HttpRequest as CoreHttpRequest,
    SessionCore,
};
use ovis_config_readers::herdr_sidebar::{
    snapshot_without_hidden_tokens, HerdrSidebarConfig, SessionSnapshot as SidebarSnapshot,
};
use ovis_conv_dispatcher::{ConvDispatcherError, ConversationWatchRequest, MAX_DETACHED_WATCHES};
use ovis_conv_normalize::{
    ConversationPage, ConversationSource, ConversationTurn, RecognizedConversation, TurnRole,
};
use ovis_conv_pagination::ConversationDeltaMessage;
use ovis_core_connections::connections::{
    presence_of, ClientRole, LARGE_REPLY_BYTES, OUTPUT_HARD_BYTES, OUTPUT_LOW_BYTES,
    OUTPUT_STALLED_CLOSE_CODE,
};
use ovis_core_terminals::{is_valid_receipt_resume_id, valid_geometry};
use ovis_herdr_layout::snapshot::{build_snapshot, SnapshotOptions, LAYOUT_DOC};
use ovis_herdr_layout::types::HcTerminal;
use ovis_pane_io_helpers::paste::{
    pasted_image, store_pasted_image, PasteEnv, PastedImageOptions, MAX_IMAGE_BYTES,
};
use ovis_terminal_flow::attach_output::AttachReverseVideo;
use ovis_terminal_flow::output_window::{
    wire_bytes, OutputVerdict, OutputWindow, ReplayBuffer,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Maximum per-connection socket backpressure budget matching `socket.ts:180`.
pub const BACKPRESSURE_HARD_LIMIT: usize = OUTPUT_HARD_BYTES + LARGE_REPLY_BYTES;

/// Default replay buffer size per shared pane attachment (256 KiB).
const REPLAY_BUFFER_BYTES: usize = 256 * 1024;

/// W0-7 (I-414): bounded relookup/reattach window after a kept pane's PTY stream ends.
const PTY_RECOVERY_WINDOW: Duration = Duration::from_secs(5);
/// W0-7 (I-414): backoff between recovery attach attempts (the last entry repeats).
const PTY_RECOVERY_BACKOFF_MS: [u64; 4] = [100, 200, 400, 500];
/// W0-7 (I-414): per-RPC timeout for `terminal.attach` / `terminal.get` inside recovery.
const PTY_RECOVERY_RPC_TIMEOUT: Duration = Duration::from_millis(1500);
/// Short TTL for reusing a pane's last successful `terminal.read` result across chat polls.
const CODEX_SCREEN_CACHE_TTL: Duration = Duration::from_millis(500);

/// Upstream `SERVER_FEATURES` (`server/core/socket.ts:14`).
const SERVER_FEATURES: &[&str] = &[
    "submit",
    "pending-input",
    "pending-hold",
    "secret-input",
    "input-ready",
    "take-over",
    "watch",
    "conversation-watch",
    "ping",
    "terminal-insert",
    "agent-only",
    "input-receipt",
    "conversation-search",
    "conversation-watch-detached",
    "prompt-watch",
    "secret-prompts-2",
    "secret-prompts-3",
    "fap-events",
];

const INVALID_WATCH_MSG: &str = "pane_id must be a pane's id: a string of at most 256 characters that is not blank, holds no control character and does not begin with a hyphen";

const OVIS_LAYOUT_DOC: &str = "ovis-layout";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientId(pub u64);

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ClientMeta {
    pub connection_id: String,
    pub read_only: bool,
    pub bridge: bool,
    pub machine_events: bool,
    pub surface: Option<String>,
    pub ingress: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum OutboundFrame {
    Text(String),
    Binary(Bytes),
    Close { code: u16, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum SendOutcome {
    Sent,
    Backpressured,
    Closed,
}

/// Non-blocking write handle for one WebSocket connection.
pub trait ClientSink: Send + Sync {
    fn try_send(&self, frame: OutboundFrame) -> SendOutcome;
    fn buffered_bytes(&self) -> usize;
    fn close(&self, code: u16, reason: &str);
}

/// Structured HTTP response preserving status code, headers (`ETag`/`Cache-Control`/`Retry-After`),
/// and raw body bytes (JSON or `image/*`).
#[derive(Debug, Clone)]
pub struct HttpReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl HttpReply {
    pub fn json<T: Serialize>(status: StatusCode, value: &T) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
        let body = Bytes::from(serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()));
        Self {
            status,
            headers,
            body,
        }
    }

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

    #[allow(dead_code)]
    pub fn not_implemented(feature: &str) -> Self {
        Self::api_error(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            format!("{feature} awaits Spark 016 / next Track B slice"),
        )
    }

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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConversationQuery {
    pub before: Option<String>,
    pub since: Option<String>,
    pub from: Option<String>,
    pub history_id: Option<String>,
    pub prompts: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ToolOutputQuery {
    #[serde(alias = "ref")]
    pub tool_ref: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SearchQuery {
    pub q: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ImageQuery {
    #[serde(alias = "ref")]
    pub image_ref: Option<String>,
}

#[derive(Debug, Clone)]
struct ClientAttachClaim {
    keep_size: bool,
    visible_cards: bool,
    #[allow(dead_code)]
    receipt_resume_id: Option<String>,
}

struct ConnectedClient {
    meta: ClientMeta,
    sink: Arc<dyn ClientSink>,
    role: ClientRole,
    closing: bool,
    present: bool,
    attached: IndexMap<String, ClientAttachClaim>,
    output_windows: HashMap<String, OutputWindow>,
    /// Tracks panes for which `output-recovering` has already been emitted during the current stall episode.
    output_recovering_sent: HashSet<String>,
    /// Attached `conversation-watch` pane IDs.
    conversation_interests: HashSet<String>,
    /// Detached `conversation-watch` pane IDs (capped at `MAX_DETACHED_WATCHES`).
    conversation_watches: HashSet<String>,
    /// Panes whose live `conversation-delta` stream dropped a frame under backpressure and need resync.
    dirty_previews: HashSet<String>,
    #[allow(dead_code)]
    prompt_watches: HashSet<String>,
}

impl ConnectedClient {
    fn follows_conversation(&self, pane_id: &str) -> bool {
        !self.closing
            && ((self.attached.contains_key(pane_id)
                && self.conversation_interests.contains(pane_id))
                || self.conversation_watches.contains(pane_id))
    }
}

struct SharedAttachment {
    cols: u16,
    rows: u16,
    recovering: bool,
    clients: IndexSet<ClientId>,
    replay: ReplayBuffer,
    reverse_video: AttachReverseVideo,
    input_tx: mpsc::Sender<PtyInbound>,
    reader_task: Option<JoinHandle<()>>,
    /// W0-7 (I-414): monotonic generation of the active PTY reader stream. A reader whose
    /// generation no longer matches was replaced (take-over / reattach) and its EOF is ignored.
    stream_generation: u64,
    /// W0-7 (I-414): true while a bounded recovery task owns reconnecting this pane. Physically
    /// separate from `recovering` (which belongs to slow-connection output backpressure).
    pty_reattaching: bool,
    /// W0-7 (I-414): handle to the single active recovery task; aborted on every teardown path.
    recovery_task: Option<JoinHandle<()>>,
}

/// W0-7 (I-414): timing knobs for bounded reattach recovery (tests override the defaults).
#[derive(Debug, Clone, Copy)]
struct PtyRecoveryLimits {
    window: Duration,
    backoff_ms: &'static [u64],
    rpc_timeout: Duration,
}

impl Default for PtyRecoveryLimits {
    fn default() -> Self {
        Self {
            window: PTY_RECOVERY_WINDOW,
            backoff_ms: &PTY_RECOVERY_BACKOFF_MS,
            rpc_timeout: PTY_RECOVERY_RPC_TIMEOUT,
        }
    }
}

enum HubSocketCmd {
    WriteAndClose(String),
    Destroy,
}

struct HubInner {
    stopped: bool,
    next_client_id: u64,
    next_stream_id: u64,
    clients: HashMap<ClientId, ConnectedClient>,
    attachments: HashMap<String, SharedAttachment>,
    conversation_monitors: HashMap<String, usize>,
    watched_signatures: HashMap<String, String>,
    herdr_lifetime: Option<String>,
    tick_task: Option<JoinHandle<()>>,
    watch_task: Option<JoinHandle<()>>,
    events_task: Option<JoinHandle<()>>,
    snapshot_broadcast_inflight: bool,
    snapshot_broadcast_dirty: bool,
}

impl HubInner {
    fn new() -> Self {
        Self {
            stopped: false,
            next_client_id: 1,
            next_stream_id: 1,
            clients: HashMap::new(),
            attachments: HashMap::new(),
            conversation_monitors: HashMap::new(),
            watched_signatures: HashMap::new(),
            herdr_lifetime: None,
            tick_task: None,
            watch_task: None,
            events_task: None,
            snapshot_broadcast_inflight: false,
            snapshot_broadcast_dirty: false,
        }
    }

    fn alloc_stream_id(&mut self) -> String {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.saturating_add(1);
        format!("stream-{id}")
    }

    fn recompute_conversation_monitor(&mut self, pane_id: &str) {
        let followed = self
            .clients
            .values()
            .any(|c| c.follows_conversation(pane_id));
        if followed {
            self.conversation_monitors.insert(pane_id.to_string(), 1);
        } else {
            self.conversation_monitors.remove(pane_id);
            for client in self.clients.values_mut() {
                client.dirty_previews.remove(pane_id);
            }
        }
    }
}

/// Core session hub owning WS clients, shared PTY attachments, backpressure, conversation push,
/// and delegating domain logic (approvals, pending queue/leases, status, input, model, turn, seen)
/// to [`ovis_session_core::SessionCore`].
///
/// Lock discipline: `inner` (`std::sync::Mutex`) is NEVER held across `.await`.
pub struct SessionHub {
    config: Arc<BackendConfig>,
    herdr: Arc<dyn HerdrTransport>,
    blocking: BlockingPool,
    sidebar_config: Option<HerdrSidebarConfig>,
    process_probe: Arc<LiveProcessProbeBridge>,
    core: Mutex<Option<Arc<SessionCore>>>,
    hub_sockets: Arc<Mutex<HashMap<SocketId, mpsc::Sender<HubSocketCmd>>>>,
    hub_listener: Mutex<Option<(JoinHandle<()>, UnixSocketGuard)>>,
    approvals_startup_error: Mutex<Option<String>>,
    inner: Arc<Mutex<HubInner>>,
    recovery: PtyRecoveryLimits,
    codex_binding_cache: Arc<CodexBindingCache>,
    codex_pane_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    codex_screen_cache: Mutex<HashMap<String, (Instant, String)>>,
}

impl SessionHub {
    pub fn new(
        config: Arc<BackendConfig>,
        herdr: Arc<dyn HerdrTransport>,
        blocking: BlockingPool,
    ) -> Arc<Self> {
        Self::new_with_recovery(config, herdr, blocking, PtyRecoveryLimits::default())
    }

    fn new_with_recovery(
        config: Arc<BackendConfig>,
        herdr: Arc<dyn HerdrTransport>,
        blocking: BlockingPool,
        recovery: PtyRecoveryLimits,
    ) -> Arc<Self> {
        let sidebar_config = config
            .herdr_config_path
            .as_ref()
            .map(HerdrSidebarConfig::with_default_poll);
        Arc::new(Self {
            config,
            herdr,
            blocking,
            sidebar_config,
            process_probe: LiveProcessProbeBridge::new(),
            core: Mutex::new(None),
            hub_sockets: Arc::new(Mutex::new(HashMap::new())),
            hub_listener: Mutex::new(None),
            approvals_startup_error: Mutex::new(None),
            inner: Arc::new(Mutex::new(HubInner::new())),
            recovery,
            codex_binding_cache: Arc::new(CodexBindingCache::new()),
            codex_pane_locks: Mutex::new(HashMap::new()),
            codex_screen_cache: Mutex::new(HashMap::new()),
        })
    }

    /// Reports the real startup/listening health of the unified approvals hub (S22/S23).
    pub fn approvals_health(&self) -> Value {
        let listening = self
            .hub_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let error = self
            .approvals_startup_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        json!({
            "ok": listening && error.is_none(),
            "listening": listening,
            "error": error,
        })
    }

    /// Forgets a closed pane in the single unified `SessionCore` approval hub & Codex servers,
    /// immediately flushing any release actions back to waiting `hub.sock` hooks (M34).
    pub async fn forget_pane(&self, pane_id: &str) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut att) = guard.attachments.remove(pane_id) {
                if let Some(h) = att.recovery_task.take() {
                    h.abort();
                }
                if let Some(h) = att.reader_task.take() {
                    h.abort();
                }
            }
            guard.conversation_monitors.remove(pane_id);
            self.codex_screen_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(pane_id);
            self.codex_pane_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(pane_id);
            for client in guard.clients.values_mut() {
                client.attached.shift_remove(pane_id);
                client.output_windows.remove(pane_id);
                client.output_recovering_sent.remove(pane_id);
                client.conversation_interests.remove(pane_id);
                client.conversation_watches.remove(pane_id);
                client.dirty_previews.remove(pane_id);
                client.prompt_watches.remove(pane_id);
            }
        }
        ovis_conv_dispatcher::forget_pane_transcript_state(pane_id);
        let core = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(core) = core {
            let actions = core.hub_forget(pane_id.to_string()).await;
            if !actions.is_empty() {
                let core_holder = Arc::new(Mutex::new(Some(Arc::clone(&core))));
                dispatch_hub_socket_actions(&self.hub_sockets, &core_holder, actions);
            }
            core.codex_forget(pane_id.to_string()).await;
            core.hook_context_changed(pane_id).await;
        }
    }

    /// Prepares approval hook launch arguments using the single unified `SessionCore` hub (M34).
    pub async fn prepare_launch_args(
        &self,
        kind: &str,
        pane_id: &str,
        args: Option<Vec<String>>,
        version: Option<String>,
        cwd: Option<std::path::PathBuf>,
    ) -> Option<Vec<String>> {
        let _ = std::fs::create_dir_all(&self.config.approvals_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &self.config.approvals_dir,
                std::fs::Permissions::from_mode(0o700),
            );
        }
        let core = self.ensure_core().ok()?;
        core.hub_prepare_launch_args(kind.to_string(), pane_id.to_string(), args, version, cwd)
            .await
    }

    /// Prepares a per-pane Codex app-server launcher using the single unified `SessionCore` (M34).
    pub async fn codex_launch(
        &self,
        pane_id: &str,
        args: Option<Vec<String>>,
        version: Option<String>,
    ) -> Option<(std::path::PathBuf, u64)> {
        let codex_dir = self.config.approvals_dir.join("codex");
        let _ = std::fs::create_dir_all(&codex_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &self.config.approvals_dir,
                std::fs::Permissions::from_mode(0o700),
            );
            let _ = std::fs::set_permissions(&codex_dir, std::fs::Permissions::from_mode(0o700));
        }
        let core = self.ensure_core().ok()?;
        core.codex_launch(pane_id.to_string(), args, version).await
    }

    /// Queues a workspace/tab create `first_message` through `SessionCore`'s `PendingController` (M36).
    /// Never writes blindly to a shell; waits until the launched agent is in foreground and ready.
    pub async fn queue_first_message(
        &self,
        pane_id: &str,
        raw: &str,
        kind: &str,
        requester: Option<String>,
        launched_pid: Option<i64>,
    ) -> std::result::Result<Value, (String, String)> {
        let core = self
            .ensure_core()
            .map_err(|e| ("session_core_unavailable".to_string(), e.to_string()))?;
        match core
            .queue_first_message(
                pane_id.to_string(),
                raw.to_string(),
                kind.to_string(),
                requester,
                launched_pid,
            )
            .await
        {
            Ok(msg) => Ok(serde_json::to_value(&msg).unwrap_or_else(|_| json!({ "id": msg.id }))),
            Err(err) => {
                let fault = err.to_fault(None);
                Err((fault.code, fault.message))
            }
        }
    }

    fn ensure_core(&self) -> Result<Arc<SessionCore>> {
        if let Some(existing) = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(existing);
        }
        let hub_sockets_for_sink = Arc::clone(&self.hub_sockets);
        let core_holder: Arc<Mutex<Option<Arc<SessionCore>>>> = Arc::new(Mutex::new(None));
        let core_holder_for_sink = Arc::clone(&core_holder);
        let action_sink = Arc::new(move |actions: Vec<SocketAction>| {
            dispatch_hub_socket_actions(&hub_sockets_for_sink, &core_holder_for_sink, actions);
        });
        let built = build_production_session_core(
            &self.config,
            Arc::clone(&self.herdr),
            Arc::clone(&self.process_probe),
            Some(action_sink),
        )?;
        *core_holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&built));
        let mut slot = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref() {
            Ok(Arc::clone(existing))
        } else {
            *slot = Some(Arc::clone(&built));
            Ok(built)
        }
    }

    fn bind_hub_socket_if_needed(
        self: &Arc<Self>,
        sock_path: &std::path::Path,
        core: &Arc<SessionCore>,
    ) -> Result<()> {
        let already = self
            .hub_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if already {
            return Ok(());
        }
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let (listener, guard) = bind_unix_socket_safely(sock_path)?;
        let hub_sockets = Arc::clone(&self.hub_sockets);
        let core_clone = Arc::clone(core);
        let core_holder: Arc<Mutex<Option<Arc<SessionCore>>>> =
            Arc::new(Mutex::new(Some(Arc::clone(core))));
        let task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let Some(sid) = core_clone.hub_accept_connection().await else {
                    drop(stream);
                    continue;
                };
                let (mut reader, mut writer) = stream.into_split();
                let (tx, mut rx) = mpsc::channel::<HubSocketCmd>(16);
                hub_sockets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(sid, tx);
                tokio::spawn(async move {
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            HubSocketCmd::WriteAndClose(payload) => {
                                let _ = writer.write_all(payload.as_bytes()).await;
                                let _ = writer.flush().await;
                                let _ = writer.shutdown().await;
                                break;
                            }
                            HubSocketCmd::Destroy => {
                                let _ = writer.shutdown().await;
                                break;
                            }
                        }
                    }
                });
                let c_read = Arc::clone(&core_clone);
                let socks_read = Arc::clone(&hub_sockets);
                let holder_read = Arc::clone(&core_holder);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut got_first = false;
                    loop {
                        let res = if !got_first {
                            match tokio::time::timeout(
                                Duration::from_millis(INITIAL_TIMEOUT_MS),
                                reader.read(&mut buf),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => {
                                    let acts = c_read.hub_on_socket_initial_timeout(sid).await;
                                    dispatch_hub_socket_actions(&socks_read, &holder_read, acts);
                                    break;
                                }
                            }
                        } else {
                            reader.read(&mut buf).await
                        };
                        match res {
                            Ok(0) | Err(_) => {
                                let acts = c_read.hub_on_socket_close(sid).await;
                                dispatch_hub_socket_actions(&socks_read, &holder_read, acts);
                                break;
                            }
                            Ok(n) => {
                                got_first = true;
                                let acts = c_read.hub_on_socket_data(sid, buf[..n].to_vec()).await;
                                let closed = acts.iter().any(|a| {
                                    matches!(
                                        a,
                                        SocketAction::WriteAndClose { socket_id, .. }
                                            | SocketAction::Destroy { socket_id }
                                            if *socket_id == sid
                                    )
                                });
                                dispatch_hub_socket_actions(&socks_read, &holder_read, acts);
                                if closed {
                                    break;
                                }
                            }
                        }
                    }
                    socks_read
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&sid);
                });
            }
        });
        *self.hub_listener.lock().unwrap_or_else(|e| e.into_inner()) = Some((task, guard));
        Ok(())
    }

    /// Starts background 100ms output-reconcile ticker, `SessionCore` domain actor, and `herdr-core` event listener.
    /// Zero proactive writes to `herdr-core` or Ovis directories.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        let core = self.ensure_core()?;
        core.start();
        if let Some((resumed_addr, resumed)) = core.hub_resume().await
            && resumed
        {
            debug!(addr = %resumed_addr, "resumed existing approvals hub state");
        }
        match core.hub_ensure_listening().await {
            Ok(addr) => match self.bind_hub_socket_if_needed(std::path::Path::new(&addr), &core) {
                Ok(()) => {
                    *self
                        .approvals_startup_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                }
                Err(err) => {
                    let msg = format!("failed to bind approvals hub.sock at {addr}: {err}");
                    tracing::error!(error = %err, addr = %addr, "approvals hub socket bind failed");
                    *self
                        .approvals_startup_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(msg);
                }
            },
            Err(err) => {
                let msg = format!("failed to initialize approvals hub listener: {err}");
                tracing::error!(error = %err, "approvals hub ensure_listening failed");
                *self
                    .approvals_startup_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(msg);
            }
        }
        let already_running = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped || guard.tick_task.is_some()
        };
        if already_running {
            return Ok(());
        }

        let hub_tick = Arc::clone(self);
        let tick_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if hub_tick.is_stopped() {
                    break;
                }
                hub_tick.reconcile_all_outputs(now_ms());
            }
        });

        let hub_events = Arc::clone(self);
        let events_handle = tokio::spawn(async move {
            match hub_events.herdr.subscribe_events().await {
                Ok(mut stream) => {
                    while let Some(ev) = stream.rx.recv().await {
                        if hub_events.is_stopped() {
                            break;
                        }
                        hub_events.handle_herdr_event(ev);
                    }
                }
                Err(err) => {
                    debug!(error = %err, "herdr-core event stream unavailable at startup (standalone mode)");
                }
            }
        });

        let hub_watch = Arc::clone(self);
        let watch_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if hub_watch.is_stopped() {
                    break;
                }
                hub_watch.poll_watched_conversations().await;
            }
        });

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped {
            tick_handle.abort();
            watch_handle.abort();
            events_handle.abort();
        } else {
            guard.tick_task = Some(tick_handle);
            guard.watch_task = Some(watch_handle);
            guard.events_task = Some(events_handle);
        }
        Ok(())
    }

    /// Stops the hub, stops `SessionCore` (flushing pending unsent notices), tears down all attachments,
    /// closes `hub.sock`, and closes connected clients.
    pub async fn stop(&self) {
        if let Some(core) = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            core.stop().await;
        }
        if let Some((task, _guard)) = self
            .hub_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
        let (detaches, reader_tasks, tick_task, watch_task, events_task, sinks) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            let tick_task = guard.tick_task.take();
            let watch_task = guard.watch_task.take();
            let events_task = guard.events_task.take();
            let mut detaches = Vec::new();
            let mut reader_tasks = Vec::new();
            for (_, mut att) in guard.attachments.drain() {
                detaches.push(att.input_tx);
                if let Some(h) = att.reader_task.take() {
                    reader_tasks.push(h);
                }
                if let Some(h) = att.recovery_task.take() {
                    reader_tasks.push(h);
                }
            }
            guard.conversation_monitors.clear();
            guard.watched_signatures.clear();
            let mut sinks = Vec::new();
            for (_, mut client) in guard.clients.drain() {
                client.closing = true;
                sinks.push(client.sink);
            }
            (detaches, reader_tasks, tick_task, watch_task, events_task, sinks)
        };

        if let Some(h) = tick_task {
            h.abort();
        }
        if let Some(h) = watch_task {
            h.abort();
        }
        if let Some(h) = events_task {
            h.abort();
        }
        for h in reader_tasks {
            h.abort();
        }
        for tx in detaches {
            let _ = tx.try_send(PtyInbound::Detach);
        }
        for sink in sinks {
            sink.close(1001, "server stopping");
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).stopped
    }

    /// Builds the authoritative session snapshot from `herdr-core` using `ovis-herdr-layout::build_snapshot`,
    /// and strips hidden sidebar tokens via `ovis-config-readers::snapshot_without_hidden_tokens` when
    /// `for_browser` is `true`.
    pub async fn client_snapshot(&self, for_browser: bool) -> Result<Value> {
        let hello = self.herdr.call("hello", json!({})).await?;
        let version = hello
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("0.1.23")
            .to_string();
        if let Some(gen_id) = hello
            .get("generation")
            .and_then(Value::as_u64)
            .map(|g| g.to_string())
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.herdr_lifetime = Some(gen_id);
        }

        let list_val = self.herdr.call("terminal.list", json!({})).await?;
        let terminals = parse_hc_terminals(&list_val);

        let layout_doc = self
            .herdr
            .call("doc.get", json!({ "name": LAYOUT_DOC }))
            .await
            .ok()
            .and_then(|v| v.get("value").cloned().or(Some(v)));
        let ovis_doc = self
            .herdr
            .call("doc.get", json!({ "name": OVIS_LAYOUT_DOC }))
            .await
            .ok()
            .and_then(|v| v.get("value").cloned().or(Some(v)));

        let snapshot = build_snapshot(
            &terminals,
            layout_doc.as_ref(),
            &version,
            SnapshotOptions {
                ovis_doc: ovis_doc.as_ref(),
                ..SnapshotOptions::default()
            },
        );
        let mut value = serde_json::to_value(&snapshot)?;
        if for_browser {
            if let Some(sidebar) = &self.sidebar_config {
                let layout = sidebar.get();
                if let Ok(sidebar_snap) = serde_json::from_value::<SidebarSnapshot>(value.clone()) {
                    let filtered = snapshot_without_hidden_tokens(layout.as_ref(), &sidebar_snap);
                    if let Ok(filtered_val) = serde_json::to_value(filtered) {
                        value = filtered_val;
                    }
                }
            }
        }
        apply_agy_watch_idle_correction(&mut value);
        Ok(value)
    }

    /// Registers a new WS client, emits `features`, then asynchronously fetches & emits `snapshot`
    /// (`socket.ts:187-203`). Never holds `inner` across `.await`.
    pub async fn open_client(
        &self,
        meta: ClientMeta,
        sink: Arc<dyn ClientSink>,
    ) -> Result<ClientId> {
        let core_meta = CoreClientMeta {
            connection_id: meta.connection_id.clone(),
            device_id: None,
            read_only: meta.read_only,
            bridge: meta.bridge,
            open: true,
            recheck_ms: None,
            surface: meta.surface.clone(),
            ingress: meta.ingress.clone(),
        };
        let (client_id, features_frame, for_browser, connection_id, features_list) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return Err(anyhow!("session hub stopped"));
            }
            let id = ClientId(guard.next_client_id);
            guard.next_client_id = guard.next_client_id.saturating_add(1);
            let role = if meta.read_only {
                ClientRole::Observe
            } else {
                ClientRole::Interact
            };
            let features = features_of(&meta);
            let features_frame = build_features_frame(
                &meta,
                &features,
                guard.herdr_lifetime.as_deref(),
                &self.config.boot_id,
            );
            let for_browser = !meta.bridge;
            let connection_id = meta.connection_id.clone();
            guard.clients.insert(
                id,
                ConnectedClient {
                    meta,
                    sink: Arc::clone(&sink),
                    role,
                    closing: false,
                    present: false,
                    attached: IndexMap::new(),
                    output_windows: HashMap::new(),
                    output_recovering_sent: HashSet::new(),
                    conversation_interests: HashSet::new(),
                    conversation_watches: HashSet::new(),
                    dirty_previews: HashSet::new(),
                    prompt_watches: HashSet::new(),
                },
            );
            (id, features_frame, for_browser, connection_id, features)
        };

        if let Ok(core) = self.ensure_core() {
            core.register_client(
                CoreClientId(client_id.0),
                core_meta,
                Arc::new(ClientSinkBridge(Arc::clone(&sink))),
            );
        }

        send_json(&*sink, &features_frame);

        match self.client_snapshot(for_browser).await {
            Ok(snapshot) => {
                // Re-check client still open after async snapshot fetch.
                let still_open = {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .clients
                        .get(&client_id)
                        .is_some_and(|c| !c.closing)
                };
                if still_open {
                    send_json(
                        &*sink,
                        &json!({
                            "type": "snapshot",
                            "snapshot": snapshot,
                            "features": features_list,
                            "connection": connection_id,
                        }),
                    );
                }
            }
            Err(err) => {
                send_json(
                    &*sink,
                    &json!({
                        "type": "error",
                        "operation": "session.snapshot",
                        "code": "snapshot_failed",
                        "message": err.to_string(),
                    }),
                );
            }
        }

        Ok(client_id)
    }

    /// Handles an incoming WebSocket message from `id` (`socket.ts:205-248`).
    pub async fn on_client_message(
        self: &Arc<Self>,
        id: ClientId,
        raw: Bytes,
        _is_binary: bool,
    ) {
        let sink = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return;
            }
            match guard.clients.get(&id) {
                Some(c) if !c.closing => Arc::clone(&c.sink),
                _ => return,
            }
        };

        let text = match std::str::from_utf8(&raw) {
            Ok(s) => s,
            Err(_) => {
                send_error(&*sink, "invalid_json", "message must be JSON", None);
                return;
            }
        };

        if let Some(active) = presence_of(text) {
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = guard.clients.get_mut(&id) {
                    c.present = active;
                }
            }
            if let Ok(core) = self.ensure_core() {
                core.set_client_present(CoreClientId(id.0), active);
            }
            return;
        }

        let msg: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => {
                send_error(&*sink, "invalid_json", "message must be JSON", None);
                return;
            }
        };

        let Some(msg_type) = msg.get("type").and_then(Value::as_str) else {
            return;
        };

        match msg_type {
            "notice-seen" => {}
            "ping" => self.handle_ping(&*sink, &msg),
            "role" => self.handle_role(id, &*sink, &msg).await,
            "watch" => self.handle_watch(&*sink, &msg),
            "unwatch" => self.handle_unwatch(&*sink, &msg),
            "machine-events" => self.handle_machine_events(&*sink, &msg),
            "attach" => self.handle_attach(id, &*sink, &msg).await,
            "take-over" => self.handle_take_over(id, &*sink, &msg).await,
            "detach" => self.handle_detach(id, &msg).await,
            "resize" => self.handle_resize(id, &*sink, &msg).await,
            "release-size" => self.handle_release_size(id, &msg),
            "pty-ack" => self.handle_pty_ack(id, &msg),
            "conversation-watch" => self.handle_conversation_watch(id, &*sink, &msg),
            "submit"
            | "pending-action"
            | "input"
            | "keys"
            | "insert"
            | "secret"
            | "prompt-watch"
            | "notice-answer"
            | "browser-take"
            | "browser-release"
            | "browser-open"
            | "browser-close"
            | "browser-input"
            | "browser-control"
            | "fap-events"
            | "fap-events-stop" => {
                let is_ro = {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .clients
                        .get(&id)
                        .is_some_and(|c| c.meta.read_only || c.role != ClientRole::Interact)
                };
                if is_ro && matches!(msg_type, "input" | "submit") {
                    let req_id = msg.get("id").cloned();
                    let pane_id = msg.get("pane_id").and_then(Value::as_str);
                    if msg_type == "input" {
                        send_error(
                            &*sink,
                            "read_only",
                            "observe/read-only connection cannot send input",
                            pane_id,
                        );
                        if let Some(rid) = req_id {
                            send_json(
                                &*sink,
                                &json!({
                                    "type": "input-result",
                                    "id": rid,
                                    "ok": false,
                                    "error": { "code": "read_only", "message": "observe/read-only connection cannot send input" },
                                }),
                            );
                        }
                    } else if let Some(rid) = req_id {
                        send_json(
                            &*sink,
                            &json!({
                                "type": "submit-result",
                                "id": rid,
                                "ok": false,
                                "error": { "code": "read_only", "message": "observe/read-only connection cannot submit" },
                            }),
                        );
                    } else {
                        send_error(
                            &*sink,
                            "read_only",
                            "observe/read-only connection cannot submit",
                            pane_id,
                        );
                    }
                    return;
                }
                if let Ok(core) = self.ensure_core() {
                    core.handle_client_request(CoreClientId(id.0), text).await;
                    if msg_type == "submit" {
                        let core_poll = Arc::clone(&core);
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            core_poll.tick_once().await;
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// Invoked when the WS write pump drains its outbound buffer (`socket.ts:182-186`).
    pub fn on_client_drain(&self, id: ClientId) {
        let pane_ids: Vec<String> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .clients
                .get(&id)
                .map(|c| c.attached.keys().cloned().collect())
                .unwrap_or_default()
        };
        let now = now_ms();
        for pane_id in pane_ids {
            self.reconcile_output(&pane_id, now);
        }
    }

    /// Closes and cleans up `id`, releasing all pane attachments and conversation watches.
    pub fn close_client(&self, id: ClientId, _close_code: u16) {
        self.end_client(id, None);
    }

    /// Migrates attachments, output windows, and conversation watches when Track A moves a pane (`server-core.ts:107`).
    pub fn on_pane_moved(&self, from: &str, to: &str) {
        if from == to {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(att) = guard.attachments.remove(from) {
            guard.attachments.insert(to.to_string(), att);
        }
        if let Some(count) = guard.conversation_monitors.remove(from) {
            guard.conversation_monitors.insert(to.to_string(), count);
        }
        for client in guard.clients.values_mut() {
            if let Some(claim) = client.attached.shift_remove(from) {
                client.attached.insert(to.to_string(), claim);
            }
            if let Some(win) = client.output_windows.remove(from) {
                client.output_windows.insert(to.to_string(), win);
            }
            if client.output_recovering_sent.remove(from) {
                client.output_recovering_sent.insert(to.to_string());
            }
            if client.conversation_interests.remove(from) {
                client.conversation_interests.insert(to.to_string());
            }
            if client.conversation_watches.remove(from) {
                client.conversation_watches.insert(to.to_string());
            }
            if client.dirty_previews.remove(from) {
                client.dirty_previews.insert(to.to_string());
            }
            if client.prompt_watches.remove(from) {
                client.prompt_watches.insert(to.to_string());
            }
        }
        drop(guard);
        if let Some(core) = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let from_s = from.to_string();
            let to_s = to.to_string();
            tokio::spawn(async move {
                core.pane_moved(&from_s, &to_s).await;
            });
        }
    }

    /// Broadcasts `conversation-changed` exclusively to clients following `pane_id` (`terminals.ts:74-78`).
    pub fn notify_conversation(&self, pane_id: &str, signature: &str) {
        let targets: Vec<Arc<dyn ClientSink>> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .clients
                .values()
                .filter(|c| c.follows_conversation(pane_id))
                .map(|c| Arc::clone(&c.sink))
                .collect()
        };
        let frame = json!({
            "type": "conversation-changed",
            "pane_id": pane_id,
            "signature": signature,
        });
        for sink in targets {
            send_json(&*sink, &frame);
        }
    }

    /// Polls watched panes for transcript changes and emits `conversation-changed` (`conversation-watch`).
    async fn poll_watched_conversations(&self) {
        let watched: Vec<String> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped || guard.conversation_monitors.is_empty() {
                return;
            }
            guard.conversation_monitors.keys().cloned().collect()
        };
        let Ok(term_list) = self.herdr.call("terminal.list", json!({})).await else {
            return;
        };
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let watched_clone = watched.clone();
        let term_list_for_sigs = term_list.clone();
        let herdr_socket_for_sigs = herdr_socket.clone();
        let Ok(sigs) = self
            .blocking
            .run(move || {
                let mut out = Vec::with_capacity(watched_clone.len());
                for pid in watched_clone {
                    let sig = watched_pane_signature(
                        herdr_socket_for_sigs.clone(),
                        &term_list_for_sigs,
                        &pid,
                    );
                    out.push((pid, sig));
                }
                out
            })
            .await
        else {
            return;
        };

        let mut changed = Vec::new();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for (pid, sig_opt) in sigs {
                let next_sig = sig_opt.unwrap_or_else(|| "__absent__".to_string());
                match guard.watched_signatures.get(&pid) {
                    Some(prev) if prev == &next_sig => {}
                    Some(_) => {
                        guard.watched_signatures.insert(pid.clone(), next_sig.clone());
                        if next_sig != "__absent__" {
                            changed.push((pid, next_sig));
                        }
                    }
                    None => {
                        // Record initial baseline (including "__absent__" so the first transcript
                        // creation on a brand-new session triggers `conversation-changed`!).
                        guard.watched_signatures.insert(pid, next_sig);
                    }
                }
            }
        }
        let agy_prefix = format!("{}:", ConversationSource::AgyTranscript.as_str());
        let mut agy_changed = Vec::new();
        for (pid, sig) in changed {
            if sig.starts_with(&agy_prefix) {
                agy_changed.push(pid.clone());
            }
            self.notify_conversation(&pid, &sig);
        }
        if agy_changed.is_empty() {
            return;
        }
        let page = ConversationPage::default();
        for pid in agy_changed {
            let socket = herdr_socket.clone();
            let list_val = term_list.clone();
            let pid_for_conv = pid.clone();
            let page_for_conv = page.clone();
            let Ok(Ok(recognized)) = self
                .blocking
                .run(move || {
                    dispatch_pane_conversation(socket, &list_val, &pid_for_conv, &page_for_conv)
                })
                .await
            else {
                continue;
            };
            self.reconcile_agy_conversation(&pid, &recognized).await;
        }
    }

    /// Reconciles uncertain Agy send-now bubbles once the matching user turn is present in
    /// Agy's transcript.
    async fn reconcile_agy_conversation(
        &self,
        pane_id: &str,
        recognized: &RecognizedConversation,
    ) {
        if recognized.source != ConversationSource::AgyTranscript.as_str() {
            return;
        }
        let user_messages = agy_user_messages(&recognized.turns);
        if user_messages.is_empty() {
            return;
        }
        let Ok(core) = self.ensure_core() else {
            return;
        };
        core.reconcile_agy_deliveries(pane_id.to_owned(), user_messages)
            .await;
    }

    /// Coalesced live snapshot broadcast to all connected WS clients when `herdr-core` emits
    /// terminal status / lifecycle / layout events (drives working blue dots, Stop button, etc.).
    fn schedule_snapshot_broadcast(self: &Arc<Self>) {
        let should_spawn = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped || guard.clients.is_empty() {
                return;
            }
            if guard.snapshot_broadcast_inflight {
                guard.snapshot_broadcast_dirty = true;
                false
            } else {
                guard.snapshot_broadcast_inflight = true;
                guard.snapshot_broadcast_dirty = false;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if hub.is_stopped() {
                    break;
                }
                let targets: Vec<(bool, Vec<String>, String, Arc<dyn ClientSink>)> = {
                    let guard = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .clients
                        .values()
                        .filter(|c| !c.closing)
                        .map(|c| {
                            let for_browser = !c.meta.bridge;
                            let features = features_of(&c.meta);
                            let connection_id = c.meta.connection_id.clone();
                            (for_browser, features, connection_id, Arc::clone(&c.sink))
                        })
                        .collect()
                };
                if targets.is_empty() {
                    let mut guard = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.snapshot_broadcast_inflight = false;
                    guard.snapshot_broadcast_dirty = false;
                    break;
                }
                let need_browser = targets.iter().any(|(b, _, _, _)| *b);
                let need_raw = targets.iter().any(|(b, _, _, _)| !*b);
                let browser_snap = if need_browser {
                    hub.client_snapshot(true).await.ok()
                } else {
                    None
                };
                let raw_snap = if need_raw {
                    hub.client_snapshot(false).await.ok()
                } else {
                    None
                };
                for (for_browser, features, connection_id, sink) in targets {
                    let snap_opt = if for_browser {
                        browser_snap.as_ref()
                    } else {
                        raw_snap.as_ref()
                    };
                    if let Some(snap) = snap_opt {
                        send_json(
                            &*sink,
                            &json!({
                                "type": "snapshot",
                                "snapshot": snap,
                                "features": features,
                                "connection": connection_id,
                            }),
                        );
                    }
                }
                let again = {
                    let mut guard = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.snapshot_broadcast_dirty && !guard.stopped && !guard.clients.is_empty()
                    {
                        guard.snapshot_broadcast_dirty = false;
                        true
                    } else {
                        guard.snapshot_broadcast_inflight = false;
                        false
                    }
                };
                if !again {
                    break;
                }
            }
        });
    }

    /// Best-effort live `conversation-delta` push with `OUTPUT_LOW_BYTES` backpressure and
    /// `dirty_previews` resync (`terminals.ts:80-100`).
    #[allow(dead_code)]
    pub fn notify_conversation_delta(&self, frame: &ConversationDeltaMessage) {
        let pane_id = frame.pane_id.as_str();
        let serialized = match serde_json::to_string(frame) {
            Ok(s) => s,
            Err(_) => return,
        };
        let resync_serialized = json!({
            "type": "conversation-delta",
            "pane_id": pane_id,
            "reset": true,
            "resync": true,
        })
        .to_string();

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for client in guard.clients.values_mut() {
            if !client.follows_conversation(pane_id) {
                continue;
            }
            // Clear dirty preview first if set.
            if client.dirty_previews.contains(pane_id) {
                if client.sink.buffered_bytes() < OUTPUT_LOW_BYTES
                    && client
                        .sink
                        .try_send(OutboundFrame::Text(resync_serialized.clone()))
                        == SendOutcome::Sent
                {
                    client.dirty_previews.remove(pane_id);
                } else {
                    continue;
                }
            }
            if client.sink.buffered_bytes() < OUTPUT_LOW_BYTES
                && client
                    .sink
                    .try_send(OutboundFrame::Text(serialized.clone()))
                    == SendOutcome::Sent
            {
                continue;
            }
            client.dirty_previews.insert(pane_id.to_string());
            if client.sink.buffered_bytes() < OUTPUT_LOW_BYTES
                && client
                    .sink
                    .try_send(OutboundFrame::Text(resync_serialized.clone()))
                    == SendOutcome::Sent
            {
                client.dirty_previews.remove(pane_id);
            }
        }
    }

    /// Returns shared conversation monitor refcount (`0` or `1`) for `pane_id`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn conversation_monitor_size(&self, pane_id: &str) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conversation_monitors
            .get(pane_id)
            .copied()
            .unwrap_or(0)
    }

    fn codex_pane_lock(&self, pane_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .codex_pane_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(pane_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn codex_screen_cache_get(&self, pane_id: &str) -> Option<String> {
        let guard = self
            .codex_screen_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(pane_id).and_then(|(at, text)| {
            (at.elapsed() < CODEX_SCREEN_CACHE_TTL).then(|| text.clone())
        })
    }

    fn codex_screen_cache_put(&self, pane_id: &str, text: &str) {
        let mut guard = self
            .codex_screen_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(pane_id.to_string(), (Instant::now(), text.to_string()));
    }

    async fn read_terminal_screen_live(&self, pane_id: &str) -> Option<String> {
        let result = self
            .herdr
            .call("terminal.read", json!({ "terminal": pane_id }))
            .await
            .ok()
            .and_then(|v| v.get("text").and_then(Value::as_str).map(ToString::to_string));
        if let Some(text) = result.as_deref() {
            self.codex_screen_cache_put(pane_id, text);
        }
        result
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn codex_binding_cache(&self) -> Arc<CodexBindingCache> {
        Arc::clone(&self.codex_binding_cache)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn clear_codex_screen_cache(&self, pane_id: &str) {
        self.codex_screen_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pane_id);
    }

    /// `GET /api/pane/conversation`: dispatches through `ovis-conv-dispatcher::ConversationDispatcher`
    /// using live process evidence (never client-supplied paths or labels).
    pub async fn conversation_get(
        &self,
        pane_id: &str,
        query: &ConversationQuery,
        if_none_match: Option<&str>,
    ) -> HttpReply {
        // Serialize per-pane conversation resolution + label writes so a slower stale proof can
        // never overwrite a newer proven session label.
        let pane_lock = self.codex_pane_lock(pane_id);
        let _pane_guard = pane_lock.lock().await;

        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        if find_terminal(&term_list, pane_id).is_none() {
            return HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "pane_not_found",
                format!("pane not found: {pane_id}"),
            );
        }

        let page = ConversationPage {
            before: query.before.clone(),
            since: query.since.clone(),
            from: query.from.clone(),
            history_id: query.history_id.clone(),
            prompts: query.prompts,
        };
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let if_none_match_owned = if_none_match.map(ToString::to_string);
        let unpaged = query.before.is_none() && query.since.is_none() && query.from.is_none();
        let pane_owned = pane_id.to_string();
        let pane_for_blocking = pane_owned.clone();
        let herdr_socket_for_first = herdr_socket.clone();
        let term_list_for_first = term_list.clone();
        let page_for_first = page.clone();
        let cache_for_first = Arc::clone(&self.codex_binding_cache);
        let cached_screen = self.codex_screen_cache_get(&pane_owned);
        let screen_for_first = cached_screen.clone();

        let mut prefetched_screen: Option<String> = cached_screen;
        let dispatched = match self
            .blocking
            .run(move || {
                dispatch_pane_conversation_with_binding_cached(
                    herdr_socket_for_first,
                    &term_list_for_first,
                    &pane_for_blocking,
                    &page_for_first,
                    screen_for_first,
                    cache_for_first,
                )
            })
            .await
        {
            Ok(first) => {
                if first.binding.needs_screen_disambiguation {
                    let screen_opt = self.read_terminal_screen_live(&pane_owned).await;
                    prefetched_screen = screen_opt.clone();
                    let pane_for_retry = pane_owned.clone();
                    let term_list_for_retry = term_list.clone();
                    let page_for_retry = page.clone();
                    let cache_for_retry = Arc::clone(&self.codex_binding_cache);
                    match self
                        .blocking
                        .run(move || {
                            dispatch_pane_conversation_with_binding_cached(
                                herdr_socket,
                                &term_list_for_retry,
                                &pane_for_retry,
                                &page_for_retry,
                                screen_opt,
                                cache_for_retry,
                            )
                        })
                        .await
                    {
                        Ok(second) => Ok(second),
                        Err(err) => Err(err),
                    }
                } else {
                    Ok(first)
                }
            }
            Err(err) => Err(err),
        };

        if let Ok(ref outcome) = dispatched
            && let Some(proven_sid) = outcome.binding.proven_codex_session.as_deref()
        {
            // Re-read the latest terminal state inside the per-pane lock instead of trusting
            // the request-start `term_list` snapshot.
            let latest_term_list = match self.herdr.call("terminal.list", json!({})).await {
                Ok(v) => v,
                Err(_) => term_list.clone(),
            };
            let current_live_label = find_terminal(&latest_term_list, &pane_owned).and_then(|t| {
                t.get("labels")
                    .and_then(|l| l.get(CODEX_LIVE_SESSION_LABEL))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
            });
            if current_live_label.as_deref() != Some(proven_sid.trim())
                && let Err(err) = self
                    .herdr
                    .call(
                        "terminal.label",
                        json!({
                            "terminal": pane_owned,
                            "labels": {
                                CODEX_LIVE_SESSION_LABEL: proven_sid,
                            }
                        }),
                    )
                    .await
            {
                debug!(
                    pane_id = %pane_owned,
                    session_id = %proven_sid,
                    error = %err,
                    "best-effort Codex session label write failed"
                );
            }
        }

        match dispatched.map(|d| d.result) {
            Ok(Ok(recognized)) => {
                self.reconcile_agy_conversation(&pane_owned, &recognized)
                    .await;
                let etag = format!("W/\"{}\"", recognized.version);
                let server_time = now_iso_ms();
                if if_none_match_owned
                    .as_deref()
                    .is_some_and(|hdr| etag_matches(hdr, &etag))
                {
                    let mut headers = HeaderMap::new();
                    if let Ok(v) = HeaderValue::from_str(&etag) {
                        headers.insert(header::ETAG, v);
                    }
                    headers.insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store"),
                    );
                    if let Ok(v) = HeaderValue::from_str(&server_time) {
                        headers.insert(header::HeaderName::from_static("x-server-time"), v);
                    }
                    return HttpReply {
                        status: StatusCode::NOT_MODIFIED,
                        headers,
                        body: Bytes::new(),
                    };
                }
                let mut payload = serde_json::to_value(&recognized).unwrap_or_else(|_| json!({}));
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("server_time".to_string(), json!(server_time));
                }
                let mut reply = HttpReply::json(StatusCode::OK, &payload);
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    reply.headers.insert(header::ETAG, v);
                }
                if let Ok(v) = HeaderValue::from_str(&server_time) {
                    reply
                        .headers
                        .insert(header::HeaderName::from_static("x-server-time"), v);
                }
                reply
            }
            Ok(Err(ConvDispatcherError::Unavailable { reason, .. }))
                if reason != "pane_not_found" && unpaged =>
            {
                debug!(
                    pane_id = %pane_owned,
                    reason = %reason,
                    "conversation unavailable, falling back to scrollback"
                );
                // Upstream Ovis falls back to `200 OK` + `source: "scrollback"` via `terminal.read`
                // whenever no live agent transcript is recognized.
                let screen_text = match prefetched_screen {
                    Some(text) => text,
                    None => self
                        .read_terminal_screen_live(&pane_owned)
                        .await
                        .unwrap_or_default(),
                };
                let scrollback = build_scrollback_conversation(&pane_owned, &screen_text);
                let etag = format!("W/\"{}\"", scrollback.version);
                let server_time = now_iso_ms();
                if if_none_match_owned
                    .as_deref()
                    .is_some_and(|hdr| etag_matches(hdr, &etag))
                {
                    let mut headers = HeaderMap::new();
                    if let Ok(v) = HeaderValue::from_str(&etag) {
                        headers.insert(header::ETAG, v);
                    }
                    headers.insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store"),
                    );
                    if let Ok(v) = HeaderValue::from_str(&server_time) {
                        headers.insert(header::HeaderName::from_static("x-server-time"), v);
                    }
                    return HttpReply {
                        status: StatusCode::NOT_MODIFIED,
                        headers,
                        body: Bytes::new(),
                    };
                }
                let mut payload = serde_json::to_value(&scrollback).unwrap_or_else(|_| json!({}));
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("server_time".to_string(), json!(server_time));
                }
                let mut reply = HttpReply::json(StatusCode::OK, &payload);
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    reply.headers.insert(header::ETAG, v);
                }
                if let Ok(v) = HeaderValue::from_str(&server_time) {
                    reply
                        .headers
                        .insert(header::HeaderName::from_static("x-server-time"), v);
                }
                reply
            }
            Ok(Err(err)) => map_dispatcher_error(err),
            Err(_) => HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "blocking conversation read unavailable",
            ),
        }
    }

    /// `GET /api/pane/conversation/tool-output`: dispatches through `ConversationDispatcher::tool_output`.
    pub async fn conversation_tool_output(
        &self,
        pane_id: &str,
        query: &ToolOutputQuery,
    ) -> HttpReply {
        let Some(tool_ref) = query
            .tool_ref
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
        else {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "missing_tool_ref",
                "ref query parameter is required",
            );
        };
        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let pane_owned = pane_id.to_string();
        match self
            .blocking
            .run(move || dispatch_tool_output(herdr_socket, &term_list, &pane_owned, &tool_ref))
            .await
        {
            Ok(Ok(Some(output))) => HttpReply::json(StatusCode::OK, &json!({ "output": output })),
            Ok(Ok(None)) => HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "tool_output_not_found",
                "tool output not found",
            ),
            Ok(Err(err)) => map_dispatcher_error(err),
            Err(_) => HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "blocking tool output read unavailable",
            ),
        }
    }

    /// `GET /api/pane/conversation/search`: dispatches through `ovis-conv-aux::conversation_search`.
    pub async fn conversation_search(&self, pane_id: &str, query: &SearchQuery) -> HttpReply {
        let q = query.q.clone().unwrap_or_default();
        if q.trim().is_empty() {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "missing_query",
                "q query parameter is required",
            );
        }
        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        if find_terminal(&term_list, pane_id).is_none() {
            return HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "pane_not_found",
                format!("pane not found: {pane_id}"),
            );
        }
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let pane_owned = pane_id.to_string();
        match self
            .blocking
            .run(move || dispatch_conversation_search(herdr_socket, &term_list, &pane_owned, &q))
            .await
        {
            Ok(Ok(val)) => HttpReply::json(StatusCode::OK, &val),
            Ok(Err(err)) => map_dispatcher_error(err),
            Err(_) => HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "blocking conversation search unavailable",
            ),
        }
    }

    /// `GET /api/pane/conversation/image`: dispatches through `ConversationDispatcher::conversation_image`.
    pub async fn conversation_image(&self, pane_id: &str, query: &ImageQuery) -> HttpReply {
        let Some(image_ref) = query
            .image_ref
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
        else {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "missing_image_ref",
                "ref query parameter is required",
            );
        };
        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let pane_owned = pane_id.to_string();
        match self
            .blocking
            .run(move || {
                dispatch_conversation_image(herdr_socket, &term_list, &pane_owned, &image_ref)
            })
            .await
        {
            Ok(Ok(Some(pic))) => {
                let mut headers = HeaderMap::new();
                if let Ok(v) = HeaderValue::from_str(&pic.media_type) {
                    headers.insert(header::CONTENT_TYPE, v);
                }
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                HttpReply {
                    status: StatusCode::OK,
                    headers,
                    body: Bytes::from(pic.bytes),
                }
            }
            Ok(Ok(None)) => HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "image_not_found",
                "conversation image not found",
            ),
            Ok(Err(err)) => map_dispatcher_error(err),
            Err(_) => HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "blocking conversation image read unavailable",
            ),
        }
    }

    /// `GET /api/pane/summary`: dispatches multi-`pane_id` summaries through `ConversationDispatcher`
    /// returning `{ server_time, summaries: { "<pane_id>": { role, text, at, asked_at } } }`.
    pub async fn pane_summaries(&self, pane_ids: &[String]) -> HttpReply {
        let mut unique = Vec::new();
        for pid in pane_ids {
            let trimmed = pid.trim();
            if !trimmed.is_empty() && !unique.iter().any(|u: &String| u == trimmed) {
                unique.push(trimmed.to_string());
            }
        }
        if unique.is_empty() {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "missing_pane_id",
                "pane_id query parameter is required",
            );
        }
        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        let herdr_socket = self
            .herdr
            .socket_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        match self
            .blocking
            .run(move || {
                let mut map = serde_json::Map::new();
                for pid in unique {
                    if let Some(entry) =
                        dispatch_pane_summary_entry(herdr_socket.clone(), &term_list, &pid)
                    {
                        map.insert(pid, entry);
                    }
                }
                json!({
                    "server_time": now_iso_ms(),
                    "summaries": Value::Object(map),
                })
            })
            .await
        {
            Ok(val) => HttpReply::json(StatusCode::OK, &val),
            Err(_) => HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "blocking pane summary unavailable",
            ),
        }
    }

    async fn delegate_core_http(
        &self,
        method: &str,
        path: &str,
        query: Vec<(String, String)>,
        body: Vec<u8>,
        read_only: bool,
    ) -> HttpReply {
        let Ok(core) = self.ensure_core() else {
            return HttpReply::api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session_core_unavailable",
                "session core initialization failed",
            );
        };
        let req = CoreHttpRequest {
            method: method.to_string(),
            path: path.to_string(),
            query,
            body,
            read_only,
        };
        convert_core_reply(core.handle_http(&req).await)
    }

    /// `GET /api/pane/prompt`: delegates to `ovis-session-core` (`ovis-prompt-detect` + `ApprovalHub`).
    pub async fn pane_prompt_get(&self, pane_id: &str) -> HttpReply {
        let query = if pane_id.is_empty() {
            Vec::new()
        } else {
            vec![("pane_id".to_string(), pane_id.to_string())]
        };
        self.delegate_core_http("GET", "/api/pane/prompt", query, Vec::new(), false)
            .await
    }

    /// `POST /api/pane/prompt/answer`: delegates to `ovis-session-core` (`ovis-prompt-answer` + `ApprovalHub`).
    pub async fn pane_prompt_answer(&self, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        self.delegate_core_http("POST", "/api/pane/prompt/answer", Vec::new(), bytes, false)
            .await
    }

    /// `POST /api/pane/keys`: delegates to `ovis-session-core` (per-pane serialize, settle, Claude rewind allowed).
    pub async fn pane_keys(&self, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        self.delegate_core_http("POST", "/api/pane/keys", Vec::new(), bytes, false)
            .await
    }

    /// `POST /api/pane/input`: delegates to `ovis-session-core` (Claude rewind 409, `person_typed`, POSIX shell `\n->\r`).
    pub async fn pane_input(&self, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        self.delegate_core_http("POST", "/api/pane/input", Vec::new(), bytes, false)
            .await
    }

    /// `GET /api/pane/model`: delegates to `ovis-session-core` (`ovis-conv-aux::pane_model`).
    pub async fn pane_model_get(&self, pane_id: &str) -> HttpReply {
        let query = if pane_id.is_empty() {
            Vec::new()
        } else {
            vec![("pane_id".to_string(), pane_id.to_string())]
        };
        self.delegate_core_http("GET", "/api/pane/model", query, Vec::new(), false)
            .await
    }

    /// `POST /api/pane/model`: delegates to `ovis-session-core` (`ovis-conv-aux::pane_model` + async Claude confirm).
    pub async fn pane_model_post(&self, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        self.delegate_core_http("POST", "/api/pane/model", Vec::new(), bytes, false)
            .await
    }

    /// `POST /api/pane/turn/{cancel,release,cancel-children}`: delegates to `ovis-session-core`.
    pub async fn pane_turn_action(&self, action: &str, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        let path = format!("/api/pane/turn/{action}");
        self.delegate_core_http("POST", &path, Vec::new(), bytes, false)
            .await
    }

    /// `GET /api/seen`: delegates to `ovis-session-core` (`SeenStore`).
    pub async fn seen_get(&self) -> HttpReply {
        self.delegate_core_http("GET", "/api/seen", Vec::new(), Vec::new(), false)
            .await
    }

    /// `POST /api/seen`: delegates to `ovis-session-core` (`SeenStore`).
    pub async fn seen_post(&self, body: Value) -> HttpReply {
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        self.delegate_core_http("POST", "/api/seen", Vec::new(), bytes, false)
            .await
    }

    /// `POST /api/pane/image`: validates & decodes pasted image via `ovis-pane-io-helpers::paste`,
    /// stores into the pane's local paste directory (`<cwd>/.ovis/` or `OVIS_PASTE_DIR`, `0o600` + `O_NOFOLLOW`)
    /// when local, or delegates to `herdr-core` `terminal.put` when `cwd` is absent/remote.
    pub async fn pane_image_post(&self, body: &Bytes) -> HttpReply {
        let payload: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_json",
                    "request body must be JSON",
                );
            }
        };
        let Some(obj) = payload.as_object() else {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "request body must be a JSON object",
            );
        };
        let Some(pane_id) = obj
            .get("pane_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "missing_pane_id",
                "pane_id is required",
            );
        };
        let content_type = match obj.get("content_type") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            _ => {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_image",
                    "content_type, data_base64 and name must be strings",
                );
            }
        };
        let data_base64 = match obj.get("data_base64") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            _ => {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_image",
                    "content_type, data_base64 and name must be strings",
                );
            }
        };
        let name = match obj.get("name") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_image",
                    "content_type, data_base64 and name must be strings",
                );
            }
        };

        let image = match pasted_image(
            &PastedImageOptions {
                content_type,
                data_base64,
                name,
            },
            MAX_IMAGE_BYTES,
        ) {
            Ok(img) => img,
            Err(err) => {
                let status =
                    StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_REQUEST);
                return HttpReply::api_error(status, &err.code, err.message);
            }
        };

        let term_list = match self.herdr.call("terminal.list", json!({})).await {
            Ok(v) => v,
            Err(err) => {
                return HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "herdr_unavailable",
                    err.to_string(),
                );
            }
        };
        let Some(term) = find_terminal(&term_list, pane_id) else {
            return HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "pane_not_found",
                format!("pane {pane_id} not found"),
            );
        };

        let cwd = term
            .get("cwd")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(local_cwd) = cwd.as_deref().filter(|p| std::path::Path::new(p).is_dir()) {
            let local_cwd = local_cwd.to_string();
            let image_for_write = image.clone();
            match self
                .blocking
                .run(move || {
                    store_pasted_image(Some(&local_cwd), &image_for_write, &PasteEnv::from_system())
                })
                .await
            {
                Ok(Ok(path)) => {
                    return HttpReply::json(
                        StatusCode::OK,
                        &json!({ "ok": true, "path": path.to_string_lossy() }),
                    );
                }
                Ok(Err(err)) => {
                    return HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "paste_write_failed",
                        err.to_string(),
                    );
                }
                Err(_) => {
                    return HttpReply::api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "server_busy",
                        "blocking paste write unavailable",
                    );
                }
            }
        }

        // Fallback to `herdr-core` `terminal.put` when pane cwd is absent or non-local.
        let encoded = base64::engine::general_purpose::STANDARD.encode(&image.data);
        match self
            .herdr
            .call(
                "terminal.put",
                json!({
                    "terminal": pane_id,
                    "name": image.name,
                    "data": encoded,
                }),
            )
            .await
        {
            Ok(put) => {
                let path = put
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or(&image.name);
                HttpReply::json(StatusCode::OK, &json!({ "ok": true, "path": path }))
            }
            Err(err) => HttpReply::api_error(
                StatusCode::BAD_GATEWAY,
                "terminal_put_failed",
                err.to_string(),
            ),
        }
    }

    // -------------------------------------------------------------------------
    // Frame handlers
    // -------------------------------------------------------------------------

    fn handle_ping(&self, sink: &dyn ClientSink, msg: &Value) {
        let Some(id_val) = msg.get("id") else {
            send_error(sink, "invalid_ping", "id must be an integer", None);
            return;
        };
        if !is_safe_js_integer(id_val) {
            send_error(sink, "invalid_ping", "id must be an integer", None);
            return;
        }
        send_json(sink, &json!({ "type": "pong", "id": id_val }));
    }

    async fn handle_role(&self, id: ClientId, sink: &dyn ClientSink, msg: &Value) {
        let Some(mode_str) = msg.get("mode").and_then(Value::as_str) else {
            send_error(sink, "invalid_role", "mode must be interact or observe", None);
            return;
        };
        let requested = match mode_str {
            "interact" => ClientRole::Interact,
            "observe" => ClientRole::Observe,
            _ => {
                send_error(sink, "invalid_role", "mode must be interact or observe", None);
                return;
            }
        };

        let (effective, geometries) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(client) = guard.clients.get_mut(&id) else {
                return;
            };
            let effective = if client.meta.read_only {
                ClientRole::Observe
            } else {
                requested
            };
            client.role = effective;
            let attached_panes: Vec<String> = if effective == ClientRole::Observe {
                client.attached.keys().cloned().collect()
            } else {
                Vec::new()
            };
            let mut geometries = Vec::new();
            for pane_id in attached_panes {
                if let Some(att) = guard.attachments.get(&pane_id) {
                    geometries.push((pane_id, att.cols, att.rows));
                }
            }
            (effective, geometries)
        };

        let mode_label = match effective {
            ClientRole::Interact => "interact",
            ClientRole::Observe => "observe",
        };
        send_json(sink, &json!({ "type": "role-ack", "mode": mode_label }));
        for (pane_id, cols, rows) in geometries {
            send_json(
                sink,
                &json!({
                    "type": "pane-geometry",
                    "pane_id": pane_id,
                    "cols": cols,
                    "rows": rows,
                }),
            );
        }
        if let Ok(core) = self.ensure_core() {
            core.set_client_role(CoreClientId(id.0), effective).await;
        }
    }

    fn handle_watch(&self, sink: &dyn ClientSink, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            send_error(sink, "invalid_watch", INVALID_WATCH_MSG, None);
            return;
        };
        if !watchable_pane(pane_id) {
            send_error(sink, "invalid_watch", INVALID_WATCH_MSG, None);
            return;
        }
        let cols = msg.get("cols").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let rows = msg.get("rows").and_then(Value::as_f64).unwrap_or(f64::NAN);
        if valid_geometry(cols, rows).is_none() {
            send_error(
                sink,
                "invalid_geometry",
                "cols and rows must be integers in 1..1000",
                None,
            );
            return;
        }
        // `herdr-core` does not use `pty-cli` observe watches; reply `watch-end` per `socket.ts:113-116`.
        send_json(sink, &json!({ "type": "watch-end", "pane_id": pane_id }));
    }

    fn handle_unwatch(&self, sink: &dyn ClientSink, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            send_error(sink, "invalid_watch", INVALID_WATCH_MSG, None);
            return;
        };
        if !watchable_pane(pane_id) {
            send_error(sink, "invalid_watch", INVALID_WATCH_MSG, None);
            return;
        }
    }

    fn handle_machine_events(&self, sink: &dyn ClientSink, msg: &Value) {
        if msg.get("enabled").and_then(Value::as_bool).is_none() {
            send_error(
                sink,
                "invalid_subscription",
                "enabled must be a boolean",
                None,
            );
            return;
        }
        if msg.get("enabled").and_then(Value::as_bool) == Some(true) {
            send_json(
                sink,
                &json!({ "type": "machine-events-ended", "use": "sse" }),
            );
        }
    }

    async fn handle_attach(self: &Arc<Self>, id: ClientId, sink: &dyn ClientSink, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            send_error(sink, "invalid_attach", "pane_id must be a non-empty string", None);
            return;
        };
        if pane_id.is_empty() || js_blank::is_js_blank(pane_id) {
            send_error(sink, "invalid_attach", "pane_id must be a non-empty string", None);
            return;
        }
        let cols_f = msg.get("cols").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let rows_f = msg.get("rows").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let Some(geom) = valid_geometry(cols_f, rows_f) else {
            send_error(
                sink,
                "invalid_geometry",
                "cols and rows must be integers in 1..1000",
                Some(pane_id),
            );
            return;
        };
        let keep_size = msg
            .get("keep_size")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let flow_ack = msg
            .get("flow_control")
            .and_then(Value::as_str)
            .is_some_and(|s| s == "ack");
        let receipt_resume_id = match msg.get("receipt_resume_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_valid_receipt_resume_id(s) => Some(s.clone()),
            _ => {
                send_error(
                    sink,
                    "invalid_attach",
                    "receipt_resume_id is invalid",
                    Some(pane_id),
                );
                return;
            }
        };

        // Check if an attachment already exists for this pane; if not, open one via HerdrTransport OUTSIDE the lock.
        let (needs_open, should_keep_current_size) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(client) = guard.clients.get(&id) else {
                return;
            };
            let keep = client.meta.read_only || client.role == ClientRole::Observe || keep_size;
            (!guard.attachments.contains_key(pane_id), keep)
        };

        let (spawn_cols, spawn_rows) = if needs_open && should_keep_current_size {
            // Match Ovis `terminal-process.ts:243-247`: query `terminal.get` for the pane's real
            // `(cols, rows)` so `keep_size` / `observe` never lies about geometry or resizes the PTY.
            match self
                .herdr
                .call("terminal.get", json!({ "terminal": pane_id }))
                .await
            {
                Ok(info) => {
                    let c = info
                        .get("cols")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .filter(|&v| v > 0)
                        .unwrap_or(geom.cols);
                    let r = info
                        .get("rows")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .filter(|&v| v > 0)
                        .unwrap_or(geom.rows);
                    (c, r)
                }
                Err(_) => (geom.cols, geom.rows),
            }
        } else {
            (geom.cols, geom.rows)
        };

        let opened_handle: Option<PtyStreamHandle> = if needs_open {
            match self
                .herdr
                .attach_pane(
                    pane_id,
                    PtyAttachOpts {
                        cols: Some(spawn_cols),
                        rows: Some(spawn_rows),
                        // Never send `observe: true` to `herdr-core`: read-only / observe is
                        // enforced in `SessionHub`, keeping `live_writers` writable for all panes.
                        read_only: false,
                        takeover: false,
                    },
                )
                .await
            {
                Ok(h) => Some(h),
                Err(err) => {
                    let msg_str = err.to_string();
                    let code = if msg_str.contains("attach_held") {
                        "attach_held"
                    } else {
                        "attach_failed"
                    };
                    send_error(sink, code, &msg_str, Some(pane_id));
                    return;
                }
            }
        } else {
            None
        };

        // Register client into the shared attachment under short lock, collecting frames to send.
        let (frames_to_send, duplicate_handle, resize_tx) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return;
            }
            if !guard.clients.contains_key(&id) {
                if let Some(h) = opened_handle {
                    let _ = h.input_tx.try_send(PtyInbound::Detach);
                }
                return;
            }

            let mut duplicate_handle = None;
            if let Some(handle) = opened_handle {
                if guard.attachments.contains_key(pane_id) {
                    duplicate_handle = Some(handle.input_tx);
                } else {
                    let PtyStreamHandle {
                        output_rx,
                        input_tx,
                        resize_rx,
                        initial_size,
                    } = handle;
                    let (actual_cols, actual_rows) =
                        initial_size.unwrap_or((spawn_cols, spawn_rows));
                    let reader_task = self.spawn_pty_reader(
                        pane_id.to_string(),
                        1,
                        output_rx,
                        resize_rx,
                    );
                    guard.attachments.insert(
                        pane_id.to_string(),
                        SharedAttachment {
                            cols: actual_cols,
                            rows: actual_rows,
                            recovering: false,
                            clients: IndexSet::new(),
                            replay: ReplayBuffer::new(REPLAY_BUFFER_BYTES),
                            reverse_video: AttachReverseVideo::new(),
                            input_tx,
                            reader_task: Some(reader_task),
                            stream_generation: 1,
                            pty_reattaching: false,
                            recovery_task: None,
                        },
                    );
                }
            }

            let stream_id = if flow_ack {
                Some(guard.alloc_stream_id())
            } else {
                None
            };

            let (already_attached, is_interact, buffered_now) = {
                let c = guard.clients.get_mut(&id).expect("checked");
                let already = c.attached.contains_key(pane_id);
                c.attached.insert(
                    pane_id.to_string(),
                    ClientAttachClaim {
                        keep_size,
                        visible_cards: false,
                        receipt_resume_id,
                    },
                );
                // Match Ovis `terminals.ts:654,681`: only initialize OutputWindow on first attach;
                // re-attaching an already-attached client must NOT reset `stream_id` or replay.
                if !already {
                    if let Some(sid) = stream_id {
                        c.output_windows
                            .insert(pane_id.to_string(), OutputWindow::new(sid));
                    }
                    c.output_recovering_sent.remove(pane_id);
                }
                (
                    already,
                    !c.meta.read_only && c.role == ClientRole::Interact,
                    c.sink.buffered_bytes() as u64,
                )
            };

            let (
                att_cols,
                att_rows,
                att_recovering,
                att_reattaching,
                replay_text,
                replay_truncated,
                replay_alt_screen,
                resize_tx,
            ) = {
                let att = guard
                    .attachments
                    .get_mut(pane_id)
                    .expect("attachment inserted");
                att.clients.insert(id);
                let mut resize_tx = None;
                if is_interact && !keep_size && (att.cols != geom.cols || att.rows != geom.rows) {
                    att.cols = geom.cols;
                    att.rows = geom.rows;
                    resize_tx = Some((att.input_tx.clone(), geom.cols, geom.rows));
                }
                (
                    att.cols,
                    att.rows,
                    att.recovering,
                    att.pty_reattaching,
                    if already_attached {
                        String::new()
                    } else {
                        att.replay.text()
                    },
                    att.replay.truncated(),
                    att.replay.alternate_screen(),
                    resize_tx,
                )
            };

            let mut frames = Vec::new();
            if !already_attached && att_recovering {
                frames.push(json!({
                    "type": "output-recovering",
                    "pane_id": pane_id,
                }));
            }
            if !already_attached && !replay_text.is_empty() {
                // Match Ovis `terminals.ts:681-693`: only inject CLEAR_JOINER_HISTORY when replay
                // was truncated; on alternate screen, replace `\x1b[?1049l` instead of blindly
                // prepending it (which would flash-clear the alt screen).
                let joiner_replay = if replay_truncated {
                    if replay_alt_screen {
                        replay_text.replace("\x1b[?1049l", CLEAR_JOINER_HISTORY)
                    } else {
                        format!("{CLEAR_JOINER_HISTORY}{replay_text}")
                    }
                } else {
                    replay_text
                };
                let bytes = joiner_replay.len() as u64;
                let wire = wire_bytes(&joiner_replay) as u64;
                let flow = guard
                    .clients
                    .get_mut(&id)
                    .and_then(|c| c.output_windows.get_mut(pane_id))
                    .map(|win| {
                        win.join(&joiner_replay, buffered_now, now_ms(), 0);
                        let offset = win.write(bytes, wire);
                        json!({ "stream_id": win.id(), "offset": offset })
                    });
                let mut frame = json!({
                    "type": "pty-data",
                    "pane_id": pane_id,
                    "data": joiner_replay,
                    "replay": true,
                });
                if let Some(f) = flow {
                    frame["flow"] = f;
                }
                frames.push(frame);
            }
            // Match Ovis `terminals.ts:678-679`: only send `pane-geometry` on attach when the
            // client does NOT drive geometry (`!drives`, i.e. observer or `keep_size: true`).
            let drives = is_interact && !keep_size;
            if !drives {
                frames.push(json!({
                    "type": "pane-geometry",
                    "pane_id": pane_id,
                    "cols": att_cols,
                    "rows": att_rows,
                }));
            }
            if is_interact {
                let mut frame = json!({
                    "type": "input-ready",
                    "pane_id": pane_id,
                });
                if att_reattaching {
                    // W0-7 (I-414): attaching during a recovery window starts not-ready; the
                    // recovery task broadcasts ready:true once the new PTY stream is bound.
                    frame["ready"] = json!(false);
                }
                frames.push(frame);
            }
            (frames, duplicate_handle, resize_tx)
        };

        if let Some(tx) = duplicate_handle {
            let _ = tx.try_send(PtyInbound::Detach);
        }
        if let Some((tx, cols, rows)) = resize_tx {
            let _ = tx.send(PtyInbound::Resize { cols, rows }).await;
        }
        for frame in frames_to_send {
            send_json(sink, &frame);
        }
        if let Ok(core) = self.ensure_core() {
            let resume_id = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clients
                .get(&id)
                .and_then(|c| c.attached.get(pane_id))
                .and_then(|claim| claim.receipt_resume_id.clone());
            core.set_client_attached(CoreClientId(id.0), pane_id, true, resume_id)
                .await;
        }
    }

    async fn handle_take_over(
        self: &Arc<Self>,
        id: ClientId,
        sink: &dyn ClientSink,
        msg: &Value,
    ) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            send_error(sink, "invalid_take_over", "pane_id is required", None);
            return;
        };
        let (read_only, cols, rows) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(client) = guard.clients.get(&id) else {
                return;
            };
            let ro = client.meta.read_only || client.role != ClientRole::Interact;
            let (c, r) = guard
                .attachments
                .get(pane_id)
                .map(|a| (a.cols, a.rows))
                .unwrap_or((120, 40));
            (ro, c, r)
        };
        if read_only {
            send_error(
                sink,
                "read_only",
                "observe/read-only connection cannot take over",
                Some(pane_id),
            );
            return;
        }
        let handle = match self
            .herdr
            .attach_pane(
                pane_id,
                PtyAttachOpts {
                    cols: Some(cols),
                    rows: Some(rows),
                    read_only: false,
                    takeover: true,
                },
            )
            .await
        {
            Ok(h) => h,
            Err(err) => {
                send_error(sink, "take_over_failed", &err.to_string(), Some(pane_id));
                return;
            }
        };
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped || !guard.clients.contains_key(&id) {
                let _ = handle.input_tx.try_send(PtyInbound::Detach);
                return;
            }
            if let Some(mut old) = guard.attachments.remove(pane_id) {
                let _ = old.input_tx.try_send(PtyInbound::Detach);
                if let Some(t) = old.reader_task.take() {
                    t.abort();
                }
                if let Some(t) = old.recovery_task.take() {
                    t.abort();
                }
            }
            let reader_task = self.spawn_pty_reader(
                pane_id.to_string(),
                1,
                handle.output_rx,
                handle.resize_rx,
            );
            let mut clients = IndexSet::new();
            clients.insert(id);
            guard.attachments.insert(
                pane_id.to_string(),
                SharedAttachment {
                    cols,
                    rows,
                    recovering: false,
                    clients,
                    replay: ReplayBuffer::new(REPLAY_BUFFER_BYTES),
                    reverse_video: AttachReverseVideo::new(),
                    input_tx: handle.input_tx,
                    reader_task: Some(reader_task),
                    stream_generation: 1,
                    pty_reattaching: false,
                    recovery_task: None,
                },
            );
            if let Some(c) = guard.clients.get_mut(&id) {
                c.attached.insert(
                    pane_id.to_string(),
                    ClientAttachClaim {
                        keep_size: false,
                        visible_cards: false,
                        receipt_resume_id: None,
                    },
                );
            }
        }
        send_json(sink, &json!({ "type": "attach-resumed", "pane_id": pane_id }));
        send_json(sink, &json!({ "type": "input-ready", "pane_id": pane_id }));
        if let Ok(core) = self.ensure_core() {
            core.set_client_attached(CoreClientId(id.0), pane_id, true, None)
                .await;
        }
    }

    async fn handle_detach(&self, id: ClientId, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            return;
        };
        let teardown = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(client) = guard.clients.get_mut(&id) {
                client.attached.shift_remove(pane_id);
                client.output_windows.remove(pane_id);
                client.output_recovering_sent.remove(pane_id);
                client.conversation_interests.remove(pane_id);
            }
            guard.recompute_conversation_monitor(pane_id);
            let remove_att = if let Some(att) = guard.attachments.get_mut(pane_id) {
                att.clients.shift_remove(&id);
                att.clients.is_empty()
            } else {
                false
            };
            if remove_att {
                guard.attachments.remove(pane_id)
            } else {
                None
            }
        };
        if let Some(mut att) = teardown {
            let _ = att.input_tx.send(PtyInbound::Detach).await;
            if let Some(h) = att.reader_task.take() {
                h.abort();
            }
            if let Some(h) = att.recovery_task.take() {
                h.abort();
            }
        }
    }

    async fn handle_resize(&self, id: ClientId, sink: &dyn ClientSink, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            return;
        };
        let cols_f = msg.get("cols").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let rows_f = msg.get("rows").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let Some(geom) = valid_geometry(cols_f, rows_f) else {
            send_error(
                sink,
                "invalid_geometry",
                "cols and rows must be integers in 1..1000",
                Some(pane_id),
            );
            return;
        };

        let (tx, broadcast_sinks) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(client) = guard.clients.get_mut(&id) else {
                return;
            };
            if client.meta.read_only || client.role != ClientRole::Interact {
                return;
            }
            let Some(claim) = client.attached.get_mut(pane_id) else {
                return;
            };
            // Match Ovis `terminals.ts:796`: an explicit interactive `resize` clears `keep_size`
            // so the user takes control of the pane's geometry instead of silently ignoring resizes.
            claim.keep_size = false;
            let Some(att) = guard.attachments.get_mut(pane_id) else {
                return;
            };
            let size_changed = att.cols != geom.cols || att.rows != geom.rows;
            att.cols = geom.cols;
            att.rows = geom.rows;
            let tx = if size_changed {
                Some(att.input_tx.clone())
            } else {
                None
            };
            let member_ids: Vec<ClientId> = att.clients.iter().copied().collect();
            let sinks: Vec<Arc<dyn ClientSink>> = member_ids
                .into_iter()
                .filter_map(|cid| guard.clients.get(&cid).map(|c| Arc::clone(&c.sink)))
                .collect();
            (tx, sinks)
        };

        if let Some(tx) = tx {
            let _ = tx
                .send(PtyInbound::Resize {
                    cols: geom.cols,
                    rows: geom.rows,
                })
                .await;
        }
        let geom_frame = json!({
            "type": "pane-geometry",
            "pane_id": pane_id,
            "cols": geom.cols,
            "rows": geom.rows,
        });
        for s in broadcast_sinks {
            send_json(&*s, &geom_frame);
        }
    }

    fn handle_release_size(&self, id: ClientId, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(claim) = guard
            .clients
            .get_mut(&id)
            .and_then(|c| c.attached.get_mut(pane_id))
        {
            claim.keep_size = true;
        }
    }

    fn handle_pty_ack(&self, id: ClientId, msg: &Value) {
        let Some(pane_id) = msg.get("pane_id").and_then(Value::as_str) else {
            return;
        };
        let Some(stream_id) = msg.get("stream_id").and_then(Value::as_str) else {
            return;
        };
        let Some(offset) = msg.get("offset").and_then(Value::as_f64) else {
            return;
        };
        let acked = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .clients
                .get_mut(&id)
                .and_then(|c| c.output_windows.get_mut(pane_id))
                .is_some_and(|win| win.acknowledge_f64(stream_id, offset))
        };
        if acked {
            self.reconcile_output(pane_id, now_ms());
        }
    }

    fn handle_conversation_watch(&self, id: ClientId, sink: &dyn ClientSink, msg: &Value) {
        let req = match ConversationWatchRequest::parse_json(msg) {
            Ok(r) => r,
            Err(err) => {
                send_error(
                    sink,
                    "invalid_conversation_watch",
                    &err.to_string(),
                    msg.get("pane_id").and_then(Value::as_str),
                );
                return;
            }
        };
        let visible_cards = msg
            .get("visible_cards")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let err_to_send = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(client) = guard.clients.get_mut(&id) else {
                return;
            };
            let mut err = None;
            if req.detached {
                if req.enabled {
                    if !client.conversation_watches.contains(&req.pane_id)
                        && client.conversation_watches.len() >= MAX_DETACHED_WATCHES
                    {
                        err = Some((
                            "too_many_conversation_watches",
                            format!("at most {MAX_DETACHED_WATCHES} detached conversation watches"),
                        ));
                    } else {
                        client.conversation_watches.insert(req.pane_id.clone());
                    }
                } else {
                    client.conversation_watches.remove(&req.pane_id);
                }
            } else if req.enabled {
                if !client.attached.contains_key(&req.pane_id) {
                    err = Some(("not_attached", "pane must be attached for conversation-watch".to_string()));
                } else {
                    client.conversation_interests.insert(req.pane_id.clone());
                    if let Some(claim) = client.attached.get_mut(&req.pane_id) {
                        claim.visible_cards = visible_cards;
                    }
                }
            } else {
                client.conversation_interests.remove(&req.pane_id);
                if let Some(claim) = client.attached.get_mut(&req.pane_id) {
                    claim.visible_cards = false;
                }
            }
            if err.is_none() {
                guard.recompute_conversation_monitor(&req.pane_id);
            }
            err
        };

        if let Some((code, message)) = err_to_send {
            send_error(sink, code, &message, Some(&req.pane_id));
        }
    }

    // -------------------------------------------------------------------------
    // PTY output streaming, replay & slow-connection backpressure
    // -------------------------------------------------------------------------

    fn spawn_pty_reader(
        self: &Arc<Self>,
        pane_id: String,
        generation: u64,
        mut output_rx: mpsc::Receiver<Bytes>,
        mut resize_rx: Option<mpsc::Receiver<(u16, u16)>>,
    ) -> JoinHandle<()> {
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let mut utf8 = Utf8StreamDecoder::new();
            loop {
                tokio::select! {
                    maybe_chunk = output_rx.recv() => {
                        let Some(chunk) = maybe_chunk else {
                            let tail = utf8.finish();
                            if !tail.is_empty() {
                                hub.on_pty_output(&pane_id, &tail);
                            }
                            break;
                        };
                        if hub.is_stopped() {
                            break;
                        }
                        let text = utf8.push(&chunk);
                        if !text.is_empty() {
                            hub.on_pty_output(&pane_id, &text);
                        }
                    }
                    maybe_sz = async {
                        match resize_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match maybe_sz {
                            Some((cols, rows)) if !hub.is_stopped() => {
                                hub.on_pty_resized(&pane_id, cols, rows);
                            }
                            None => {
                                resize_rx = None;
                            }
                            _ => {}
                        }
                    }
                }
            }
            hub.on_pty_reader_eof(&pane_id, generation);
        })
    }

    // -------------------------------------------------------------------------
    // W0-7 (I-414): bounded PTY reattach recovery after a kept pane loses its stream
    // -------------------------------------------------------------------------

    /// A PTY reader loop ended. Only the attachment's current `stream_generation` may start
    /// recovery; a stale reader (already replaced by take-over / reattach) is ignored.
    fn on_pty_reader_eof(self: &Arc<Self>, pane_id: &str, generation: u64) {
        self.begin_pty_recovery(pane_id, Some(generation));
    }

    /// Enters the bounded relookup/reattach window for `pane_id` without dropping the
    /// attachment or emitting `pty-exit`. Idempotent while a recovery task is already active.
    fn begin_pty_recovery(self: &Arc<Self>, pane_id: &str, expected_generation: Option<u64>) {
        let mut frame_sinks: Vec<Arc<dyn ClientSink>> = Vec::new();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return;
            }
            let (same_generation, already_reattaching, clients_empty) =
                match guard.attachments.get(pane_id) {
                    None => return,
                    Some(att) => (
                        expected_generation.is_none_or(|gen_id| att.stream_generation == gen_id),
                        att.pty_reattaching,
                        att.clients.is_empty(),
                    ),
                };
            if !same_generation || already_reattaching {
                return;
            }
            if clients_empty {
                // Nobody is attached any more: drop the attachment quietly (never pty-exit).
                if let Some(mut att) = guard.attachments.remove(pane_id) {
                    if let Some(h) = att.reader_task.take() {
                        h.abort();
                    }
                    if let Some(h) = att.recovery_task.take() {
                        h.abort();
                    }
                }
                return;
            }
            let member_ids: Vec<ClientId> = guard
                .attachments
                .get(pane_id)
                .map(|att| att.clients.iter().copied().collect())
                .unwrap_or_default();
            for cid in member_ids {
                if let Some(c) = guard.clients.get(&cid) {
                    if !c.closing && !c.meta.read_only && c.role == ClientRole::Interact {
                        frame_sinks.push(Arc::clone(&c.sink));
                    }
                }
            }
            if let Some(att) = guard.attachments.get_mut(pane_id) {
                att.pty_reattaching = true;
                let hub = Arc::clone(self);
                let pane = pane_id.to_string();
                let task = tokio::spawn(async move {
                    hub.run_pty_recovery(pane).await;
                });
                att.recovery_task = Some(task);
            }
        }
        let frame = json!({ "type": "input-ready", "pane_id": pane_id, "ready": false });
        for sink in frame_sinks {
            send_json(&*sink, &frame);
        }
    }

    /// Bounded relookup / reattach loop (5s window, 100→200→400→500ms backoff, ≤1.5s RPC timeout).
    /// Emits `pty-exit` only when the terminal is confirmed gone (terminal.get says not found /
    /// `keep != true && exited`) or the window is exhausted; never inside the keep-respawn gap.
    async fn run_pty_recovery(self: Arc<Self>, pane_id: String) {
        let limits = self.recovery;
        let deadline = tokio::time::Instant::now() + limits.window;
        let mut attempt: usize = 0;
        loop {
            let geometry: Option<(u16, u16)> = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.stopped {
                    None
                } else {
                    let snapshot = guard.attachments.get(pane_id.as_str()).map(|att| {
                        (
                            att.pty_reattaching,
                            att.clients.is_empty(),
                            (att.cols, att.rows),
                        )
                    });
                    match snapshot {
                        None => None,
                        Some((false, _, _)) => None,
                        Some((true, true, _)) => {
                            if let Some(mut att) = guard.attachments.remove(pane_id.as_str()) {
                                if let Some(h) = att.reader_task.take() {
                                    h.abort();
                                }
                            }
                            None
                        }
                        Some((true, false, geom)) => Some(geom),
                    }
                }
            };
            let Some((cols, rows)) = geometry else {
                return;
            };
            let now = tokio::time::Instant::now();
            if now >= deadline {
                self.on_pty_closed(&pane_id);
                return;
            }
            let rpc_timeout = deadline.saturating_duration_since(now).min(limits.rpc_timeout);
            let attached = tokio::time::timeout(
                rpc_timeout,
                self.herdr.attach_pane(
                    &pane_id,
                    PtyAttachOpts {
                        cols: Some(cols),
                        rows: Some(rows),
                        read_only: false,
                        takeover: false,
                    },
                ),
            )
            .await;
            match attached {
                Ok(Ok(handle)) => {
                    // Success, or the attachment vanished meanwhile (helper detaches the handle).
                    let _ = self.finish_pty_recovery(&pane_id, handle).await;
                    return;
                }
                Ok(Err(_)) | Err(_) => {}
            }
            if self
                .terminal_confirmed_gone(&pane_id, deadline, limits.rpc_timeout)
                .await
            {
                self.on_pty_closed(&pane_id);
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                self.on_pty_closed(&pane_id);
                return;
            }
            let backoff_ms = limits
                .backoff_ms
                .get(attempt)
                .copied()
                .or_else(|| limits.backoff_ms.last().copied())
                .unwrap_or(0);
            attempt = attempt.saturating_add(1);
            let sleep_for =
                Duration::from_millis(backoff_ms).min(deadline.saturating_duration_since(now));
            if !sleep_for.is_zero() {
                tokio::time::sleep(sleep_for).await;
            }
        }
    }

    /// Polls `terminal.get` once to decide whether the pane is truly gone. Only an explicit
    /// not-found error or a finished/exited record with `keep != true` counts; `keep: true`
    /// (including the keep-respawn gap and `lost`) never does.
    async fn terminal_confirmed_gone(
        &self,
        pane_id: &str,
        deadline: tokio::time::Instant,
        rpc_timeout: Duration,
    ) -> bool {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let probe = tokio::time::timeout(
            remaining.min(rpc_timeout),
            self.herdr
                .call("terminal.get", json!({ "terminal": pane_id })),
        )
        .await;
        match probe {
            Ok(Ok(info)) => terminal_record_is_gone(&info),
            Ok(Err(err)) => is_terminal_not_found_error(&err.to_string()),
            Err(_) => false,
        }
    }

    /// Binds a freshly attached PTY stream to the recovering attachment and broadcasts
    /// `input-ready: true` to interactive clients only. Returns false when the attachment
    /// disappeared while the attach RPC was in flight.
    async fn finish_pty_recovery(
        self: &Arc<Self>,
        pane_id: &str,
        handle: PtyStreamHandle,
    ) -> bool {
        let PtyStreamHandle {
            output_rx,
            input_tx,
            resize_rx,
            initial_size,
        } = handle;
        let (sinks, resize_tx) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let attachable = !guard.stopped
                && guard
                    .attachments
                    .get(pane_id)
                    .is_some_and(|att| att.pty_reattaching && !att.clients.is_empty());
            if !attachable {
                let _ = input_tx.try_send(PtyInbound::Detach);
                return false;
            }
            let (att_cols, att_rows, next_generation, needs_resize, member_ids) = {
                let att = guard.attachments.get(pane_id).expect("checked above");
                (
                    att.cols,
                    att.rows,
                    att.stream_generation.saturating_add(1),
                    initial_size.is_some_and(|(c, r)| c != att.cols || r != att.rows),
                    att.clients.iter().copied().collect::<Vec<_>>(),
                )
            };
            let has_driving_interact = member_ids.iter().any(|cid| {
                guard.clients.get(cid).is_some_and(|c| {
                    !c.meta.read_only
                        && c.role == ClientRole::Interact
                        && !c.closing
                        && c.attached
                            .get(pane_id)
                            .is_some_and(|claim| !claim.keep_size)
                })
            });
            let reader_task =
                self.spawn_pty_reader(pane_id.to_string(), next_generation, output_rx, resize_rx);
            let sinks: Vec<Arc<dyn ClientSink>> = member_ids
                .iter()
                .filter_map(|cid| {
                    guard
                        .clients
                        .get(cid)
                        .filter(|c| {
                            !c.closing && !c.meta.read_only && c.role == ClientRole::Interact
                        })
                        .map(|c| Arc::clone(&c.sink))
                })
                .collect();
            let att = guard.attachments.get_mut(pane_id).expect("checked above");
            if let Some(old) = att.reader_task.replace(reader_task) {
                old.abort();
            }
            att.stream_generation = next_generation;
            att.input_tx = input_tx.clone();
            att.reverse_video = AttachReverseVideo::new();
            att.pty_reattaching = false;
            att.recovery_task = None;
            let resize_tx =
                (needs_resize && has_driving_interact).then(|| (input_tx.clone(), att_cols, att_rows));
            (sinks, resize_tx)
        };
        if let Some((tx, cols, rows)) = resize_tx {
            let _ = tx.send(PtyInbound::Resize { cols, rows }).await;
        }
        let frame = json!({ "type": "input-ready", "pane_id": pane_id, "ready": true });
        for sink in sinks {
            send_json(&*sink, &frame);
        }
        self.schedule_snapshot_broadcast();
        true
    }

    /// Updates attachment geometry and broadcasts `pane-geometry` to all attached clients when
    /// `herdr-core` sends a downstream `FRAME_RESIZE` notification.
    pub fn on_pty_resized(&self, pane_id: &str, cols: u16, rows: u16) {
        let sinks: Vec<Arc<dyn ClientSink>> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(att) = guard.attachments.get_mut(pane_id) else {
                return;
            };
            if att.cols == cols && att.rows == rows {
                return;
            }
            att.cols = cols;
            att.rows = rows;
            let member_ids: Vec<ClientId> = att.clients.iter().copied().collect();
            member_ids
                .into_iter()
                .filter_map(|cid| {
                    guard
                        .clients
                        .get(&cid)
                        .filter(|c| !c.closing)
                        .map(|c| Arc::clone(&c.sink))
                })
                .collect()
        };
        let geom_frame = json!({
            "type": "pane-geometry",
            "pane_id": pane_id,
            "cols": cols,
            "rows": rows,
        });
        for s in sinks {
            send_json(&*s, &geom_frame);
        }
    }

    /// Processes a chunk of PTY output for `pane_id`: normalizes reverse-video SGR via
    /// `AttachReverseVideo`, appends to `ReplayBuffer`, and delivers `pty-data` to all attached
    /// clients with `OutputWindow` flow control (`terminals.ts:152-165`).
    pub fn on_pty_output(&self, pane_id: &str, raw_data: &str) {
        let (deliveries, stalled_clients) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(att) = guard.attachments.get_mut(pane_id) else {
                return;
            };
            let is_display_query = raw_data == ASK_DISPLAY
                || raw_data.strip_prefix(FOCUS_ON) == Some(ASK_DISPLAY);
            let cleaned = if is_display_query {
                raw_data.to_string()
            } else {
                let c = att.reverse_video.push(raw_data);
                if c.is_empty() {
                    return;
                }
                att.replay.append(&c);
                c
            };
            let bytes = cleaned.len() as u64;
            let wire = wire_bytes(&cleaned) as u64;
            let member_ids: Vec<ClientId> = att.clients.iter().copied().collect();

            let mut deliveries = Vec::new();
            let mut stalled = Vec::new();
            for cid in member_ids {
                let Some(client) = guard.clients.get_mut(&cid) else {
                    continue;
                };
                if client.closing {
                    continue;
                }
                let buffered = client.sink.buffered_bytes();
                let over_hard = buffered >= BACKPRESSURE_HARD_LIMIT
                    || client
                        .output_windows
                        .get(pane_id)
                        .is_some_and(|w| w.pending().saturating_add(bytes) > OUTPUT_HARD_BYTES as u64);
                if over_hard {
                    stalled.push(cid);
                    continue;
                }
                let flow = client.output_windows.get_mut(pane_id).map(|w| {
                    let offset = w.write(bytes, wire);
                    json!({ "stream_id": w.id(), "offset": offset })
                });
                let mut frame = json!({
                    "type": "pty-data",
                    "pane_id": pane_id,
                    "data": cleaned,
                });
                if let Some(f) = flow {
                    frame["flow"] = f;
                }
                deliveries.push((Arc::clone(&client.sink), frame));
            }
            (deliveries, stalled)
        };

        for (sink, frame) in deliveries {
            send_json(&*sink, &frame);
        }
        for cid in stalled_clients {
            self.end_client(cid, Some((OUTPUT_STALLED_CLOSE_CODE, "output stalled")));
        }
        self.reconcile_output(pane_id, now_ms());
    }

    fn on_pty_closed(&self, pane_id: &str) {
        let sinks: Vec<Arc<dyn ClientSink>> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(mut att) = guard.attachments.remove(pane_id) else {
                return;
            };
            if let Some(h) = att.recovery_task.take() {
                h.abort();
            }
            if let Some(h) = att.reader_task.take() {
                h.abort();
            }
            let mut sinks = Vec::new();
            for cid in att.clients {
                if let Some(c) = guard.clients.get_mut(&cid) {
                    c.attached.shift_remove(pane_id);
                    c.output_windows.remove(pane_id);
                    c.output_recovering_sent.remove(pane_id);
                    c.conversation_interests.remove(pane_id);
                    sinks.push(Arc::clone(&c.sink));
                }
            }
            guard.recompute_conversation_monitor(pane_id);
            sinks
        };
        ovis_conv_dispatcher::forget_pane_transcript_state(pane_id);
        let exit_frame = json!({ "type": "pty-exit", "pane_id": pane_id });
        for sink in sinks {
            send_json(&*sink, &exit_frame);
        }
    }

    fn reconcile_all_outputs(&self, now: u64) {
        let pane_ids: Vec<String> = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.attachments.keys().cloned().collect()
        };
        for pane_id in pane_ids {
            self.reconcile_output(&pane_id, now);
        }
    }

    /// Evaluates `OutputWindow::check` for every client attached to `pane_id`:
    /// - `OutputVerdict::Pause`: emits `output-recovering` once (recover redraw, do NOT close early!).
    /// - `OutputVerdict::Stop`: closes the stalled client with `OUTPUT_STALLED_CLOSE_CODE` (4008).
    /// - `OutputVerdict::Flow`: clears recovering flag once caught up.
    pub fn reconcile_output(&self, pane_id: &str, now: u64) {
        let (recovering_sinks, stalled_clients) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(att) = guard.attachments.get(pane_id) else {
                return;
            };
            let alone = att.clients.len() == 1;
            let member_ids: Vec<ClientId> = att.clients.iter().copied().collect();

            let mut any_paused = false;
            let mut recovering_sinks = Vec::new();
            let mut stalled_clients = Vec::new();

            for cid in member_ids {
                let Some(client) = guard.clients.get_mut(&cid) else {
                    continue;
                };
                if client.closing {
                    continue;
                }
                let buffered = client.sink.buffered_bytes() as u64;
                if buffered as usize >= BACKPRESSURE_HARD_LIMIT {
                    stalled_clients.push(cid);
                    continue;
                }
                if let Some(win) = client.output_windows.get_mut(pane_id) {
                    match win.check(buffered, now, 0, alone) {
                        OutputVerdict::Stop => {
                            stalled_clients.push(cid);
                        }
                        OutputVerdict::Pause => {
                            any_paused = true;
                            if client.output_recovering_sent.insert(pane_id.to_string()) {
                                recovering_sinks.push(Arc::clone(&client.sink));
                            }
                        }
                        OutputVerdict::Flow => {
                            client.output_recovering_sent.remove(pane_id);
                        }
                    }
                }
            }
            if let Some(att) = guard.attachments.get_mut(pane_id) {
                att.recovering = any_paused;
            }
            (recovering_sinks, stalled_clients)
        };

        let recovering_frame = json!({
            "type": "output-recovering",
            "pane_id": pane_id,
        });
        for sink in recovering_sinks {
            send_json(&*sink, &recovering_frame);
        }
        for cid in stalled_clients {
            self.end_client(cid, Some((OUTPUT_STALLED_CLOSE_CODE, "output stalled")));
        }
    }

    fn end_client(&self, id: ClientId, close_reason: Option<(u16, &str)>) {
        let (sink_opt, teardowns) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(mut removed) = guard.clients.remove(&id) else {
                return;
            };
            removed.closing = true;
            let attached_panes: Vec<String> = removed.attached.keys().cloned().collect();
            let affected_conv: HashSet<String> = removed
                .conversation_interests
                .into_iter()
                .chain(removed.conversation_watches)
                .collect();

            let mut teardowns = Vec::new();
            for pane_id in attached_panes {
                let empty = if let Some(att) = guard.attachments.get_mut(&pane_id) {
                    att.clients.shift_remove(&id);
                    att.clients.is_empty()
                } else {
                    false
                };
                if empty {
                    if let Some(att) = guard.attachments.remove(&pane_id) {
                        teardowns.push(att);
                    }
                }
            }
            for pane_id in affected_conv {
                guard.recompute_conversation_monitor(&pane_id);
            }
            (Some(removed.sink), teardowns)
        };

        if let (Some(sink), Some((code, reason))) = (sink_opt, close_reason) {
            sink.close(code, reason);
        }
        for mut att in teardowns {
            let _ = att.input_tx.try_send(PtyInbound::Detach);
            if let Some(h) = att.reader_task.take() {
                h.abort();
            }
            if let Some(h) = att.recovery_task.take() {
                h.abort();
            }
        }
        if let Some(core) = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            tokio::spawn(async move {
                core.on_client_disconnected(CoreClientId(id.0)).await;
            });
        }
    }

    fn handle_herdr_event(self: &Arc<Self>, ev: Value) {
        let Some(params) = ev.get("params") else {
            return;
        };
        let ev_type = params.get("type").and_then(Value::as_str).unwrap_or("");
        let terminal_id = params.get("terminal").and_then(Value::as_str);
        match ev_type {
            // W0-7 (I-414): an exit must not kill a kept pane outright; enter bounded recovery
            // (herdr-core raw kinds `lost`/`finished` carry the same meaning).
            "terminal.exit" | "exit" | "lost" | "finished" => {
                if let Some(pane_id) = terminal_id {
                    self.begin_pty_recovery(pane_id, None);
                }
            }
            // Explicit removal / close is terminal: finalize immediately and emit pty-exit once.
            "terminal.removed" | "terminal.closed" | "removed" => {
                if let Some(pane_id) = terminal_id {
                    self.on_pty_closed(pane_id);
                }
            }
            _ => {
                debug!(event_type = ev_type, "herdr-core event observed");
            }
        }
        // Only broadcast a coalesced snapshot on structural/lifecycle/status events — never on
        // high-frequency PTY output / cursor / title / focus noise (avoids snapshot storms).
        let affects_snapshot = matches!(
            ev_type,
            "terminal.created"
                | "terminal.new"
                | "created"
                | "restarted"
                | "terminal.exit"
                | "exit"
                | "finished"
                | "lost"
                | "terminal.closed"
                | "terminal.removed"
                | "removed"
                | "terminal.label"
                | "terminal.renamed"
                | "labels"
                | "terminal.status"
                | "agent.status"
                | "pane.agent_status_changed"
                | "doc.changed"
                | "doc.set"
        );
        if affects_snapshot {
            self.schedule_snapshot_broadcast();
        }
        if let Some(core) = self.core.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            tokio::spawn(async move {
                core.tick_once().await;
            });
        }
    }
}

/// W0-7 (I-414): error text explicitly reporting that a terminal no longer exists.
fn is_terminal_not_found_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "not_found",
        "no_terminal",
        "terminal_not_found",
        "pane_not_found",
        "unknown terminal",
        "not found",
        "was removed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// W0-7 (I-414): `terminal.get` record confirms the pane is gone and not kept for respawn.
fn terminal_record_is_gone(info: &Value) -> bool {
    if info.is_null() {
        return true;
    }
    let keep = info.get("keep").and_then(Value::as_bool).unwrap_or(false);
    let state = info.get("state").and_then(Value::as_str).unwrap_or("");
    let exited = state.eq_ignore_ascii_case("finished")
        || state.eq_ignore_ascii_case("exited")
        || info.get("exit_code").is_some_and(|v| !v.is_null())
        || info.get("signal").is_some_and(|v| !v.is_null());
    !keep && exited
}

fn dispatch_hub_socket_actions(
    sockets: &Arc<Mutex<HashMap<SocketId, mpsc::Sender<HubSocketCmd>>>>,
    core_holder: &Arc<Mutex<Option<Arc<SessionCore>>>>,
    actions: Vec<SocketAction>,
) {
    for action in actions {
        match action {
            SocketAction::WriteAndClose { socket_id, payload } => {
                let tx = sockets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&socket_id);
                if let Some(tx) = tx {
                    let _ = tx.try_send(HubSocketCmd::WriteAndClose(payload));
                }
            }
            SocketAction::Destroy { socket_id } => {
                let tx = sockets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&socket_id);
                if let Some(tx) = tx {
                    let _ = tx.try_send(HubSocketCmd::Destroy);
                }
            }
            SocketAction::StartPendingTimer {
                pane_id,
                id,
                timeout_ms,
            } => {
                let socks = Arc::clone(sockets);
                let holder = Arc::clone(core_holder);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                    let core = holder.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(core) = core {
                        let acts = core.hub_on_pending_timeout(pane_id, id).await;
                        dispatch_hub_socket_actions(&socks, &holder, acts);
                    }
                });
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Helper functions (1:1 upstream rules)
// -----------------------------------------------------------------------------

fn agy_user_messages(turns: &[ConversationTurn]) -> Vec<(String, String, Option<u64>)> {
    let mut out = Vec::new();
    let mut seq = 0usize;
    let mut seen_by_ts_text: HashMap<(String, String), usize> = HashMap::new();
    for turn in turns.iter().filter(|turn| turn.role == TurnRole::User) {
        let text = turn
            .parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let ts_trimmed = turn.ts.as_deref().map(str::trim).unwrap_or("");
        let ts_ms = if ts_trimmed.is_empty() {
            None
        } else {
            parse_iso_ts_ms(ts_trimmed)
        };
        let turn_id = if ts_trimmed.is_empty() {
            agy_turn_id_fallback_seq(seq, text)
        } else {
            let entry = seen_by_ts_text
                .entry((ts_trimmed.to_owned(), text.to_owned()))
                .or_insert(0);
            let occ = *entry;
            *entry += 1;
            agy_turn_id_from_ts(occ, ts_trimmed, text)
        };
        seq += 1;
        out.push((turn_id, text.to_owned(), ts_ms));
    }
    out
}

/// Builds a page-slide-invariant deterministic turn key from `(ts, text)` and its per-page
/// occurrence index `occ` (always `0` for distinct millisecond timestamps, `0, 1, ...` only for
/// identical `(ts, text)` within the same millisecond). Because it does not depend on page-head
/// ordinal `seq`, evicting the oldest turn from a 50-turn sliding window never drifts remaining
/// turn IDs.
fn agy_turn_id_from_ts(occ: usize, ts: &str, text: &str) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agy-user-turn-ts\0");
    hasher.update(occ.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(ts.as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut id = format!("agy-turn-ts-{occ}-");
    use std::fmt::Write as _;
    for byte in digest {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

/// Fallback deterministic turn key when a user turn has no timestamp.
fn agy_turn_id_fallback_seq(seq: usize, text: &str) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"agy-user-turn-seq\0");
    hasher.update(seq.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut id = format!("agy-turn-seq-{seq}-");
    use std::fmt::Write as _;
    for byte in digest {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

fn parse_iso_ts_ms(ts: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(ts.trim())
        .ok()
        .and_then(|dt| u64::try_from(dt.timestamp_millis()).ok())
}

/// Read-only Agy watch idle correction (`watchIdleCorrection` in
/// `core/l1/herdr-client.mjs`): when an Agy pane is reported `working` but its member's
/// `work/runtime/mail-watch/<member>/watch.state.json` is `armed` with `"idle": true`
/// and an alive `watch.pid`, the pane is actually idle and waiting for mail.
fn agy_has_armed_idle_watch(cwd: &std::path::Path, pane_id: &str, pane_name: Option<&str>) -> bool {
    let base = cwd.join("work").join("runtime").join("mail-watch");
    let trimmed_name = pane_name.map(str::trim).filter(|n| !n.is_empty());
    if let Some(name) = trimmed_name {
        let dir = base.join(name);
        if dir.is_dir() {
            return watch_dir_is_armed_idle(&dir);
        }
    }
    let Ok(entries) = std::fs::read_dir(&base) else {
        return false;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let Ok(text) = std::fs::read_to_string(dir.join("watch.state.json")) else {
            continue;
        };
        let Ok(state) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let matches = state
            .get("pane")
            .and_then(Value::as_str)
            .is_some_and(|v| v == pane_id)
            || state
                .get("address")
                .and_then(Value::as_str)
                .is_some_and(|v| v == pane_id)
            || state
                .get("member")
                .and_then(Value::as_str)
                .is_some_and(|v| v == pane_id || trimmed_name.is_some_and(|name| v == name))
            || dir_name == pane_id
            || trimmed_name.is_some_and(|name| dir_name == name);
        if matches && watch_dir_is_armed_idle(&dir) {
            return true;
        }
    }
    false
}

fn watch_dir_is_armed_idle(dir: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("watch.state.json")) else {
        return false;
    };
    let Ok(state) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    if state.get("state").and_then(Value::as_str) != Some("armed") {
        return false;
    }
    if state.get("idle") != Some(&Value::Bool(true)) {
        return false;
    }
    let Ok(pid_text) = std::fs::read_to_string(dir.join("watch.pid")) else {
        return false;
    };
    let Ok(pid) = pid_text.trim().parse::<u32>() else {
        return false;
    };
    pid > 0 && process_is_alive_non_zombie(pid)
}

fn process_is_alive_non_zombie(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(end) = stat.rfind(')') else {
        return false;
    };
    let Some(state_char) = stat[end + 1..].trim_start().chars().next() else {
        return false;
    };
    state_char != 'Z'
}

fn apply_agy_watch_idle_correction(snapshot: &mut Value) {
    let Some(panes) = snapshot.get_mut("panes").and_then(Value::as_array_mut) else {
        return;
    };
    for pane in panes {
        if pane.get("agent").and_then(Value::as_str) != Some("agy")
            || pane.get("agent_status").and_then(Value::as_str) != Some("working")
        {
            continue;
        }
        let Some(cwd) = pane
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.trim().is_empty())
        else {
            continue;
        };
        let Some(pane_id) = pane.get("pane_id").and_then(Value::as_str) else {
            continue;
        };
        let pane_name = pane
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| pane.get("label").and_then(Value::as_str));
        if agy_has_armed_idle_watch(std::path::Path::new(cwd), pane_id, pane_name) {
            pane["agent_status"] = Value::String("done".to_owned());
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn watchable_pane(pane_id: &str) -> bool {
    pane_id.len() <= 256
        && !pane_id.trim().is_empty()
        && !pane_id.trim().starts_with('-')
        && !pane_id
            .chars()
            .any(|c| (c as u32) <= 0x1f || (c as u32) == 0x7f)
}

fn is_safe_js_integer(val: &Value) -> bool {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    if let Some(i) = val.as_i64() {
        return (-MAX_SAFE..=MAX_SAFE).contains(&i);
    }
    if let Some(u) = val.as_u64() {
        return u <= MAX_SAFE as u64;
    }
    if let Some(f) = val.as_f64() {
        return f.is_finite() && f.fract() == 0.0 && f.abs() <= MAX_SAFE as f64;
    }
    false
}

fn features_of(meta: &ClientMeta) -> Vec<String> {
    let mut features: Vec<String> = SERVER_FEATURES
        .iter()
        .filter(|&&f| f != "watch" && f != "fap-events")
        .map(|s| (*s).to_string())
        .collect();
    features.push("terminal-history".to_string());
    features.push("terminal-modes".to_string());
    if meta.machine_events {
        features.push("machine-events".to_string());
    }
    features
}

fn build_features_frame(
    meta: &ClientMeta,
    features: &[String],
    herdr_lifetime: Option<&str>,
    boot_id: &str,
) -> Value {
    let mut obj = json!({
        "type": "features",
        "features": features,
        "connection": meta.connection_id,
        "boot_id": boot_id,
        "server_time": now_ms(),
    });
    if let Some(life) = herdr_lifetime {
        obj["herdr_lifetime"] = json!(life);
    }
    if !meta.read_only {
        if let Ok(paste_dir) = std::env::var("OVIS_PASTE_DIR") {
            let trimmed = paste_dir.trim();
            if !trimmed.is_empty() {
                obj["paste_dir"] = json!(trimmed);
            }
        }
    }
    obj
}

fn send_json(sink: &dyn ClientSink, val: &Value) -> SendOutcome {
    sink.try_send(OutboundFrame::Text(val.to_string()))
}

fn send_error(sink: &dyn ClientSink, code: &str, message: &str, pane_id: Option<&str>) {
    let mut obj = json!({
        "type": "error",
        "code": code,
        "message": message,
    });
    if let Some(pid) = pane_id {
        obj["pane_id"] = json!(pid);
    }
    let _ = send_json(sink, &obj);
}

fn parse_hc_terminals(list_val: &Value) -> Vec<HcTerminal> {
    let Some(arr) = list_val.get("terminals").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Ok(term) = serde_json::from_value::<HcTerminal>(item.clone()) {
            out.push(term);
            continue;
        }
        // Fallback when `herdr-core` reports `id` instead of `address`.
        let mut normalized = item.clone();
        if let Some(obj) = normalized.as_object_mut() {
            if !obj.contains_key("address") {
                if let Some(id) = obj.get("id").or_else(|| obj.get("pane_id")).cloned() {
                    obj.insert("address".to_string(), id);
                }
            }
            obj.entry("cols".to_string()).or_insert_with(|| json!(120));
            obj.entry("rows".to_string()).or_insert_with(|| json!(40));
            obj.entry("cwd".to_string()).or_insert_with(|| json!(""));
            obj.entry("state".to_string()).or_insert_with(|| json!("live"));
        }
        if let Ok(term) = serde_json::from_value::<HcTerminal>(normalized) {
            out.push(term);
        } else {
            warn!("skipping unparseable terminal record from terminal.list");
        }
    }
    out
}

fn find_terminal(list_val: &Value, pane_id: &str) -> Option<Value> {
    list_val
        .get("terminals")
        .and_then(Value::as_array)?
        .iter()
        .find(|t| {
            t.get("address")
                .or_else(|| t.get("id"))
                .or_else(|| t.get("pane_id"))
                .and_then(Value::as_str)
                == Some(pane_id)
        })
        .cloned()
}

fn map_dispatcher_error(err: ConvDispatcherError) -> HttpReply {
    match err {
        ConvDispatcherError::ReadPending => {
            let mut reply = HttpReply::api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "conversation_read_pending",
                "The conversation could not be read; try again shortly.",
            );
            reply
                .headers
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            reply
        }
        ConvDispatcherError::HistoryChanged => HttpReply::api_error(
            StatusCode::CONFLICT,
            "history_changed",
            "the conversation's transcript changed; reload it from its newest turns",
        ),
        ConvDispatcherError::Unavailable { reason, .. } if reason == "pane_not_found" => {
            HttpReply::api_error(StatusCode::NOT_FOUND, "pane_not_found", reason)
        }
        ConvDispatcherError::Unavailable { reason, .. } => HttpReply::api_error(
            StatusCode::CONFLICT,
            "conversation_unavailable",
            reason,
        ),
        other => HttpReply::api_error(
            StatusCode::CONFLICT,
            "conversation_unavailable",
            other.to_string(),
        ),
    }
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    fn normalize(s: &str) -> &str {
        s.trim().trim_start_matches("W/").trim()
    }
    let target = normalize(etag);
    if_none_match
        .split(',')
        .any(|part| part.trim() == "*" || normalize(part) == target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{BoxFuture, HerdrEventStream};
    use ovis_conv_pagination::DeltaKind;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockSink {
        frames: Mutex<Vec<OutboundFrame>>,
        buffered: AtomicUsize,
        closed: Mutex<Option<(u16, String)>>,
    }

    impl MockSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                frames: Mutex::new(Vec::new()),
                buffered: AtomicUsize::new(0),
                closed: Mutex::new(None),
            })
        }

        fn set_buffered(&self, bytes: usize) {
            self.buffered.store(bytes, Ordering::SeqCst);
        }

        fn json_frames(&self) -> Vec<Value> {
            self.frames
                .lock()
                .unwrap()
                .iter()
                .filter_map(|f| match f {
                    OutboundFrame::Text(s) => serde_json::from_str::<Value>(s).ok(),
                    _ => None,
                })
                .collect()
        }

        fn close_info(&self) -> Option<(u16, String)> {
            self.closed.lock().unwrap().clone()
        }
    }

    impl ClientSink for MockSink {
        fn try_send(&self, frame: OutboundFrame) -> SendOutcome {
            if self.closed.lock().unwrap().is_some() {
                return SendOutcome::Closed;
            }
            self.frames.lock().unwrap().push(frame);
            SendOutcome::Sent
        }

        fn buffered_bytes(&self) -> usize {
            self.buffered.load(Ordering::SeqCst)
        }

        fn close(&self, code: u16, reason: &str) {
            *self.closed.lock().unwrap() = Some((code, reason.to_string()));
        }
    }

    struct MockHerdr {
        terminals: Mutex<Value>,
        attach_count: AtomicUsize,
        inbound_log: Arc<Mutex<Vec<PtyInbound>>>,
        pty_tx: Mutex<Option<mpsc::Sender<Bytes>>>,
    }

    impl MockHerdr {
        fn new(terminals: Value) -> Arc<Self> {
            Arc::new(Self {
                terminals: Mutex::new(terminals),
                attach_count: AtomicUsize::new(0),
                inbound_log: Arc::new(Mutex::new(Vec::new())),
                pty_tx: Mutex::new(None),
            })
        }
    }

    impl HerdrTransport for MockHerdr {
        fn call(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
            let method = method.to_string();
            let inbound_log = Arc::clone(&self.inbound_log);
            Box::pin(async move {
                match method.as_str() {
                    "hello" => Ok(json!({
                        "version": "0.1.23",
                        "generation": 42,
                        "core": { "id": "mock", "name": "herdr-core" },
                    })),
                    "terminal.list" => Ok(self.terminals.lock().unwrap().clone()),
                    "terminal.get" => {
                        let target = params
                            .get("terminal")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let list = self.terminals.lock().unwrap().clone();
                        list.get("terminals")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                arr.iter().find(|t| {
                                    t.get("address").and_then(Value::as_str) == Some(target)
                                        || t.get("id").and_then(Value::as_str) == Some(target)
                                })
                            })
                            .cloned()
                            .ok_or_else(|| anyhow!("terminal not found: {target}"))
                    }
                    "terminal.read" => Ok(json!({ "text": "" })),
                    "terminal.send" => {
                        if let Some(text) = params.get("text").and_then(Value::as_str) {
                            inbound_log
                                .lock()
                                .unwrap()
                                .push(PtyInbound::Data(Bytes::from(text.to_owned())));
                        }
                        Ok(json!({ "ok": true }))
                    }
                    "doc.get" => Err(anyhow!("doc not found")),
                    "terminal.put" => Ok(json!({ "path": "/remote/.ovis/put.png" })),
                    other => Err(anyhow!("unexpected method: {other}")),
                }
            })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        fn subscribe_events(&self) -> BoxFuture<'_, Result<HerdrEventStream>> {
            Box::pin(async {
                let (_tx, rx) = mpsc::channel(8);
                Ok(HerdrEventStream { rx })
            })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, Result<PtyStreamHandle>> {
            self.attach_count.fetch_add(1, Ordering::SeqCst);
            let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
            let (in_tx, mut in_rx) = mpsc::channel::<PtyInbound>(64);
            *self.pty_tx.lock().unwrap() = Some(out_tx);
            let log = Arc::clone(&self.inbound_log);
            tokio::spawn(async move {
                while let Some(msg) = in_rx.recv().await {
                    let is_detach = matches!(msg, PtyInbound::Detach);
                    log.lock().unwrap().push(msg);
                    if is_detach {
                        break;
                    }
                }
            });
            Box::pin(async move {
                Ok(PtyStreamHandle {
                    output_rx: out_rx,
                    input_tx: in_tx,
                    resize_rx: None,
                    initial_size: None,
                })
            })
        }
    }

    fn test_hub(herdr: Arc<dyn HerdrTransport>, dir: &std::path::Path) -> Arc<SessionHub> {
        test_hub_with_recovery(herdr, dir, PtyRecoveryLimits::default())
    }

    fn test_hub_with_recovery(
        herdr: Arc<dyn HerdrTransport>,
        dir: &std::path::Path,
        recovery: PtyRecoveryLimits,
    ) -> Arc<SessionHub> {
        let cfg = Arc::new(BackendConfig {
            version: "0.1.0-test".into(),
            boot_id: "boot-test".into(),
            unix_socket: dir.join("ovisd.sock"),
            runtime_dir: dir.join("rt"),
            state_dir: dir.join("state"),
            approvals_dir: dir.join("approvals"),
            ovis_seed_dir: None,
            herdr_socket: None,
            herdr_config_path: None,
        });
        SessionHub::new_with_recovery(
            cfg,
            herdr,
            BlockingPool::new(4, Duration::from_secs(5)),
            recovery,
        )
    }

    fn test_meta(conn_id: &str, read_only: bool) -> ClientMeta {
        ClientMeta {
            connection_id: conn_id.into(),
            read_only,
            bridge: false,
            machine_events: false,
            surface: None,
            ingress: None,
        }
    }

    #[tokio::test]
    async fn open_client_sends_features_then_snapshot_and_handles_ping_and_role() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({
            "terminals": [{
                "address": "p1",
                "cols": 120,
                "rows": 40,
                "cwd": "/work/app",
                "state": "live"
            }]
        }));
        let hub = test_hub(herdr, dir.path());
        let sink = MockSink::new();

        let cid = hub
            .open_client(test_meta("conn-1", false), sink.clone())
            .await
            .unwrap();

        let frames = sink.json_frames();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["type"], "features");
        assert_eq!(frames[0]["connection"], "conn-1");
        assert_eq!(frames[1]["type"], "snapshot");
        assert_eq!(frames[1]["snapshot"]["panes"].as_array().unwrap().len(), 1);
        assert_eq!(frames[1]["snapshot"]["panes"][0]["pane_id"], "p1");

        // ping -> pong
        hub.on_client_message(cid, Bytes::from_static(br#"{"type":"ping","id":7}"#), false)
            .await;
        // invalid ping -> error
        hub.on_client_message(
            cid,
            Bytes::from_static(br#"{"type":"ping","id":"bad"}"#),
            false,
        )
        .await;
        // role -> role-ack
        hub.on_client_message(
            cid,
            Bytes::from_static(br#"{"type":"role","mode":"observe"}"#),
            false,
        )
        .await;

        let frames = sink.json_frames();
        assert_eq!(frames[2], json!({ "type": "pong", "id": 7 }));
        assert_eq!(frames[3]["type"], "error");
        assert_eq!(frames[3]["code"], "invalid_ping");
        assert_eq!(frames[4], json!({ "type": "role-ack", "mode": "observe" }));
    }

    #[tokio::test]
    async fn attach_shares_pty_replays_to_joiner_and_routes_input_resize_detach() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({ "terminals": [] }));
        let hub = test_hub(herdr.clone(), dir.path());

        let sink1 = MockSink::new();
        let c1 = hub
            .open_client(test_meta("c1", false), sink1.clone())
            .await
            .unwrap();

        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"attach","pane_id":"p1","cols":120,"rows":40,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;
        assert_eq!(herdr.attach_count.load(Ordering::SeqCst), 1);

        // Emit live PTY output.
        hub.on_pty_output("p1", "hello-terminal\r\n");

        // Second client joins the same pane: must NOT call attach_pane again, and must get replay.
        let sink2 = MockSink::new();
        let c2 = hub
            .open_client(test_meta("c2", false), sink2.clone())
            .await
            .unwrap();
        hub.on_client_message(
            c2,
            Bytes::from_static(
                br#"{"type":"attach","pane_id":"p1","cols":120,"rows":40,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;
        assert_eq!(herdr.attach_count.load(Ordering::SeqCst), 1);

        let f2 = sink2.json_frames();
        let replay = f2
            .iter()
            .find(|f| f["type"] == "pty-data" && f["replay"] == true)
            .expect("joiner must receive replay pty-data");
        assert_eq!(replay["data"], "hello-terminal\r\n");
        assert!(replay["flow"]["stream_id"].is_string());

        // Input & resize from c1.
        hub.on_client_message(
            c1,
            Bytes::from_static(br#"{"type":"input","pane_id":"p1","text":"ls\n"}"#),
            false,
        )
        .await;
        hub.on_client_message(
            c1,
            Bytes::from_static(br#"{"type":"resize","pane_id":"p1","cols":132,"rows":50}"#),
            false,
        )
        .await;

        // Detach both -> triggers upstream Detach.
        hub.on_client_message(
            c1,
            Bytes::from_static(br#"{"type":"detach","pane_id":"p1"}"#),
            false,
        )
        .await;
        hub.on_client_message(
            c2,
            Bytes::from_static(br#"{"type":"detach","pane_id":"p1"}"#),
            false,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(40)).await;
        let inbound = herdr.inbound_log.lock().unwrap();
        assert!(inbound
            .iter()
            .any(|m| matches!(m, PtyInbound::Data(b) if &b[..] == b"ls\n")));
        assert!(inbound
            .iter()
            .any(|m| matches!(m, PtyInbound::Resize { cols: 132, rows: 50 })));
        assert!(inbound.iter().any(|m| matches!(m, PtyInbound::Detach)));
    }

    #[tokio::test]
    async fn slow_connection_emits_output_recovering_before_closing_at_hard_limit() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({ "terminals": [] }));
        let hub = test_hub(herdr, dir.path());

        let sink = MockSink::new();
        let c1 = hub
            .open_client(test_meta("slow", false), sink.clone())
            .await
            .unwrap();
        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"attach","pane_id":"p1","cols":80,"rows":24,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;

        // Push 300 KiB (>= OUTPUT_HIGH_BYTES = 256 KiB, < OUTPUT_HARD_BYTES = 1 MiB) without ack.
        let chunk = "x".repeat(300 * 1024);
        hub.on_pty_output("p1", &chunk);

        // Must emit `output-recovering` and NOT close early!
        let frames = sink.json_frames();
        assert!(
            frames
                .iter()
                .any(|f| f["type"] == "output-recovering" && f["pane_id"] == "p1"),
            "slow client must receive output-recovering first"
        );
        assert!(sink.close_info().is_none(), "must NOT close before hard limit");

        // Now exceed BACKPRESSURE_HARD_LIMIT -> must close with 4008.
        sink.set_buffered(BACKPRESSURE_HARD_LIMIT);
        hub.reconcile_output("p1", now_ms() + 100);
        assert_eq!(
            sink.close_info(),
            Some((OUTPUT_STALLED_CLOSE_CODE, "output stalled".to_string()))
        );
    }

    #[tokio::test]
    async fn conversation_watch_and_delta_backpressure_resync() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({ "terminals": [] }));
        let hub = test_hub(herdr, dir.path());

        let sink = MockSink::new();
        let c1 = hub
            .open_client(test_meta("conv", false), sink.clone())
            .await
            .unwrap();

        // Attached watch without attach -> not_attached error.
        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"conversation-watch","pane_id":"p1","enabled":true}"#,
            ),
            false,
        )
        .await;
        assert_eq!(sink.json_frames().last().unwrap()["code"], "not_attached");
        assert_eq!(hub.conversation_monitor_size("p1"), 0);

        // Detached watch succeeds and bumps monitor count to 1.
        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"conversation-watch","pane_id":"p1","enabled":true,"detached":true}"#,
            ),
            false,
        )
        .await;
        assert_eq!(hub.conversation_monitor_size("p1"), 1);

        // Notify conversation-changed.
        hub.notify_conversation("p1", "sig-1");
        assert_eq!(
            sink.json_frames().last().unwrap(),
            &json!({ "type": "conversation-changed", "pane_id": "p1", "signature": "sig-1" })
        );

        // Simulate backpressure >= OUTPUT_LOW_BYTES during delta -> marks dirty preview, drops delta.
        sink.set_buffered(OUTPUT_LOW_BYTES + 10);
        hub.notify_conversation_delta(&ConversationDeltaMessage {
            frame_type: "conversation-delta".into(),
            pane_id: "p1".into(),
            kind: Some(DeltaKind::Text),
            delta: Some("partial".into()),
            item_id: None,
            is_final: None,
            reset: None,
            resync: None,
        });
        // No delta delivered while backpressured.
        assert_eq!(
            sink.json_frames().last().unwrap()["type"],
            "conversation-changed"
        );

        // Buffer drains below OUTPUT_LOW_BYTES -> next delta emits resync first, then new delta.
        sink.set_buffered(0);
        hub.notify_conversation_delta(&ConversationDeltaMessage {
            frame_type: "conversation-delta".into(),
            pane_id: "p1".into(),
            kind: Some(DeltaKind::Text),
            delta: Some("fresh".into()),
            item_id: None,
            is_final: None,
            reset: None,
            resync: None,
        });
        let frames = sink.json_frames();
        let len = frames.len();
        assert_eq!(
            frames[len - 2],
            json!({ "type": "conversation-delta", "pane_id": "p1", "reset": true, "resync": true })
        );
        assert_eq!(frames[len - 1]["delta"], "fresh");

        // Close client -> monitor count returns to 0.
        hub.close_client(c1, 1000);
        assert_eq!(hub.conversation_monitor_size("p1"), 0);
    }

    #[tokio::test]
    async fn conversation_get_uses_process_evidence_and_returns_etag_304_search_summary() {
        let dir = tempfile::tempdir().unwrap();
        let claude_cfg = dir.path().join(".claude");
        let work_cwd = dir.path().join("work-app");
        std::fs::create_dir_all(&work_cwd).unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let proj_key = ovis_claude_store::paths::claude_project_dir(&work_cwd.to_string_lossy());
        let proj_dir = claude_cfg.join("projects").join(proj_key);
        std::fs::create_dir_all(&proj_dir).unwrap();
        let transcript = proj_dir.join(format!("{sid}.jsonl"));
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","uuid":"u1","timestamp":"2026-12-14T10:00:00Z","message":{"role":"user","content":"search needle alpha"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-12-14T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"hello back from claude"}]}}"#,
                "\n"
            ),
        )
        .unwrap();

        // Point CLAUDE_CONFIG_DIR at our isolated tempdir for this test.
        // SAFETY: single-test env var isolated to temp dir.
        unsafe {
            std::env::set_var("CLAUDE_CONFIG_DIR", &claude_cfg);
        }

        let herdr = MockHerdr::new(json!({
            "terminals": [
                {
                    "address": "p1",
                    "cols": 120,
                    "rows": 40,
                    "cwd": work_cwd.to_string_lossy(),
                    "state": "live",
                    "agent": "claude",
                    "foreground": {
                        "pid": 424242,
                        "name": "claude",
                        "argv": ["claude", "--resume", sid],
                        "cwd": work_cwd.to_string_lossy()
                    }
                },
                {
                    "address": "p-no-proc",
                    "cols": 120,
                    "rows": 40,
                    "cwd": work_cwd.to_string_lossy(),
                    "state": "live",
                    "agent": "claude",
                    "labels": { "ovis.transcript_path": transcript.to_string_lossy() }
                }
            ]
        }));
        let hub = test_hub(herdr, dir.path());

        let r1 = hub
            .conversation_get("p1", &ConversationQuery::default(), None)
            .await;
        assert_eq!(
            r1.status,
            StatusCode::OK,
            "unexpected status body={}",
            String::from_utf8_lossy(&r1.body)
        );
        let etag = r1
            .headers
            .get(header::ETAG)
            .expect("ETag header")
            .to_str()
            .unwrap()
            .to_string();
        let r1_xst = r1
            .headers
            .get("x-server-time")
            .expect("200 OK must include x-server-time header")
            .to_str()
            .unwrap();
        assert!(r1_xst.contains('T') && r1_xst.ends_with('Z'));
        let v1: Value = serde_json::from_slice(&r1.body).unwrap();
        let st1 = v1["server_time"]
            .as_str()
            .expect("200 OK JSON must include ISO-8601 server_time");
        assert!(st1.contains('T') && st1.ends_with('Z'));

        let r2 = hub
            .conversation_get("p1", &ConversationQuery::default(), Some(&etag))
            .await;
        assert_eq!(r2.status, StatusCode::NOT_MODIFIED);
        assert!(r2.body.is_empty());
        let r2_xst = r2
            .headers
            .get("x-server-time")
            .expect("304 Not Modified must include x-server-time header")
            .to_str()
            .unwrap();
        assert!(r2_xst.contains('T') && r2_xst.ends_with('Z'));

        // Search & summary via dispatcher.
        let r_search = hub
            .conversation_search("p1", &SearchQuery { q: Some("needle".into()) })
            .await;
        assert_eq!(r_search.status, StatusCode::OK);
        let v_search: Value = serde_json::from_slice(&r_search.body).unwrap();
        assert!(!v_search["matches"].as_array().unwrap().is_empty());

        let r_sum = hub.pane_summaries(&["p1".to_string()]).await;
        assert_eq!(r_sum.status, StatusCode::OK);
        let v_sum: Value = serde_json::from_slice(&r_sum.body).unwrap();
        assert_eq!(v_sum["summaries"]["p1"]["role"], "assistant");

        // Pane without live process evidence falls back to `200 OK` + `source: "scrollback"` (never reads fake label).
        let r_scroll = hub
            .conversation_get("p-no-proc", &ConversationQuery::default(), None)
            .await;
        assert_eq!(r_scroll.status, StatusCode::OK);
        let v_scroll: Value = serde_json::from_slice(&r_scroll.body).unwrap();
        assert_eq!(v_scroll["source"], "scrollback");

        let r404 = hub
            .conversation_get("missing", &ConversationQuery::default(), None)
            .await;
        assert_eq!(r404.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pane_moved_migrates_attachment_and_conversation_watch() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({ "terminals": [] }));
        let hub = test_hub(herdr, dir.path());

        let sink = MockSink::new();
        let c1 = hub
            .open_client(test_meta("move", false), sink.clone())
            .await
            .unwrap();
        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"attach","pane_id":"p-old","cols":80,"rows":24,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;
        hub.on_client_message(
            c1,
            Bytes::from_static(
                br#"{"type":"conversation-watch","pane_id":"p-old","enabled":true}"#,
            ),
            false,
        )
        .await;
        assert_eq!(hub.conversation_monitor_size("p-old"), 1);

        hub.on_pane_moved("p-old", "p-new");
        assert_eq!(hub.conversation_monitor_size("p-old"), 0);
        assert_eq!(hub.conversation_monitor_size("p-new"), 1);

        hub.notify_conversation("p-new", "sig-moved");
        assert_eq!(
            sink.json_frames().last().unwrap(),
            &json!({ "type": "conversation-changed", "pane_id": "p-new", "signature": "sig-moved" })
        );
    }

    #[tokio::test]
    async fn pane_image_post_writes_local_paste_dir_and_falls_back_to_terminal_put() {
        let dir = tempfile::tempdir().unwrap();
        let local_ws = dir.path().join("ws");
        std::fs::create_dir_all(&local_ws).unwrap();
        // Minimal valid 1x1 PNG header bytes accepted by `image_type`.
        let png_b64 = base64::engine::general_purpose::STANDARD
            .encode(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");

        let herdr = MockHerdr::new(json!({
            "terminals": [
                { "address": "p-local", "cols": 80, "rows": 24, "cwd": local_ws.to_string_lossy(), "state": "live" },
                { "address": "p-remote", "cols": 80, "rows": 24, "cwd": "", "state": "live" }
            ]
        }));
        let hub = test_hub(herdr, dir.path());

        let local_body = Bytes::from(
            json!({
                "pane_id": "p-local",
                "content_type": "image/png",
                "data_base64": png_b64,
            })
            .to_string(),
        );
        let r_local = hub.pane_image_post(&local_body).await;
        assert_eq!(r_local.status, StatusCode::OK);
        let v_local: Value = serde_json::from_slice(&r_local.body).unwrap();
        assert_eq!(v_local["ok"], true);
        let saved_path = v_local["path"].as_str().unwrap();
        assert!(std::path::Path::new(saved_path).is_file());

        let remote_body = Bytes::from(
            json!({
                "pane_id": "p-remote",
                "content_type": "image/png",
                "data_base64": png_b64,
            })
            .to_string(),
        );
        let r_remote = hub.pane_image_post(&remote_body).await;
        assert_eq!(r_remote.status, StatusCode::OK);
        let v_remote: Value = serde_json::from_slice(&r_remote.body).unwrap();
        assert_eq!(v_remote["path"], "/remote/.ovis/put.png");
    }

    #[tokio::test]
    async fn m34_close_pane_clears_pending_approval_and_releases_hook_to_terminal() {
        use ovis_approvals_hub::{format_request_line, new_nonce};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
        use tokio::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let herdr = MockHerdr::new(json!({
            "terminals": [
                {
                    "address": "p-close",
                    "cols": 80,
                    "rows": 24,
                    "cwd": dir.path().to_string_lossy(),
                    "state": "live",
                    "argv": ["claude"],
                    "status": { "state": "waiting", "app": "claude" },
                    "foreground": { "pid": 1001, "name": "claude", "argv": ["claude"] }
                }
            ]
        }));
        let hub = test_hub(herdr, dir.path());
        hub.start().await.expect("hub start");
        assert_eq!(hub.approvals_health()["ok"], true);

        let hooked = hub
            .prepare_launch_args(
                "claude",
                "p-close",
                Some(vec!["--model".to_string(), "opus".to_string()]),
                Some("2.1.300".to_string()),
                Some(dir.path().to_path_buf()),
            )
            .await
            .expect("claude hooked args");
        assert!(hooked.iter().any(|a| a == "--settings"));

        let approvals_dir = dir.path().join("approvals");
        let sock_path = approvals_dir.join("hub.sock");
        assert!(sock_path.exists(), "hub.sock must be listening");
        let key_path = std::fs::read_dir(&approvals_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("key"))
            .expect("generated .key file");
        let key = std::fs::read_to_string(&key_path).unwrap().trim().to_string();

        let nonce = new_nonce().expect("nonce");
        let event = json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": { "command": "rm -rf /tmp/demo", "description": "Test close release" }
        })
        .to_string();
        let req_line =
            format_request_line(&key, &nonce, &event, Some(u64::from(std::process::id())))
                .expect("format request");

        let mut client = UnixStream::connect(&sock_path)
            .await
            .expect("connect hub.sock");
        client.write_all(req_line.as_bytes()).await.unwrap();
        client.flush().await.unwrap();

        // Wait until the single unified SessionCore ApprovalHub holds the approval.
        let core = hub.ensure_core().expect("core");
        let mut held = Vec::new();
        for _ in 0..40 {
            held = core.held_approvals("p-close").await;
            if !held.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            held.len(),
            1,
            "expected 1 held approval in SessionCore before pane close, got {held:?}"
        );

        // Simulate POST /api/pane/close -> hub.forget_pane("p-close").
        hub.forget_pane("p-close").await;

        // 1. Hook connection must be released immediately (EOF or release line, never hung).
        let mut reader = TokioBufReader::new(client);
        let mut reply_line = String::new();
        let read_res = tokio::time::timeout(
            Duration::from_millis(800),
            reader.read_line(&mut reply_line),
        )
        .await
        .expect("hook connection must be released promptly when pane closes")
        .expect("read from hub.sock");
        // Either EOF (0 bytes) or an explicit release/fallback frame is valid to return control to terminal.
        assert!(
            read_res == 0 || !reply_line.is_empty(),
            "expected hook to be released back to terminal"
        );

        // 2. Held approval must be cleared from SessionCore ApprovalHub.
        let held_after = core.held_approvals("p-close").await;
        assert!(
            held_after.is_empty(),
            "pending approval must be cleared after pane close, got {held_after:?}"
        );

        hub.stop().await;
    }

    #[tokio::test]
    async fn m33_s22_s24_watch_read_refusal_non_canonical_and_health_role() {
        use axum::http::{HeaderMap, HeaderValue};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // S24: multi-header conflict fail-closed.
        let mut h_multi = HeaderMap::new();
        h_multi.append("x-codinghub-role", HeaderValue::from_static("drive"));
        h_multi.append("x-codinghub-role", HeaderValue::from_static("watch"));
        assert!(!crate::routes::ws::is_drive_role_header(&h_multi));
        assert_eq!(crate::routes::ws::resolved_role_name(&h_multi), "watch");

        let mut h_dup_drive = HeaderMap::new();
        h_dup_drive.append("x-codinghub-role", HeaderValue::from_static("drive"));
        h_dup_drive.append("x-codinghub-role", HeaderValue::from_static("drive"));
        assert!(!crate::routes::ws::is_drive_role_header(&h_dup_drive));

        let mut h_single = HeaderMap::new();
        h_single.insert("x-codinghub-role", HeaderValue::from_static("drive"));
        assert!(crate::routes::ws::is_drive_role_header(&h_single));
        assert_eq!(crate::routes::ws::resolved_role_name(&h_single), "drive");

        let dir = tempfile::tempdir().unwrap();
        struct FailingHerdr;
        impl HerdrTransport for FailingHerdr {
            fn call(&self, method: &str, _params: Value) -> crate::state::BoxFuture<'_, Result<Value>> {
                let m = method.to_owned();
                Box::pin(async move { anyhow::bail!("herdr offline ({m})") })
            }
            fn socket_path(&self) -> Option<std::path::PathBuf> {
                None
            }
            fn attach_pane(
                &self,
                _pane_id: &str,
                _opts: crate::state::PtyAttachOpts,
            ) -> crate::state::BoxFuture<'_, Result<crate::state::PtyStreamHandle>> {
                Box::pin(async { anyhow::bail!("herdr offline") })
            }
            fn subscribe_events(
                &self,
            ) -> crate::state::BoxFuture<'_, Result<crate::state::HerdrEventStream>> {
                Box::pin(async { anyhow::bail!("herdr offline") })
            }
        }
        let cfg = BackendConfig {
            version: "0.1.0-test".to_string(),
            boot_id: "boot-m33-test".to_string(),
            unix_socket: dir.path().join("ovisd.sock"),
            runtime_dir: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            approvals_dir: dir.path().join("approvals"),
            ovis_seed_dir: None,
            herdr_socket: Some(dir.path().join("herdr.sock")),
            herdr_config_path: None,
        };
        let state = crate::state::AppState::new(cfg, Arc::new(FailingHerdr));
        let app = crate::routes::build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn raw_get(addr: std::net::SocketAddr, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
            for (k, v) in headers {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).await.unwrap();
            let status = raw
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let body = raw
                .split_once("\r\n\r\n")
                .map(|(_, b)| b.to_string())
                .unwrap_or_default();
            (status, body)
        }

        // M33: every watch-forbidden read returns 403 read_only.
        for path in [
            "/api/fs/stat?path=/etc/passwd",
            "/api/fs/file?path=/etc/passwd",
            "/api/fs/text?path=/etc/passwd",
            "/api/workspace/directories",
            "/api/workspace/diff/files",
            "/api/workspace/pr",
            "/api/workspace/pr/log",
            "/api/sessions/history",
            "/api/agent/commands",
            "/api/pane/commands",
            "/api/pane/files",
            "/api/pane/docs",
            "/api/plugin/action",
            "/api/worktree/list",
            "/api/worktree/inventory",
            "/api/relay/pairings",
            "/api/agents/models",
            "/api/machines/pc1/fs/file",
        ] {
            let (status, _) = raw_get(addr, path, &[("X-CodingHub-Role", "watch")]).await;
            assert_eq!(status, 403, "watch must be refused on {path}");
        }

        // S24 over HTTP: conflicting X-CodingHub-Role headers fail closed to watch -> 403.
        let (conflict_status, _) = raw_get(
            addr,
            "/api/fs/stat?path=/etc/passwd",
            &[("X-CodingHub-Role", "drive"), ("X-CodingHub-Role", "watch")],
        )
        .await;
        assert_eq!(conflict_status, 403, "conflicting role headers must fail closed");

        // M33: non-canonical API paths return 404.
        for bad_path in ["/api//fs/stat", "/api/session/", "/api/fs%2fstat"] {
            let (status, _) = raw_get(addr, bad_path, &[("X-CodingHub-Role", "drive")]).await;
            assert_eq!(status, 404, "non-canonical path must return 404: {bad_path}");
        }

        // S22: /api/health reports real role and real herdr failure (no hardcoded standalone/drive).
        let (st_watch, body_watch) =
            raw_get(addr, "/api/health", &[("X-CodingHub-Role", "watch")]).await;
        assert_eq!(st_watch, 200);
        let val: Value = serde_json::from_str(&body_watch).unwrap();
        assert_eq!(val["auth"]["role"], "watch");
        assert_eq!(val["herdr"]["ok"], false);
        assert!(val["herdr"]["error"].as_str().is_some());
        assert_eq!(val["web_ui"]["boot_id"], "boot-m33-test");

        let (st_drive, body_drive) =
            raw_get(addr, "/api/health", &[("X-CodingHub-Role", "drive")]).await;
        assert_eq!(st_drive, 200);
        let val_d: Value = serde_json::from_str(&body_drive).unwrap();
        assert_eq!(val_d["auth"]["role"], "drive");

        server.abort();
    }

    #[tokio::test]
    async fn m35_restart_changes_boot_id_and_connection_in_features_frame() {
        let dir = tempfile::tempdir().unwrap();
        let make_hub = |boot_id: &str| {
            let cfg = BackendConfig {
                version: "0.1.0-test".to_string(),
                boot_id: boot_id.to_string(),
                unix_socket: dir.path().join("ovisd.sock"),
                runtime_dir: dir.path().to_path_buf(),
                state_dir: dir.path().join("state"),
                approvals_dir: dir.path().join("approvals"),
                ovis_seed_dir: None,
                herdr_socket: Some(dir.path().join("herdr.sock")),
                herdr_config_path: None,
            };
            let herdr = MockHerdr::new(json!({ "terminals": [] }));
            SessionHub::new(
                Arc::new(cfg),
                herdr,
                BlockingPool::new(4, Duration::from_secs(2)),
            )
        };

        let hub1 = make_hub("boot-instance-1");
        let sink1 = MockSink::new();
        let _c1 = hub1
            .open_client(test_meta("conn-1", false), sink1.clone())
            .await
            .unwrap();
        let f1 = sink1
            .json_frames()
            .into_iter()
            .find(|v| v["type"] == "features")
            .expect("features frame 1");
        assert_eq!(f1["boot_id"], "boot-instance-1");
        assert_eq!(f1["connection"], "conn-1");

        let hub2 = make_hub("boot-instance-2");
        let sink2 = MockSink::new();
        let _c2 = hub2
            .open_client(test_meta("conn-2", false), sink2.clone())
            .await
            .unwrap();
        let f2 = sink2
            .json_frames()
            .into_iter()
            .find(|v| v["type"] == "features")
            .expect("features frame 2");
        assert_eq!(f2["boot_id"], "boot-instance-2");
        assert_eq!(f2["connection"], "conn-2");
        assert_ne!(f1["boot_id"], f2["boot_id"]);
        assert_ne!(f1["connection"], f2["connection"]);
    }

    #[tokio::test]
    async fn c793_keep_size_uses_real_geometry_resize_clears_keep_size_and_frame_resize_broadcasts() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({
            "terminals": [{
                "address": "p-keep",
                "cols": 160,
                "rows": 48,
                "cwd": "/tmp",
                "state": "live",
            }]
        }));
        let hub = test_hub(herdr.clone(), dir.path());
        let sink = MockSink::new();
        let cid = hub
            .open_client(test_meta("conn-c793", false), sink.clone())
            .await
            .unwrap();

        // 1. Attach with keep_size: true and a smaller browser viewport (80x24):
        //    must use real terminal.get geometry (160x48) instead of lying (80x24)!
        hub.on_client_message(
            cid,
            Bytes::from(
                json!({
                    "type": "attach",
                    "pane_id": "p-keep",
                    "cols": 80,
                    "rows": 24,
                    "keep_size": true,
                })
                .to_string(),
            ),
            false,
        )
        .await;
        let geom1 = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|v| v["type"] == "pane-geometry" && v["pane_id"] == "p-keep")
            .expect("initial pane-geometry");
        assert_eq!(geom1["cols"], 160);
        assert_eq!(geom1["rows"], 48);

        // 2. Explicit interactive resize must clear keep_size and take effect!
        hub.on_client_message(
            cid,
            Bytes::from(
                json!({
                    "type": "resize",
                    "pane_id": "p-keep",
                    "cols": 120,
                    "rows": 36,
                })
                .to_string(),
            ),
            false,
        )
        .await;
        let geom2 = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|v| v["type"] == "pane-geometry" && v["pane_id"] == "p-keep")
            .expect("resized pane-geometry");
        assert_eq!(geom2["cols"], 120);
        assert_eq!(geom2["rows"], 36);

        // 3. Downstream herdr-core FRAME_RESIZE broadcasts updated pane-geometry!
        hub.on_pty_resized("p-keep", 180, 52);
        let geom3 = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|v| v["type"] == "pane-geometry" && v["pane_id"] == "p-keep")
            .expect("herdr-pushed pane-geometry");
        assert_eq!(geom3["cols"], 180);
        assert_eq!(geom3["rows"], 52);
    }

    #[tokio::test]
    async fn c794_already_attached_no_replay_and_drives_no_redundant_pane_geometry() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = MockHerdr::new(json!({
            "terminals": [{
                "address": "p-drive",
                "cols": 100,
                "rows": 30,
                "cwd": "/tmp",
                "state": "live",
            }]
        }));
        let hub = test_hub(herdr, dir.path());
        let sink = MockSink::new();
        let cid = hub
            .open_client(test_meta("c-drive", false), sink.clone())
            .await
            .unwrap();
        hub.on_client_message(
            cid,
            Bytes::from(r#"{"type":"role","mode":"interact"}"#),
            false,
        )
        .await;

        // 1. Initial driving attach (`is_interact && !keep_size`): MUST NOT emit redundant pane-geometry.
        hub.on_client_message(
            cid,
            Bytes::from(
                r#"{"type":"attach","pane_id":"p-drive","cols":100,"rows":30,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;
        assert!(
            !sink
                .json_frames()
                .iter()
                .any(|v| v["type"] == "pane-geometry" && v["pane_id"] == "p-drive"),
            "driving attach must not emit redundant pane-geometry"
        );

        // Emit some live PTY output into replay buffer and capture original stream_id.
        hub.on_pty_output("p-drive", "hello-live-line\r\n");
        let first_stream_id = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|v| v["type"] == "pty-data" && v["pane_id"] == "p-drive")
            .expect("first live pty-data")["flow"]["stream_id"]
            .clone();
        assert!(first_stream_id.is_string());
        let before_count = sink.json_frames().len();

        // 2. Re-attach on ALREADY attached client: MUST NOT replay or reset OutputWindow stream_id.
        hub.on_client_message(
            cid,
            Bytes::from(
                r#"{"type":"attach","pane_id":"p-drive","cols":100,"rows":30,"flow_control":"ack"}"#,
            ),
            false,
        )
        .await;
        let new_frames: Vec<Value> = sink.json_frames().into_iter().skip(before_count).collect();
        assert!(
            !new_frames
                .iter()
                .any(|v| v["type"] == "pty-data" && v["replay"] == true),
            "already_attached re-attach must not emit pty-data replay: {new_frames:?}"
        );
        // Next live output must still carry original stream_id (OutputWindow not reset).
        hub.on_pty_output("p-drive", "after-reattach\r\n");
        let last_pty = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|v| v["type"] == "pty-data" && v["pane_id"] == "p-drive")
            .expect("live pty-data after re-attach");
        assert_eq!(last_pty["flow"]["stream_id"], first_stream_id);
    }

    // -------------------------------------------------------------------------
    // W0-7 (I-414): bounded PTY reattach recovery mocks & tests
    // -------------------------------------------------------------------------

    #[derive(Clone)]
    enum RecoveryAttachOutcome {
        Ok,
        Fail(String),
    }

    struct RecoveryHerdrState {
        attach_steps: std::collections::VecDeque<RecoveryAttachOutcome>,
        default_attach: RecoveryAttachOutcome,
        get_steps: std::collections::VecDeque<Result<Value, String>>,
        default_get: Result<Value, String>,
        attach_calls: usize,
        get_calls: usize,
        out_txs: Vec<mpsc::Sender<Bytes>>,
    }

    struct RecoveryHerdr {
        state: Mutex<RecoveryHerdrState>,
    }

    impl RecoveryHerdr {
        fn new(
            attach_steps: Vec<RecoveryAttachOutcome>,
            get_steps: Vec<Result<Value, String>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(RecoveryHerdrState {
                    attach_steps: attach_steps.into(),
                    default_attach: RecoveryAttachOutcome::Ok,
                    get_steps: get_steps.into(),
                    default_get: Ok(json!({"address": "p1", "state": "live", "keep": true})),
                    attach_calls: 0,
                    get_calls: 0,
                    out_txs: Vec::new(),
                }),
            })
        }

        /// First attach succeeds (the initial client), every later attach fails and
        /// `terminal.get` always answers `get_result`.
        fn fail_after_initial(get_result: Result<Value, String>) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(RecoveryHerdrState {
                    attach_steps: vec![RecoveryAttachOutcome::Ok].into(),
                    default_attach: RecoveryAttachOutcome::Fail("no_terminal".into()),
                    get_steps: std::collections::VecDeque::new(),
                    default_get: get_result,
                    attach_calls: 0,
                    get_calls: 0,
                    out_txs: Vec::new(),
                }),
            })
        }

        fn attach_calls(&self) -> usize {
            self.state.lock().unwrap().attach_calls
        }

        fn get_calls(&self) -> usize {
            self.state.lock().unwrap().get_calls
        }

        /// Drops every stored output sender -> the current reader's `output_rx` closes (EOF).
        fn close_streams(&self) {
            self.state.lock().unwrap().out_txs.clear();
        }

        fn latest_out_tx(&self) -> Option<mpsc::Sender<Bytes>> {
            self.state.lock().unwrap().out_txs.last().cloned()
        }

        fn attachment_generation(&self, hub: &SessionHub, pane_id: &str) -> Option<u64> {
            hub.inner
                .lock()
                .unwrap()
                .attachments
                .get(pane_id)
                .map(|att| att.stream_generation)
        }
    }

    impl HerdrTransport for RecoveryHerdr {
        fn call(&self, method: &str, _params: Value) -> BoxFuture<'_, Result<Value>> {
            let method = method.to_string();
            Box::pin(async move {
                match method.as_str() {
                    "hello" => Ok(json!({
                        "version": "0.1.23",
                        "generation": 7,
                        "core": { "id": "mock", "name": "herdr-core" },
                    })),
                    "terminal.list" => Ok(json!({ "terminals": [] })),
                    "terminal.get" => {
                        let mut st = self.state.lock().unwrap();
                        st.get_calls += 1;
                        if let Some(step) = st.get_steps.pop_front() {
                            step.map_err(|msg| anyhow!(msg))
                        } else {
                            st.default_get.clone().map_err(|msg| anyhow!(msg))
                        }
                    }
                    "terminal.send" => Ok(json!({ "ok": true })),
                    "doc.get" => Err(anyhow!("doc not found")),
                    other => Err(anyhow!("unexpected method: {other}")),
                }
            })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        fn subscribe_events(&self) -> BoxFuture<'_, Result<HerdrEventStream>> {
            Box::pin(async {
                let (_tx, rx) = mpsc::channel(8);
                Ok(HerdrEventStream { rx })
            })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, Result<PtyStreamHandle>> {
            let (failure, channels) = {
                let mut st = self.state.lock().unwrap();
                st.attach_calls += 1;
                let outcome = st
                    .attach_steps
                    .pop_front()
                    .unwrap_or_else(|| st.default_attach.clone());
                match outcome {
                    RecoveryAttachOutcome::Fail(msg) => (Some(msg), None),
                    RecoveryAttachOutcome::Ok => {
                        let (out_tx, out_rx) = mpsc::channel::<Bytes>(64);
                        let (in_tx, in_rx) = mpsc::channel::<PtyInbound>(64);
                        st.out_txs.push(out_tx);
                        (None, Some((out_rx, in_tx, in_rx)))
                    }
                }
            };
            Box::pin(async move {
                match (failure, channels) {
                    (Some(msg), _) => Err(anyhow!(msg)),
                    (None, Some((output_rx, input_tx, _in_rx))) => Ok(PtyStreamHandle {
                        output_rx,
                        input_tx,
                        resize_rx: None,
                        initial_size: None,
                    }),
                    (None, None) => unreachable!("attach outcome produced no handle"),
                }
            })
        }
    }

    async fn attach_client(
        hub: &Arc<SessionHub>,
        conn: &str,
        read_only: bool,
        pane: &str,
    ) -> (ClientId, Arc<MockSink>) {
        let sink = MockSink::new();
        let id = hub
            .open_client(test_meta(conn, read_only), sink.clone())
            .await
            .unwrap();
        let msg = json!({
            "type": "attach",
            "pane_id": pane,
            "cols": 120,
            "rows": 40,
            "flow_control": "ack",
        });
        hub.on_client_message(id, Bytes::from(msg.to_string()), false)
            .await;
        (id, sink)
    }

    async fn wait_for_frame<F: Fn(&Value) -> bool>(
        sink: &Arc<MockSink>,
        pred: F,
        timeout: Duration,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(found) = sink.json_frames().into_iter().find(|f| pred(f)) {
                return found;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for frame; got {:?}",
                    sink.json_frames()
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_until<F: Fn() -> bool>(what: &str, timeout: Duration, cond: F) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if cond() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting until {what}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn pty_recovery_reattaches_after_keep_respawn_gap() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = RecoveryHerdr::new(
            vec![
                RecoveryAttachOutcome::Ok,
                RecoveryAttachOutcome::Fail("no_terminal".into()),
                RecoveryAttachOutcome::Fail("no_terminal".into()),
                RecoveryAttachOutcome::Ok,
            ],
            vec![
                Ok(json!({"address": "p1", "state": "live", "keep": true})),
                Ok(json!({"address": "p1", "state": "live", "keep": true})),
            ],
        );
        let hub = test_hub_with_recovery(
            herdr.clone(),
            dir.path(),
            PtyRecoveryLimits {
                window: Duration::from_secs(3),
                backoff_ms: &[20, 20, 20, 20],
                rpc_timeout: Duration::from_millis(200),
            },
        );
        let (_interact_id, sink_interact) = attach_client(&hub, "ci", false, "p1").await;
        let (_observe_id, sink_observe) = attach_client(&hub, "co", true, "p1").await;
        assert_eq!(herdr.attach_calls(), 1);

        // Old stream ends (keep + SIGKILL): EOF enters recovery, never pty-exit.
        herdr.close_streams();
        let not_ready = wait_for_frame(
            &sink_interact,
            |f| f["type"] == "input-ready" && f["ready"] == false,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(not_ready["pane_id"], "p1");
        wait_for_frame(
            &sink_interact,
            |f| f["type"] == "input-ready" && f["ready"] == true,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(
            herdr.attach_calls(),
            4,
            "two no_terminal failures then the third attach succeeds"
        );
        assert!(
            herdr.get_calls() >= 2,
            "each failed attach must confirm keep=true via terminal.get"
        );
        assert!(
            !sink_interact
                .json_frames()
                .iter()
                .any(|f| f["type"] == "pty-exit"),
            "must never emit pty-exit inside the keep respawn gap"
        );
        assert!(
            !sink_observe
                .json_frames()
                .iter()
                .any(|f| f["type"] == "input-ready"),
            "observe clients must never receive input-ready"
        );

        // New stream delivers pty-data to the interactive client.
        let tx = herdr.latest_out_tx().expect("reattached stream handle");
        tx.send(Bytes::from_static(b"fresh-shell\r\n")).await.unwrap();
        wait_for_frame(
            &sink_interact,
            |f| {
                f["type"] == "pty-data"
                    && f["data"]
                        .as_str()
                        .is_some_and(|d| d.contains("fresh-shell"))
            },
            Duration::from_secs(1),
        )
        .await;
        assert!(!sink_interact
            .json_frames()
            .iter()
            .any(|f| f["type"] == "pty-exit"));
    }

    #[tokio::test]
    async fn pty_recovery_emits_pty_exit_immediately_when_pane_truly_gone() {
        // (a) terminal.get reports pane_not_found: fail fast, never wait out the 5s window.
        {
            let dir = tempfile::tempdir().unwrap();
            let herdr = RecoveryHerdr::new(
                vec![
                    RecoveryAttachOutcome::Ok,
                    RecoveryAttachOutcome::Fail("no_terminal".into()),
                ],
                vec![Err("herdr-core error (-32000): pane_not_found".into())],
            );
            let hub = test_hub_with_recovery(
                herdr.clone(),
                dir.path(),
                PtyRecoveryLimits {
                    window: Duration::from_secs(5),
                    backoff_ms: &[500],
                    rpc_timeout: Duration::from_millis(200),
                },
            );
            let (_id, sink) = attach_client(&hub, "gone-a", false, "p1").await;
            let started = std::time::Instant::now();
            herdr.close_streams();
            wait_for_frame(&sink, |f| f["type"] == "pty-exit", Duration::from_secs(1)).await;
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "true disappearance must finalize immediately, not wait out the 5s window"
            );
            assert_eq!(herdr.attach_calls(), 2);
            assert_eq!(
                sink.json_frames()
                    .iter()
                    .filter(|f| f["type"] == "pty-exit")
                    .count(),
                1
            );
            assert!(!hub.inner.lock().unwrap().attachments.contains_key("p1"));
        }
        // (b) terminal.get reports finished with keep=false -> immediate pty-exit.
        {
            let dir = tempfile::tempdir().unwrap();
            let herdr = RecoveryHerdr::new(
                vec![
                    RecoveryAttachOutcome::Ok,
                    RecoveryAttachOutcome::Fail("no_terminal".into()),
                ],
                vec![Ok(json!({
                    "address": "p1",
                    "state": "finished",
                    "keep": false,
                    "exit_code": 0
                }))],
            );
            let hub = test_hub_with_recovery(
                herdr.clone(),
                dir.path(),
                PtyRecoveryLimits {
                    window: Duration::from_secs(5),
                    backoff_ms: &[500],
                    rpc_timeout: Duration::from_millis(200),
                },
            );
            let (_id, sink) = attach_client(&hub, "gone-b", false, "p1").await;
            herdr.close_streams();
            wait_for_frame(&sink, |f| f["type"] == "pty-exit", Duration::from_secs(1)).await;
            assert_eq!(
                sink.json_frames()
                    .iter()
                    .filter(|f| f["type"] == "pty-exit")
                    .count(),
                1
            );
            assert!(!hub.inner.lock().unwrap().attachments.contains_key("p1"));
        }
        // (c) explicit terminal.removed event finalizes without an attach attempt.
        {
            let dir = tempfile::tempdir().unwrap();
            let herdr = RecoveryHerdr::new(vec![RecoveryAttachOutcome::Ok], vec![]);
            let hub = test_hub_with_recovery(
                herdr.clone(),
                dir.path(),
                PtyRecoveryLimits {
                    window: Duration::from_secs(5),
                    backoff_ms: &[100],
                    rpc_timeout: Duration::from_millis(200),
                },
            );
            let (_id, sink) = attach_client(&hub, "gone-c", false, "p1").await;
            hub.handle_herdr_event(json!({
                "method": "event",
                "params": { "type": "terminal.removed", "terminal": "p1" }
            }));
            assert_eq!(
                sink.json_frames()
                    .iter()
                    .filter(|f| f["type"] == "pty-exit")
                    .count(),
                1
            );
            assert_eq!(herdr.attach_calls(), 1);
            assert!(!hub.inner.lock().unwrap().attachments.contains_key("p1"));
        }
    }

    #[tokio::test]
    async fn pty_recovery_emits_single_pty_exit_on_window_exhausted() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = RecoveryHerdr::fail_after_initial(Ok(json!({
            "address": "p1",
            "state": "live",
            "keep": true
        })));
        let hub = test_hub_with_recovery(
            herdr.clone(),
            dir.path(),
            PtyRecoveryLimits {
                window: Duration::from_millis(260),
                backoff_ms: &[40],
                rpc_timeout: Duration::from_millis(100),
            },
        );
        let (_id, sink) = attach_client(&hub, "exhaust", false, "p1").await;
        herdr.close_streams();
        wait_for_frame(&sink, |f| f["type"] == "pty-exit", Duration::from_secs(2)).await;
        let calls_at_exit = herdr.attach_calls();
        assert_eq!(
            sink.json_frames()
                .iter()
                .filter(|f| f["type"] == "pty-exit")
                .count(),
            1,
            "window exhaustion must emit exactly one pty-exit"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            herdr.attach_calls(),
            calls_at_exit,
            "the recovery task must exit after emitting pty-exit"
        );
        assert_eq!(
            sink.json_frames()
                .iter()
                .filter(|f| f["type"] == "pty-exit")
                .count(),
            1,
            "no duplicate pty-exit after the window closed"
        );
        assert!(!hub.inner.lock().unwrap().attachments.contains_key("p1"));
    }

    #[tokio::test]
    async fn pty_recovery_aborts_silently_when_all_clients_detach() {
        // (a) explicit detach during the recovery backoff sleep.
        {
            let dir = tempfile::tempdir().unwrap();
            let herdr = RecoveryHerdr::new(
                vec![
                    RecoveryAttachOutcome::Ok,
                    RecoveryAttachOutcome::Fail("no_terminal".into()),
                ],
                vec![Ok(json!({"address": "p1", "state": "live", "keep": true}))],
            );
            let hub = test_hub_with_recovery(
                herdr.clone(),
                dir.path(),
                PtyRecoveryLimits {
                    window: Duration::from_secs(3),
                    backoff_ms: &[500],
                    rpc_timeout: Duration::from_millis(100),
                },
            );
            let (id, sink) = attach_client(&hub, "detach-1", false, "p1").await;
            herdr.close_streams();
            wait_until("pty_reattaching is set", Duration::from_secs(1), || {
                hub.inner
                    .lock()
                    .unwrap()
                    .attachments
                    .get("p1")
                    .is_some_and(|a| a.pty_reattaching)
            })
            .await;
            wait_until("first recovery attach attempt", Duration::from_secs(1), || {
                herdr.attach_calls() >= 2
            })
            .await;
            let calls_before = herdr.attach_calls();
            hub.on_client_message(
                id,
                Bytes::from_static(br#"{"type":"detach","pane_id":"p1"}"#),
                false,
            )
            .await;
            assert!(hub.inner.lock().unwrap().attachments.get("p1").is_none());
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                herdr.attach_calls(),
                calls_before,
                "recovery task must be aborted on detach"
            );
            assert!(
                !sink
                    .json_frames()
                    .iter()
                    .any(|f| f["type"] == "pty-exit"),
                "silent abort must not emit pty-exit"
            );
        }
        // (b) last client disconnects (end_client) during recovery.
        {
            let dir = tempfile::tempdir().unwrap();
            let herdr = RecoveryHerdr::new(
                vec![
                    RecoveryAttachOutcome::Ok,
                    RecoveryAttachOutcome::Fail("no_terminal".into()),
                ],
                vec![Ok(json!({"address": "p1", "state": "live", "keep": true}))],
            );
            let hub = test_hub_with_recovery(
                herdr.clone(),
                dir.path(),
                PtyRecoveryLimits {
                    window: Duration::from_secs(3),
                    backoff_ms: &[500],
                    rpc_timeout: Duration::from_millis(100),
                },
            );
            let (id, sink) = attach_client(&hub, "detach-2", false, "p1").await;
            herdr.close_streams();
            wait_until("pty_reattaching is set", Duration::from_secs(1), || {
                hub.inner
                    .lock()
                    .unwrap()
                    .attachments
                    .get("p1")
                    .is_some_and(|a| a.pty_reattaching)
            })
            .await;
            wait_until("first recovery attach attempt", Duration::from_secs(1), || {
                herdr.attach_calls() >= 2
            })
            .await;
            let calls_before = herdr.attach_calls();
            hub.end_client(id, None);
            assert!(hub.inner.lock().unwrap().attachments.get("p1").is_none());
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                herdr.attach_calls(),
                calls_before,
                "recovery task must be aborted when the last client disconnects"
            );
            assert!(
                !sink
                    .json_frames()
                    .iter()
                    .any(|f| f["type"] == "pty-exit"),
                "silent abort must not emit pty-exit"
            );
        }
    }

    #[tokio::test]
    async fn pty_recovery_ignores_stale_generation_eof_and_preserves_backpressure_flag() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = RecoveryHerdr::new(
            vec![
                RecoveryAttachOutcome::Ok,
                RecoveryAttachOutcome::Fail("no_terminal".into()),
                RecoveryAttachOutcome::Ok,
            ],
            vec![Ok(json!({"address": "p1", "state": "live", "keep": true}))],
        );
        let hub = test_hub_with_recovery(
            herdr.clone(),
            dir.path(),
            PtyRecoveryLimits {
                window: Duration::from_secs(3),
                backoff_ms: &[400, 400],
                rpc_timeout: Duration::from_millis(200),
            },
        );
        let (cid, sink) = attach_client(&hub, "gen", false, "p1").await;
        assert_eq!(herdr.attachment_generation(&hub, "p1"), Some(1));

        // Slow-link backpressure: 300 KiB unacked output sets att.recovering = true.
        let chunk = "x".repeat(300 * 1024);
        hub.on_pty_output("p1", &chunk);
        let flow = sink
            .json_frames()
            .into_iter()
            .rev()
            .find(|f| f["type"] == "pty-data" && f["flow"].is_object())
            .map(|f| f["flow"].clone())
            .expect("flow window on pty-data");
        assert!(
            hub.inner
                .lock()
                .unwrap()
                .attachments
                .get("p1")
                .unwrap()
                .recovering
        );

        // Stream ends -> recovery begins; the backpressure flag is untouched.
        herdr.close_streams();
        wait_until("pty_reattaching is set", Duration::from_secs(1), || {
            hub.inner
                .lock()
                .unwrap()
                .attachments
                .get("p1")
                .is_some_and(|a| a.pty_reattaching)
        })
        .await;
        assert!(
            hub.inner
                .lock()
                .unwrap()
                .attachments
                .get("p1")
                .unwrap()
                .recovering
        );

        // pty-ack reconciliation clears only `recovering`; `pty_reattaching` survives.
        let ack = json!({
            "type": "pty-ack",
            "pane_id": "p1",
            "stream_id": flow["stream_id"],
            "offset": flow["offset"],
        });
        hub.on_client_message(cid, Bytes::from(ack.to_string()), false)
            .await;
        {
            let guard = hub.inner.lock().unwrap();
            let att = guard.attachments.get("p1").unwrap();
            assert!(!att.recovering, "pty-ack Flow must clear backpressure flag");
            assert!(
                att.pty_reattaching,
                "pty-ack reconcile must not clear pty_reattaching"
            );
        }

        wait_for_frame(
            &sink,
            |f| f["type"] == "input-ready" && f["ready"] == true,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(herdr.attachment_generation(&hub, "p1"), Some(2));
        assert_eq!(herdr.attach_calls(), 3);

        // A late EOF from stale generation 1 is ignored: no new recovery, no stream swap.
        hub.on_pty_reader_eof("p1", 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(herdr.attach_calls(), 3);
        assert_eq!(herdr.attachment_generation(&hub, "p1"), Some(2));
        assert!(
            !hub.inner
                .lock()
                .unwrap()
                .attachments
                .get("p1")
                .unwrap()
                .pty_reattaching
        );

        // The replacement stream still delivers output.
        let tx = herdr.latest_out_tx().expect("new stream");
        tx.send(Bytes::from_static(b"after-reattach\r\n"))
            .await
            .unwrap();
        wait_for_frame(
            &sink,
            |f| {
                f["type"] == "pty-data"
                    && f["data"]
                        .as_str()
                        .is_some_and(|d| d.contains("after-reattach"))
            },
            Duration::from_secs(1),
        )
        .await;
    }

    fn write_leader_watch(
        root: &std::path::Path,
        state: Value,
        pid_text: &str,
    ) {
        let dir = root
            .join("work")
            .join("runtime")
            .join("mail-watch")
            .join("leader");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("watch.state.json"), state.to_string()).unwrap();
        std::fs::write(dir.join("watch.pid"), pid_text).unwrap();
    }

    fn agy_working_snapshot(
        root: &std::path::Path,
        agent: &str,
    ) -> Value {
        json!({
            "panes": [{
                "pane_id": "p1",
                "agent": agent,
                "agent_status": "working",
                "cwd": root.to_string_lossy(),
                "label": "leader",
            }]
        })
    }

    #[test]
    fn agy_watch_idle_correction_marks_armed_alive_watch_as_done_only_for_agy() {
        // armed + alive watch.pid (current test process) -> working corrected to done.
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id().to_string();
        write_leader_watch(
            dir.path(),
            json!({ "state": "armed", "idle": true, "pid": std::process::id() }),
            &pid,
        );
        let mut snap = agy_working_snapshot(dir.path(), "agy");
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "done");

        // Non-agy engines are never corrected.
        let mut snap = agy_working_snapshot(dir.path(), "codex");
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "working");

        // Dead / invalid watch.pid -> remains working.
        let dead_dir = tempfile::tempdir().unwrap();
        write_leader_watch(
            dead_dir.path(),
            json!({ "state": "armed", "idle": true }),
            "999999999",
        );
        let mut snap = agy_working_snapshot(dead_dir.path(), "agy");
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "working");

        // idle: false -> remains working even with alive watcher.
        let busy_dir = tempfile::tempdir().unwrap();
        write_leader_watch(
            busy_dir.path(),
            json!({ "state": "armed", "idle": false }),
            &pid,
        );
        let mut snap = agy_working_snapshot(busy_dir.path(), "agy");
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "working");

        // C817 #2: real watch.state.json without `idle` field (active turn) -> MUST stay working.
        let active_dir = tempfile::tempdir().unwrap();
        write_leader_watch(
            active_dir.path(),
            json!({
                "pid": std::process::id(),
                "armedAt": "2026-12-15T12:00:00Z",
                "state": "armed"
            }),
            &pid,
        );
        let mut snap = agy_working_snapshot(active_dir.path(), "agy");
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "working");

        // C817 #1: unrelated pane (e.g. antigravity-1) MUST NOT match leader/watch.state.json.
        let mut unrelated = json!({
            "panes": [{
                "pane_id": "t21z",
                "agent": "agy",
                "agent_status": "working",
                "cwd": dir.path().to_string_lossy(),
                "label": "antigravity-1",
            }]
        });
        write_leader_watch(
            dir.path(),
            json!({ "state": "armed", "idle": true, "member": "leader", "pid": std::process::id() }),
            &pid,
        );
        apply_agy_watch_idle_correction(&mut unrelated);
        assert_eq!(unrelated["panes"][0]["agent_status"], "working");
    }

    #[test]
    fn agy_watch_idle_correction_scans_mail_watch_state_for_pane() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id().to_string();
        let watch_dir = dir
            .path()
            .join("work")
            .join("runtime")
            .join("mail-watch")
            .join("leader");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::write(
            watch_dir.join("watch.state.json"),
            json!({ "state": "armed", "pane": "p1", "idle": true }).to_string(),
        )
        .unwrap();
        std::fs::write(watch_dir.join("watch.pid"), &pid).unwrap();
        let mut snap = json!({
            "panes": [{
                "pane_id": "p1",
                "agent": "agy",
                "agent_status": "working",
                "cwd": dir.path().to_string_lossy(),
            }]
        });
        apply_agy_watch_idle_correction(&mut snap);
        assert_eq!(snap["panes"][0]["agent_status"], "done");
    }

    #[test]
    fn agy_user_messages_turn_id_invariant_across_sliding_window() {
        let mk_user = |ts: &str, text: &str| ConversationTurn {
            role: TurnRole::User,
            ts: Some(ts.to_owned()),
            end_ts: None,
            parts: vec![json!({ "type": "text", "text": text })],
            text_rows: None,
        };
        let turn0 = mk_user("2026-12-15T14:00:00.100Z", "continue");
        let turn1 = mk_user("2026-12-15T14:00:05.250Z", "continue");
        let turn2 = mk_user("2026-12-15T14:00:10.500Z", "continue");

        let full = agy_user_messages(&[turn0, turn1.clone(), turn2.clone()]);
        let slid = agy_user_messages(&[turn1, turn2]);

        assert_eq!(full.len(), 3);
        assert_eq!(slid.len(), 2);
        // Dropping the oldest turn at the head of a 50-turn sliding window must keep
        // remaining turn IDs 100% identical, while distinct turns remain distinct.
        assert_eq!(full[1].0, slid[0].0);
        assert_eq!(full[2].0, slid[1].0);
        assert_ne!(slid[0].0, slid[1].0);
        assert_ne!(full[0].0, full[1].0);
    }
}
