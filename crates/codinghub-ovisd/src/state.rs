//! Runtime state, `HerdrTransport` contract, and bounded blocking executor for `codinghub-ovisd`.
//!
//! Parallel track contract (aligned with `work/coordination/C762-response.md` & `C778-reply.md`):
//! - Track A (`supervisor`): `AppState`, `HerdrTransport`, `BlockingPool`, Group 1 read-only HTTP routes,
//!   Group 3 layout/fs write routes, `:7320` proxy/toggle, and sandbox diff harness.
//! - Track B (`supervisor2`): owns `session_hub.rs` (`SessionHub`, `ClientSink`, `HttpReply`),
//!   `routes/ws.rs`, and `pty_bridge.rs`. `state.rs` deliberately does NOT define a `SessionHub` draft.

use crate::session_hub::SessionHub;
use crate::system_stats::SystemSampler;
use anyhow::Result;
use axum::body::Bytes;
use ovis_claude_history_artifacts::claude_artifacts::ClaudeArtifactsStore;
use serde_json::Value;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex, Semaphore};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default max concurrent blocking filesystem/git/gh tasks so slow I/O never stalls Tokio.
pub const DEFAULT_BLOCKING_CONCURRENCY: usize = 16;

/// Default per-task timeout for blocking filesystem/git/gh tasks.
pub const DEFAULT_BLOCKING_TIMEOUT: Duration = Duration::from_secs(15);

/// Immutable runtime configuration resolved at startup.
/// Startup invariant (D-085 / C778 #7): zero proactive writes to `herdr-core`, Ovis state dirs,
/// or external processes during startup.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub version: String,
    pub boot_id: String,
    pub unix_socket: PathBuf,
    pub runtime_dir: PathBuf,
    pub state_dir: PathBuf,
    /// Isolated directory for `hub.sock` / `codex.sock` approvals (never touches Ovis dirs).
    pub approvals_dir: PathBuf,
    pub ovis_seed_dir: Option<PathBuf>,
    pub herdr_socket: Option<PathBuf>,
    pub herdr_config_path: Option<PathBuf>,
}

/// Stream of server-pushed events from `herdr-core` (pane state/geometry/focus/move/exit/disconnect).
#[allow(dead_code)]
pub struct HerdrEventStream {
    pub rx: mpsc::Receiver<Value>,
}

/// Options for attaching a live PTY byte stream to a `herdr-core` pane.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct PtyAttachOpts {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub read_only: bool,
    pub takeover: bool,
}

/// Control messages written toward an attached PTY stream.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum PtyInbound {
    Data(Bytes),
    AutomaticData(Bytes),
    Resize { cols: u16, rows: u16 },
    Focus(bool),
    Facts(Value),
    Detach,
}

/// Bidirectional handle for an attached `herdr-core` pane PTY stream.
#[allow(dead_code)]
pub struct PtyStreamHandle {
    pub output_rx: mpsc::Receiver<Bytes>,
    pub input_tx: mpsc::Sender<PtyInbound>,
    /// Server-pushed `FRAME_RESIZE (cols, rows)` notifications from `herdr-core`.
    pub resize_rx: Option<mpsc::Receiver<(u16, u16)>>,
    /// Actual `(cols, rows)` reported in `terminal.attach`'s JSON-RPC reply (if present).
    pub initial_size: Option<(u16, u16)>,
}

/// Abstract transport to `herdr-core` (real UDS or sandbox fake `herdr-core`).
#[allow(dead_code)]
pub trait HerdrTransport: Send + Sync {
    /// Invoke a JSON-RPC 2.0 method against `herdr-core`.
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;

    /// Return the configured/discovered `herdr-core` socket path if known.
    fn socket_path(&self) -> Option<PathBuf>;

    /// Subscribe to `herdr-core` server event stream (pane state/geometry/focus/move/exit/disconnect).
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
                .call(
                    "terminal.send",
                    serde_json::json!({ "terminal": pane, "text": text }),
                )
                .await?;
            Ok(())
        })
    }
}

/// Errors returned by [`BlockingPool::run`].
#[derive(Debug)]
pub enum BlockingError {
    Overloaded,
    Timeout,
    Join(String),
}

/// Bounded `spawn_blocking` executor with concurrency semaphore + timeout.
/// Guarantees that slow git/gh/disk calls never starve `/api/health` or other Tokio handlers.
#[derive(Clone)]
pub struct BlockingPool {
    semaphore: Arc<Semaphore>,
    timeout: Duration,
}

impl BlockingPool {
    pub fn new(max_concurrency: usize, timeout: Duration) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            timeout,
        }
    }

    pub async fn run<F, T>(&self, f: F) -> std::result::Result<T, BlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.run_with_timeout(self.timeout, f).await
    }

    pub async fn run_with_timeout<F, T>(
        &self,
        timeout: Duration,
        f: F,
    ) -> std::result::Result<T, BlockingError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = tokio::time::timeout(timeout, self.semaphore.clone().acquire_owned())
            .await
            .map_err(|_| BlockingError::Overloaded)?
            .map_err(|_| BlockingError::Overloaded)?;

        let handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        });

        match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(join_err)) => Err(BlockingError::Join(join_err.to_string())),
            Err(_) => Err(BlockingError::Timeout),
        }
    }
}

/// Concrete `AppState` shared across all Axum handlers (`Clone` is cheap via `Arc`).
/// Track B (`supervisor2`) wires `session_hub.rs` (`SessionHub`) here without touching Group 1 routes.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<BackendConfig>,
    pub herdr: Arc<dyn HerdrTransport>,
    pub blocking: BlockingPool,
    pub system_sampler: Arc<SystemSampler>,
    pub claude_artifacts: Arc<Mutex<ClaudeArtifactsStore>>,
    pub session_hub: Arc<SessionHub>,
    /// Serializes `PUT /api/preferences` disk writes across concurrent browser tabs.
    pub preferences_lock: Arc<AsyncMutex<()>>,
    /// Broadcast channel for pre-formatted SSE frames (`data: ...\n\n`) on `/api/machines/events`.
    pub machine_events_tx: broadcast::Sender<String>,
    /// Heartbeat interval for `/api/machines/events` SSE streams (defaults to 15s).
    pub sse_heartbeat_interval: Duration,
}

impl AppState {
    pub fn new(config: BackendConfig, herdr: Arc<dyn HerdrTransport>) -> Self {
        let blocking_timeout = std::env::var("CODINGHUB_OVISD_BLOCKING_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&ms| ms >= 100)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_BLOCKING_TIMEOUT);
        let blocking_concurrency = std::env::var("CODINGHUB_OVISD_BLOCKING_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_BLOCKING_CONCURRENCY);

        let config = Arc::new(config);
        let blocking = BlockingPool::new(blocking_concurrency, blocking_timeout);
        let session_hub = SessionHub::new(Arc::clone(&config), Arc::clone(&herdr), blocking.clone());
        let (machine_events_tx, _) = broadcast::channel(64);

        Self {
            config,
            herdr,
            blocking,
            system_sampler: Arc::new(SystemSampler::new()),
            claude_artifacts: Arc::new(Mutex::new(ClaudeArtifactsStore::new())),
            session_hub,
            preferences_lock: Arc::new(AsyncMutex::new(())),
            machine_events_tx,
            sse_heartbeat_interval: Duration::from_secs(15),
        }
    }
}

/// One-time read-only seed of Ovis state files into `state_dir` on first enablement.
/// Failures (missing source, permission denied, invalid file) are silently ignored so startup never fails.
pub fn seed_state_dir_readonly(state_dir: &Path, ovis_seed_dir: Option<&Path>) {
    let Some(src_dir) = ovis_seed_dir else {
        return;
    };
    if src_dir == state_dir || !src_dir.is_dir() {
        return;
    }
    if std::fs::create_dir_all(state_dir).is_err() {
        return;
    }
    const SEED_FILES: &[&str] = &[
        "preferences.json",
        "muted-panes.json",
        "tab-labels.json",
        "preferences-id.json",
        "seen.json",
    ];
    for name in SEED_FILES {
        let src = src_dir.join(name);
        let dst = state_dir.join(name);
        if dst.exists() || !src.is_file() {
            continue;
        }
        let _ = std::fs::copy(&src, &dst);
    }
}
