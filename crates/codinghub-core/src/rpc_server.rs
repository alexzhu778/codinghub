use crate::courier_loop::{
    build_core_courier_ctx, lock_for_project, new_project_locks, spawn_delivery_loop,
    spawn_schedule_loop, spawn_watchdog_loop, DeliveryLoopDeps, LifecycleLoopDeps, ProjectLocks,
};
use crate::gate::GateStateStore;
use crate::herdr_adapter::{
    compute_effective_state, find_member_by_names, normalize_terminal,
    probe_project_watch_and_subcli, terminal_names, HerdrAdapter, NormalizedTerminal,
};
use crate::ledger_read::read_ledger_document_with_lang;
use crate::lifecycle_adapters::{build_lifecycle_service_with_breaker, build_subcli_service};
use crate::registry::{parse_roster_file, RosterMember};
use crate::resolver::{
    normalize_caller_lang, proc_root_from_env, resolve_project, verify_caller_strict, CallerContext,
};
use crate::seat_state::{SeatStateManager, SeatStateRecord};
use crate::who::build_who_list;
use codinghub_lifecycle::LifecycleService;
use codinghub_subcli::rpc::{SubcliService, SUBCLI_RPC_METHODS};
use crate::{
    active_capabilities, active_rpc_methods, is_pid_alive, is_seat_state_enabled, is_test_mode,
    now_ms, CoreLoopFlags, CoreRpcError, LoopRuntimeState, CORE_PROTOCOL_VERSION, CORE_VERSION_TAG,
    HIGH_PRIV_WRITE_METHODS,
};
use codinghub_engines::{
    build_engine_capabilities_summary, engine_uses_watch_idle_correction, load_engine_capabilities,
    EngineCapability,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

pub const MAX_LINE_BYTES: usize = 1024 * 1024;
pub const PROBE_TIMEOUT_MS: u64 = 500;
pub const MAX_STREAM_SUBSCRIBERS: usize = 64;
pub const MAX_STREAM_WRITE_BUFFER_BYTES: usize = 256 * 1024;
pub const STREAM_HEARTBEAT_MS: u64 = 15_000;

pub struct CoreServerConfig {
    pub socket_path: PathBuf,
    pub repo_root: PathBuf,
    pub env: HashMap<String, String>,
    pub herdr: Arc<HerdrAdapter>,
    pub seat_state: Arc<SeatStateManager>,
    pub stream_heartbeat_ms: u64,
}

#[derive(Clone)]
struct ServerRuntimeCtx {
    loop_flags: CoreLoopFlags,
    loop_runtime: Arc<LoopRuntimeState>,
    gate: Arc<GateStateStore>,
    seat_mirror: Arc<std::sync::RwLock<HashMap<String, SeatStateRecord>>>,
    breaker: Arc<std::sync::Mutex<codinghub_mail::steps::identity::TerminalBreakerStore>>,
    delivery_kick: Arc<Notify>,
    delivery_project_locks: ProjectLocks,
    lifecycle: Arc<LifecycleService>,
    subcli: Arc<SubcliService>,
}

pub struct CoreRpcServer {
    config: Arc<CoreServerConfig>,
    runtime: ServerRuntimeCtx,
    active_subscribers: Arc<AtomicUsize>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    bound_identity: (u64, u64),
    listener: Option<UnixListener>,
}

impl CoreRpcServer {
    /// Probe existing socket path (500ms timeout), reject if live (`CORE_UNAVAILABLE`, exit 3),
    /// unlink stale socket, bind `0600`, and record `(st_dev, st_ino)` for safe teardown.
    pub async fn bind(config: CoreServerConfig) -> Result<Self, CoreRpcError> {
        let sock = &config.socket_path;
        if let Some(parent) = sock.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                CoreRpcError::core_unavailable(format!(
                    "创建 socket 目录失败 ({}): {e}",
                    parent.display()
                ))
            })?;
        }

        if std::fs::symlink_metadata(sock).is_ok() {
            let probe = tokio::time::timeout(
                Duration::from_millis(PROBE_TIMEOUT_MS),
                UnixStream::connect(sock),
            )
            .await;
            match probe {
                Ok(Ok(_stream)) => {
                    return Err(CoreRpcError::core_unavailable(format!(
                        "目标 socket 已有活跃监听者，拒绝覆盖: {}",
                        sock.display()
                    )));
                }
                Ok(Err(_)) | Err(_) => {
                    // Stale socket (ECONNREFUSED / timeout) -> safe to unlink
                    let _ = std::fs::remove_file(sock);
                }
            }
        }

        let listener = UnixListener::bind(sock).map_err(|e| {
            CoreRpcError::core_unavailable(format!("绑定 UDS socket 失败 ({}): {e}", sock.display()))
        })?;
        let _ = std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600));

        let meta = std::fs::symlink_metadata(sock).map_err(|e| {
            CoreRpcError::core_unavailable(format!("读取 socket inode 失败: {e}"))
        })?;
        let bound_identity = (meta.dev(), meta.ino());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let loop_flags = CoreLoopFlags::from_env(&config.env);
        let seat_mirror = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let delivery_kick = Arc::new(Notify::new());
        let subcli = build_subcli_service(
            config.repo_root.clone(),
            &config.env,
            Arc::clone(&delivery_kick),
        );
        let breaker = Arc::new(std::sync::Mutex::new(codinghub_mail::steps::identity::TerminalBreakerStore::default()));
        let lifecycle = build_lifecycle_service_with_breaker(config.repo_root.clone(), config.env.clone(), loop_flags, Arc::clone(&seat_mirror), Arc::clone(&delivery_kick), Arc::clone(&subcli), Some(Arc::clone(&breaker)));

        Ok(Self {
            config: Arc::new(config),
            runtime: ServerRuntimeCtx {
                loop_flags,
                loop_runtime: Arc::new(LoopRuntimeState::new()),
                gate: Arc::new(GateStateStore::new()),
                seat_mirror,
                breaker,
                delivery_kick,
                delivery_project_locks: new_project_locks(),
                lifecycle,
                subcli,
            },
            active_subscribers: Arc::new(AtomicUsize::new(0)),
            shutdown_tx,
            shutdown_rx,
            bound_identity,
            listener: Some(listener),
        })
    }

    /// Configured background loop switches computed once from `config.env`
    /// (single source of truth for both `core.health` and loop startup).
    pub fn loop_flags(&self) -> CoreLoopFlags {
        self.runtime.loop_flags
    }

    /// Shared live runtime status for background loops.
    pub fn loop_runtime(&self) -> Arc<LoopRuntimeState> {
        Arc::clone(&self.runtime.loop_runtime)
    }

    /// Shared in-process delivery gate store (`gate.*` RPCs and courier).
    pub fn gate(&self) -> Arc<GateStateStore> {
        Arc::clone(&self.runtime.gate)
    }

    /// Wake signal for the background delivery loop.
    pub fn delivery_kick(&self) -> Arc<Notify> {
        Arc::clone(&self.runtime.delivery_kick)
    }

    /// Shared lifecycle service facade (`schedule.*`, `watchdog.*`, `seat.{revive,env}`, `rotate.*`).
    pub fn lifecycle(&self) -> Arc<LifecycleService> {
        Arc::clone(&self.runtime.lifecycle)
    }

    /// Start background loops enabled by [`CoreLoopFlags`].
    /// Always keeps the lightweight in-memory `seat_mirror` synced (zero disk
    /// writes, zero sockets) so RPCs and lifecycle adapters read live seat state.
    /// Only spawns each loop when its own switch is `true` (Erratum 27: when all
    /// loop switches are off, 0 project files are ever touched and
    /// `run_startup_hooks()` is never called).
    pub fn spawn_background_loops(&self) -> Vec<JoinHandle<()>> {
        // Mirror seat_state into sync RwLock for spawn_blocking mail/lifecycle hooks.
        // C1471 #7: subscribe BEFORE snapshot so zero updates between them are lost.
        let seat_state = Arc::clone(&self.config.seat_state);
        let mirror = Arc::clone(&self.runtime.seat_mirror);
        let mut shut_mirror = self.shutdown_rx.clone();
        tokio::spawn(async move {
            let mut rx = seat_state.subscribe();
            let initial = seat_state.snapshot_map().await;
            if let Ok(mut guard) = mirror.write() {
                *guard = initial;
            }
            loop {
                tokio::select! {
                    changed = shut_mirror.changed() => {
                        if changed.is_err() || *shut_mirror.borrow() {
                            break;
                        }
                    }
                    ev = rx.recv() => {
                        match ev {
                            Ok(frame) => {
                                let key = frame
                                    .record
                                    .terminal
                                    .clone()
                                    .or_else(|| frame.record.terminal_name.clone())
                                    .or_else(|| frame.record.seat.clone());
                                if let Some(k) = key
                                    && let Ok(mut guard) = mirror.write()
                                {
                                    guard.insert(k, frame.record);
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let snap = seat_state.snapshot_map().await;
                                if let Ok(mut guard) = mirror.write() {
                                    *guard = snap;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        let mut handles = Vec::new();
        if self.runtime.loop_flags.delivery {
            handles.push(spawn_delivery_loop(DeliveryLoopDeps {
                env: self.config.env.clone(),
                repo_root: self.config.repo_root.clone(),
                herdr: Arc::clone(&self.config.herdr),
                gate: Arc::clone(&self.runtime.gate),
                seat_mirror: Arc::clone(&self.runtime.seat_mirror),
                breaker: Arc::clone(&self.runtime.breaker),
                kick: Arc::clone(&self.runtime.delivery_kick),
                project_locks: Arc::clone(&self.runtime.delivery_project_locks),
                loop_runtime: Arc::clone(&self.runtime.loop_runtime),
                shutdown_rx: self.shutdown_rx.clone(),
            }));
        }
        // Startup hooks run through LifecycleService::run_startup_hooks() at most once:
        // if watchdog is enabled, watchdog runs them (covering both switches);
        // otherwise if only schedule is enabled, schedule runs them.
        if self.runtime.loop_flags.watchdog {
            handles.push(spawn_watchdog_loop(LifecycleLoopDeps {
                env: self.config.env.clone(),
                repo_root: self.config.repo_root.clone(),
                lifecycle: Arc::clone(&self.runtime.lifecycle),
                loop_runtime: Arc::clone(&self.runtime.loop_runtime),
                shutdown_rx: self.shutdown_rx.clone(),
            }));
        }
        if self.runtime.loop_flags.schedule {
            let run_hooks_in_schedule = !self.runtime.loop_flags.watchdog;
            handles.push(spawn_schedule_loop(
                LifecycleLoopDeps {
                    env: self.config.env.clone(),
                    repo_root: self.config.repo_root.clone(),
                    lifecycle: Arc::clone(&self.runtime.lifecycle),
                    loop_runtime: Arc::clone(&self.runtime.loop_runtime),
                    shutdown_rx: self.shutdown_rx.clone(),
                },
                run_hooks_in_schedule,
            ));
        }
        handles
    }

    pub fn shutdown_handle(&self) -> watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    pub fn socket_path(&self) -> &Path {
        &self.config.socket_path
    }

    pub async fn serve(mut self) -> Result<(), CoreRpcError> {
        let Some(listener) = self.listener.take() else {
            return Err(CoreRpcError::internal("server listener already consumed"));
        };

        loop {
            if *self.shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let cfg = Arc::clone(&self.config);
                            let rt = self.runtime.clone();
                            let subs = Arc::clone(&self.active_subscribers);
                            let shut = self.shutdown_rx.clone();
                            tokio::spawn(async move {
                                handle_connection(stream, cfg, rt, subs, shut).await;
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "UDS accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }

        drop(listener);
        self.safe_unlink_socket();
        Ok(())
    }

    /// Only unlink socket if current `(st_dev, st_ino)` matches the exact socket we bound.
    fn safe_unlink_socket(&self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.config.socket_path)
            && (meta.dev(), meta.ino()) == self.bound_identity
        {
            let _ = std::fs::remove_file(&self.config.socket_path);
        }
    }
}

impl Drop for CoreRpcServer {
    fn drop(&mut self) {
        self.safe_unlink_socket();
    }
}

async fn write_json_line(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    val: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

fn error_response(id: &Value, err: &CoreRpcError) -> Value {
    let mut err_obj = Map::new();
    err_obj.insert("code".to_string(), Value::String(err.code.clone()));
    err_obj.insert("message".to_string(), Value::String(err.message.clone()));
    err_obj.insert("exitCode".to_string(), json!(err.exit_code));
    if let Some(ref details) = err.details {
        err_obj.insert("details".to_string(), details.clone());
    }
    json!({
        "v": CORE_PROTOCOL_VERSION,
        "id": id,
        "ok": false,
        "error": Value::Object(err_obj),
    })
}

fn ok_response(id: &Value, result: Value) -> Value {
    json!({
        "v": CORE_PROTOCOL_VERSION,
        "id": id,
        "ok": true,
        "result": result,
    })
}

async fn handle_connection(
    stream: UnixStream,
    cfg: Arc<CoreServerConfig>,
    rt: ServerRuntimeCtx,
    active_subscribers: Arc<AtomicUsize>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let peer_pid = stream
        .peer_cred()
        .ok()
        .and_then(|cred| cred.pid())
        .and_then(|pid| u32::try_from(pid).ok());
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut raw_buf: Vec<u8> = Vec::with_capacity(4096);

    loop {
        raw_buf.clear();
        let read_res = read_line_bounded(&mut buf_reader, &mut raw_buf, MAX_LINE_BYTES).await;
        match read_res {
            Ok(LineRead::Eof) => break,
            Ok(LineRead::TooLong) => {
                let err = CoreRpcError::invalid_params(format!(
                    "单行 NDJSON 请求超过上限 ({MAX_LINE_BYTES} bytes)"
                ));
                let _ = write_json_line(&mut writer, &error_response(&Value::Null, &err)).await;
                break;
            }
            Err(_) => break,
            Ok(LineRead::Line) => {}
        }

        let line = String::from_utf8_lossy(&raw_buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = CoreRpcError::invalid_params(format!("JSON 解析失败: {e}"));
                let _ = write_json_line(&mut writer, &error_response(&Value::Null, &err)).await;
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);

        // Protocol version check (`v` optional, if present must equal 1).
        if let Some(v_val) = req.get("v")
            && !v_val.is_null()
            && v_val.as_u64() != Some(u64::from(CORE_PROTOCOL_VERSION))
        {
            let err = CoreRpcError::protocol_unsupported(format!(
                "协议版本不兼容：客户端 v={v_val}，内核支持 v={CORE_PROTOCOL_VERSION}；请重启 codinghub.service 或升级客户端"
            ));
            let _ = write_json_line(&mut writer, &error_response(&id, &err)).await;
            continue;
        }

        let Some(method) = req
            .get("method")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            let err = CoreRpcError::invalid_params("缺少有效的 method 字段");
            let _ = write_json_line(&mut writer, &error_response(&id, &err)).await;
            continue;
        };

        let mut params = match ensure_params_object(req.get("params")) {
            Ok(p) => p,
            Err(err) => {
                let _ = write_json_line(&mut writer, &error_response(&id, &err)).await;
                continue;
            }
        };
        if matches!(method, "subcli.spawn" | "subcli.run")
            && let Some(k) = req.get("idempotencyKey").filter(|v| !v.is_null())
            && params.get("idempotencyKey").is_none_or(Value::is_null)
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("idempotencyKey".to_string(), k.clone());
        }
        let caller: CallerContext = req
            .get("caller")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        // Streaming subscription methods
        if method == "gate.events.subscribe" {
            handle_gate_subscribe(
                &id,
                buf_reader.into_inner(),
                &mut writer,
                &cfg,
                &rt.gate,
                &active_subscribers,
                shutdown_rx.clone(),
            )
            .await;
            break;
        }
        if method == "seat.events.subscribe" {
            if !is_seat_state_enabled(&cfg.env) {
                let err = CoreRpcError::new(
                    "METHOD_DISABLED",
                    "seat.events.subscribe 已被 CODINGHUB_CORE_SEAT_STATE=0 禁用",
                    3,
                );
                let _ = write_json_line(&mut writer, &error_response(&id, &err)).await;
                continue;
            }
            if let Err(err) = optional_string_param(&params, "projectRoot") {
                let _ = write_json_line(&mut writer, &error_response(&id, &err)).await;
                continue;
            }
            handle_seat_subscribe(
                &id,
                &params,
                buf_reader.into_inner(),
                &mut writer,
                &cfg,
                &active_subscribers,
                shutdown_rx.clone(),
            )
            .await;
            break;
        }

        let wait_cancel = matches!(method, "subcli.run" | "subcli.spawn" | "ops.exec")
            .then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let resp = if let Some(ref flag) = wait_cancel {
            let fut = dispatch_request_with_cancel(
                method,
                &params,
                &caller,
                peer_pid,
                &cfg,
                &rt,
                Some(Arc::clone(flag)),
            );
            tokio::select! {
                res = fut => match res {
                    Ok(result) => ok_response(&id, result),
                    Err(err) => error_response(&id, &err),
                },
                _ = async {
                    // C1486 §2: If the waiting client closes its UDS socket before
                    // `subcli.run` finishes, cancel wait immediately so `wait.lock`
                    // is released and the pane still sends the completion mail.
                    loop {
                        match buf_reader.fill_buf().await {
                            Ok([]) | Err(_) => break,
                            Ok(bytes) => {
                                let n = bytes.len();
                                buf_reader.consume(n);
                            }
                        }
                    }
                } => {
                    flag.store(true, Ordering::Release);
                    break;
                }
            }
        } else {
            match dispatch_request(method, &params, &caller, peer_pid, &cfg, &rt).await {
                Ok(result) => ok_response(&id, result),
                Err(err) => error_response(&id, &err),
            }
        };
        if write_json_line(&mut writer, &resp).await.is_err() {
            if let Some(ref flag) = wait_cancel {
                flag.store(true, Ordering::Release);
            }
            break;
        }
    }
}

enum LineRead {
    Line,
    Eof,
    TooLong,
}

async fn read_line_bounded(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if total == 0 {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        if let Some(nl_pos) = available.iter().position(|b| *b == b'\n') {
            let take = nl_pos + 1;
            if total + take > max_bytes {
                reader.consume(take);
                return Ok(LineRead::TooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(LineRead::Line);
        }
        let len = available.len();
        if total + len > max_bytes {
            reader.consume(len);
            return Ok(LineRead::TooLong);
        }
        out.extend_from_slice(available);
        total += len;
        reader.consume(len);
    }
}

fn drain_stream_pending(
    writer: &tokio::net::unix::OwnedWriteHalf,
    pending: &mut Vec<u8>,
) -> bool {
    while !pending.is_empty() {
        match writer.try_write(pending) {
            Ok(0) => return false,
            Ok(n) => {
                pending.drain(..n);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return false,
        }
    }
    true
}

fn enqueue_stream_frame(
    writer: &tokio::net::unix::OwnedWriteHalf,
    pending: &mut Vec<u8>,
    frame: &Value,
) -> bool {
    let Ok(mut line) = serde_json::to_string(frame) else {
        return false;
    };
    line.push('\n');
    let projected = pending.len().saturating_add(line.len());
    if projected > MAX_STREAM_WRITE_BUFFER_BYTES {
        return false;
    }
    pending.extend_from_slice(line.as_bytes());
    if !drain_stream_pending(writer, pending) {
        return false;
    }
    pending.len() <= MAX_STREAM_WRITE_BUFFER_BYTES
}

async fn handle_seat_subscribe(
    id: &Value,
    params: &Value,
    mut reader: tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    cfg: &CoreServerConfig,
    active_subscribers: &Arc<AtomicUsize>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let prev = active_subscribers.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_STREAM_SUBSCRIBERS {
        active_subscribers.fetch_sub(1, Ordering::AcqRel);
        let err = CoreRpcError::too_many_subscribers(format!(
            "订阅者数量已达上限 ({MAX_STREAM_SUBSCRIBERS})"
        ));
        let _ = write_json_line(writer, &error_response(id, &err)).await;
        return;
    }

    struct SubGuard(Arc<AtomicUsize>);
    impl Drop for SubGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let _guard = SubGuard(Arc::clone(active_subscribers));

    let project_filter = params
        .get("projectRoot")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut rx = cfg.seat_state.subscribe();
    let snapshot = cfg
        .seat_state
        .list_states(project_filter.as_deref())
        .await;

    // Flattened initial snapshot result matching `core/l3/methods.mjs::handleSeatEventsSubscribe`.
    let initial = ok_response(id, snapshot);
    let mut pending: Vec<u8> = Vec::new();
    if !enqueue_stream_frame(writer, &mut pending, &initial) {
        return;
    }

    let hb_ms = if cfg.stream_heartbeat_ms > 0 {
        cfg.stream_heartbeat_ms
    } else {
        STREAM_HEARTBEAT_MS
    };
    let mut hb_interval = tokio::time::interval(Duration::from_millis(hb_ms));
    hb_interval.tick().await; // skip immediate first tick

    let mut eof_buf = [0u8; 64];
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            read_res = reader.read(&mut eof_buf) => {
                // Peer closed the socket (EOF) or read error -> immediately release slot.
                if matches!(read_res, Ok(0) | Err(_)) {
                    break;
                }
            }
            ready = writer.writable(), if !pending.is_empty() => {
                if ready.is_err() || !drain_stream_pending(writer, &mut pending) {
                    break;
                }
            }
            _ = hb_interval.tick() => {
                let hb = json!({
                    "v": CORE_PROTOCOL_VERSION,
                    "method": "seat.heartbeat",
                    "params": {
                        "seq": cfg.seat_state.current_seq(),
                        "ts": now_ms(),
                    }
                });
                if !enqueue_stream_frame(writer, &mut pending, &hb) {
                    break;
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(frame) => {
                        if let Some(ref pf) = project_filter
                            && frame.record.project_root.as_deref() != Some(pf.as_str())
                        {
                            continue;
                        }
                        let msg = json!({
                            "v": CORE_PROTOCOL_VERSION,
                            "method": "seat.event",
                            "params": {
                                "seq": frame.seq,
                                "kind": frame.kind,
                                "prevState": frame.prev_state,
                                "currState": frame.curr_state,
                                "seat": frame.record,
                                "emittedAtMs": frame.emitted_at_ms,
                            }
                        });
                        if !enqueue_stream_frame(writer, &mut pending, &msg) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Slow consumer lagged -> send fresh snapshot or disconnect if stalled
                        let snap = cfg.seat_state.list_states(project_filter.as_deref()).await;
                        let msg = json!({
                            "v": CORE_PROTOCOL_VERSION,
                            "event": "seat.snapshot",
                            "data": snap,
                        });
                        if !enqueue_stream_frame(writer, &mut pending, &msg) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn handle_gate_subscribe(
    id: &Value,
    mut reader: tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    cfg: &CoreServerConfig,
    gate: &Arc<GateStateStore>,
    active_subscribers: &Arc<AtomicUsize>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let prev = active_subscribers.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_STREAM_SUBSCRIBERS {
        active_subscribers.fetch_sub(1, Ordering::AcqRel);
        let err = CoreRpcError::too_many_subscribers(format!(
            "订阅数已达上限 ({MAX_STREAM_SUBSCRIBERS})"
        ));
        let _ = write_json_line(writer, &error_response(id, &err)).await;
        return;
    }
    struct SubGuard(Arc<AtomicUsize>);
    impl Drop for SubGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let _guard = SubGuard(Arc::clone(active_subscribers));

    let mut rx = gate.subscribe();
    let initial = ok_response(
        id,
        json!({
            "subscribed": true,
            "snapshot": gate.list_snapshot(),
        }),
    );
    let mut pending: Vec<u8> = Vec::new();
    if !enqueue_stream_frame(writer, &mut pending, &initial) {
        return;
    }

    let hb_ms = if cfg.stream_heartbeat_ms > 0 {
        cfg.stream_heartbeat_ms
    } else {
        STREAM_HEARTBEAT_MS
    };
    let mut hb_interval = tokio::time::interval(Duration::from_millis(hb_ms));
    hb_interval.tick().await;

    let mut eof_buf = [0u8; 64];
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            read_res = reader.read(&mut eof_buf) => {
                if matches!(read_res, Ok(0) | Err(_)) {
                    break;
                }
            }
            ready = writer.writable(), if !pending.is_empty() => {
                if ready.is_err() || !drain_stream_pending(writer, &mut pending) {
                    break;
                }
            }
            _ = hb_interval.tick() => {
                let hb = json!({
                    "v": CORE_PROTOCOL_VERSION,
                    "method": "gate.heartbeat",
                    "params": { "ts": now_ms() }
                });
                if !enqueue_stream_frame(writer, &mut pending, &hb) {
                    break;
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(params) => {
                        let msg = json!({
                            "v": CORE_PROTOCOL_VERSION,
                            "method": "gate.event",
                            "params": params,
                        });
                        if !enqueue_stream_frame(writer, &mut pending, &msg) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let msg = json!({
                            "v": CORE_PROTOCOL_VERSION,
                            "method": "gate.snapshot",
                            "params": gate.list_snapshot(),
                        });
                        if !enqueue_stream_frame(writer, &mut pending, &msg) {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

fn ensure_params_object(raw: Option<&Value>) -> Result<Value, CoreRpcError> {
    match raw {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v) if v.is_object() => Ok(v.clone()),
        Some(_) => Err(CoreRpcError::invalid_params("params 必须是 JSON 对象")),
    }
}

fn optional_string_param(params: &Value, field: &str) -> Result<Option<String>, CoreRpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(CoreRpcError::invalid_params(format!("{field} 必须是字符串"))),
    }
}

fn optional_bool_param(params: &Value, field: &str) -> Result<bool, CoreRpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(CoreRpcError::invalid_params(format!("{field} 必须是布尔值"))),
    }
}

fn optional_project_context(
    explicit: Option<&str>,
    caller: &CallerContext,
    env: &HashMap<String, String>,
    terminals: &[NormalizedTerminal],
) -> Option<PathBuf> {
    let resolved = resolve_project(explicit, caller, env, terminals);
    if resolved.ok {
        resolved
            .project_root
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    } else {
        None
    }
}

/// Maps a `codinghub-mail` error onto the core wire error, preserving
/// `details` (notably dead-letter `details.output` for `mail.send --wait`).
fn map_mail_error(err: codinghub_rpc_types::CoreRpcError) -> CoreRpcError {
    let mut mapped = CoreRpcError::new(err.code, err.message, err.exit_code);
    if let Some(details) = err.details {
        mapped = mapped.with_details(details);
    }
    mapped
}

fn build_mail_state_panes(
    roots: &[PathBuf],
    addr_by_name: &std::collections::HashMap<String, String>,
    live_addrs: &std::collections::HashSet<String>,
    is_watch: bool,
) -> serde_json::Map<String, Value> {
    #[derive(Default)]
    struct PaneBucket {
        manual_clear: bool,
        manual_clear_stash_ids: Vec<String>,
        cards: Vec<Value>,
        stuck_cards: Vec<Value>,
    }

    let mut buckets: std::collections::BTreeMap<String, PaneBucket> =
        std::collections::BTreeMap::new();

    for dir in roots {
        let Ok(roster) = crate::registry::parse_roster_file(dir, "local") else {
            continue;
        };
        // Read stuck-letter reminders ledger (`work/status/mail-stuck.json`).
        let mut reminded_at: std::collections::HashMap<String, Option<i64>> =
            std::collections::HashMap::new();
        let stuck_path = dir.join("work").join("status").join("mail-stuck.json");
        if let Ok(raw) = std::fs::read_to_string(&stuck_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(arr) = val.get("reminders").and_then(Value::as_array)
        {
            for r in arr {
                if r.get("event").and_then(Value::as_str) != Some("escalated") {
                    continue;
                }
                let at = r.get("at").and_then(Value::as_i64);
                if let Some(ids) = r.get("ids").and_then(Value::as_array) {
                    for id_val in ids {
                        if let Some(id_s) = id_val.as_str() {
                            reminded_at.insert(id_s.to_string(), at);
                        }
                    }
                }
            }
        }

        for m in &roster.members {
            let hc_term = m.hc_term.as_deref().unwrap_or("").trim();
            if hc_term.is_empty() || hc_term == "—" {
                continue;
            }
            let roster_pane = addr_by_name
                .get(hc_term)
                .cloned()
                .unwrap_or_else(|| hc_term.to_string());
            let role = if m.role.trim().is_empty() {
                m.name.as_str()
            } else {
                m.role.as_str()
            };

            for s in codinghub_mail::steps::stash::list_stashes(dir, role) {
                let st = s.meta.state.as_str();
                if st != "manual_clear" && st != "card" {
                    continue;
                }
                let meta_term = s.meta.term.as_deref().unwrap_or("").trim();
                let pane = if !meta_term.is_empty() && live_addrs.contains(meta_term) {
                    meta_term.to_string()
                } else {
                    roster_pane.clone()
                };
                let bucket = buckets.entry(pane).or_default();
                if st == "manual_clear" {
                    bucket.manual_clear = true;
                    bucket.manual_clear_stash_ids.push(s.stash_id);
                } else if is_watch {
                    bucket.cards.push(json!({
                        "stashId": s.stash_id,
                        "createdAt": s.meta.created_at,
                    }));
                } else {
                    bucket.cards.push(json!({
                        "stashId": s.stash_id,
                        "createdAt": s.meta.created_at,
                        "text": s.text,
                    }));
                }
            }

            for l in codinghub_mail::mail::list_queue(dir, role) {
                if l.get("state").and_then(Value::as_str) != Some("escalated") {
                    continue;
                }
                let target = l.get("targetTerm").and_then(Value::as_str).unwrap_or("").trim();
                let pane = if !target.is_empty() && live_addrs.contains(target) {
                    target.to_string()
                } else {
                    roster_pane.clone()
                };
                let id_str = l.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                let reason = l
                    .get("holdReason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let held_since = l.get("holdSince").and_then(Value::as_i64);
                let reminded = reminded_at.get(&id_str).copied().flatten();
                buckets.entry(pane).or_default().stuck_cards.push(json!({
                    "id": id_str,
                    "reason": reason,
                    "heldSince": held_since,
                    "remindedAt": reminded,
                }));
            }
        }
    }

    let mut panes = serde_json::Map::new();
    for (pane, b) in buckets {
        if !b.manual_clear && b.cards.is_empty() && b.stuck_cards.is_empty() {
            continue;
        }
        panes.insert(
            pane,
            json!({
                "phase": "",
                "until": Value::Null,
                "manualClear": b.manual_clear,
                "manualClearStashIds": b.manual_clear_stash_ids,
                "cards": b.cards,
                "stuckCards": b.stuck_cards,
            }),
        );
    }
    panes
}

/// C1486 §1: Single caller check helper that also fails closed (`CORE_UNAVAILABLE`)
/// when `herdr` terminal list is unavailable and an `hc` terminal cannot be mapped
/// to a roster member (never downgrading an unreachable seat to host `human`).
fn ensure_herdr_available_for_caller(
    cfg: &CoreServerConfig,
    live: &[NormalizedTerminal],
    verified: &codinghub_rpc_types::VerifiedCaller,
) -> Result<(), CoreRpcError> {
    if !cfg.herdr.is_snapshot_ready()
        && live.is_empty()
        && verified.hc_term.is_some()
        && verified.seat.is_none()
        && !verified.is_subcli
        && !verified.is_external
    {
        return Err(CoreRpcError::core_unavailable(
            "herdr 终端列表不可用，拒绝将未映射终端视为宿主机 human",
        ));
    }
    Ok(())
}

/// Resolves the caller identity exactly once (Erratum 15 / C1483 §3.1) via
/// `verify_caller_strict` and returns it with the validated root.
/// Accepts `projectRoot` or `root` (portal `mail.systemNow` sends `root`; C1483 §3.6).
async fn verified_mail_caller(
    params: &Value,
    caller: &CallerContext,
    peer_pid: Option<u32>,
    cfg: &CoreServerConfig,
) -> Result<(codinghub_rpc_types::VerifiedCaller, PathBuf), CoreRpcError> {
    let explicit = optional_string_param(params, "projectRoot")?
        .or(optional_string_param(params, "root")?);
    let live = cfg.herdr.list_snapshot().await;
    let verified =
        verify_caller_strict(explicit.as_deref(), caller, peer_pid, &cfg.env, &live)?;
    ensure_herdr_available_for_caller(cfg, &live, &verified)?;
    let root = verified
        .require_project_root()
        .map_err(map_mail_error)?
        .to_path_buf();
    Ok((verified, root))
}

fn require_host_or_leader(
    method: &str,
    verified: &codinghub_rpc_types::VerifiedCaller,
) -> Result<(), CoreRpcError> {
    verified.require_not_subcli().map_err(map_mail_error)?;
    if verified.is_external {
        return Err(CoreRpcError::new(
            "ROLE_FORBIDDEN",
            format!("外部调用方禁止调用 {method}"),
            2,
        ));
    }
    if !(verified.is_verified_host_human() || verified.is_leader()) {
        return Err(CoreRpcError::new(
            "ROLE_FORBIDDEN",
            format!("{method} 仅允许宿主机/网页或 leader 调用"),
            2,
        ));
    }
    Ok(())
}

/// Legacy `optionalScalar`: string/number → string, empty string → `None`.
fn optional_scalar_string(params: &Value, field: &str) -> Result<Option<String>, CoreRpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(CoreRpcError::invalid_params(format!(
            "{field} 必须是字符串或数字"
        ))),
    }
}

fn optional_i64_param(params: &Value, field: &str) -> Result<Option<i64>, CoreRpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            match n
                .as_i64()
                .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            {
                Some(v) => Ok(Some(v)),
                None => Err(CoreRpcError::invalid_params(format!("{field} 必须是整数"))),
            }
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed
                    .parse::<i64>()
                    .map(Some)
                    .map_err(|_| CoreRpcError::invalid_params(format!("{field} 必须是整数")))
            }
        }
        Some(_) => Err(CoreRpcError::invalid_params(format!("{field} 必须是整数"))),
    }
}

fn optional_string_array_param(params: &Value, field: &str) -> Result<Vec<String>, CoreRpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(s)) => Ok(vec![s.clone()]),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    Value::Number(n) => out.push(n.to_string()),
                    _ => {
                        return Err(CoreRpcError::invalid_params(format!(
                            "{field} 必须是字符串数组"
                        )));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(CoreRpcError::invalid_params(format!(
            "{field} 必须是字符串数组"
        ))),
    }
}

/// Builds `codinghub-mail` send params from the `mail.send` RPC params.
fn parse_send_mail_params(
    params: &Value,
) -> Result<codinghub_mail::core_send::SendMailParams, CoreRpcError> {
    // `externalFrom` preserves empty-string presence (legacy validator): an
    // explicitly present string (even empty) marks an external sender.
    let external_from = match params.get("externalFrom") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(CoreRpcError::invalid_params("externalFrom 必须是字符串"));
        }
    };
    Ok(codinghub_mail::core_send::SendMailParams {
        to: optional_string_param(params, "to")?.unwrap_or_default(),
        msg_type: optional_string_param(params, "type")?,
        stage: optional_scalar_string(params, "stage")?,
        id: optional_scalar_string(params, "id")?,
        round: optional_scalar_string(params, "round")?,
        verdict: optional_scalar_string(params, "verdict")?,
        pass: optional_scalar_string(params, "pass")?,
        fail: optional_scalar_string(params, "fail")?,
        block: optional_scalar_string(params, "block")?,
        code: optional_scalar_string(params, "code")?,
        metric: optional_scalar_string(params, "metric")?,
        role: optional_scalar_string(params, "role")?,
        from: optional_string_param(params, "from")?,
        external_from,
        summary: optional_string_param(params, "summary")?,
        file: optional_string_param(params, "file")?,
        free_text: optional_string_array_param(params, "freeText")?,
        wait: optional_bool_param(params, "wait")?,
        wait_timeout_ms: optional_i64_param(params, "waitTimeoutMs")?,
        wait_poll_ms: optional_i64_param(params, "waitPollMs")?,
        bypass_rotate_queue: optional_bool_param(params, "bypassRotateQueue")?,
        session_scoped: optional_bool_param(params, "sessionScoped")?,
        bound_native_id: optional_string_param(params, "boundNativeId")?,
        urgent: optional_bool_param(params, "urgent")?,
        system_code: optional_string_param(params, "systemCode")?,
        clear_draft: optional_bool_param(params, "clearDraft")?,
        force: optional_bool_param(params, "force")?,
        idempotency_key: optional_string_param(params, "idempotencyKey")?,
    })
}

/// C1517 / D-C1516-1: registered-project scan set for portal recall without an
/// explicit root (legacy `findStashOwner` / `findLetterOwner` registry scan).
fn recall_candidate_dirs(cfg: &CoreServerConfig) -> Vec<PathBuf> {
    crate::registry::list_registered_project_dirs(&cfg.env)
}

fn push_recall_candidate(out: &mut Vec<String>, raw: &str) {
    let value = raw.trim();
    if !value.is_empty() && value != "—" && !out.iter().any(|v| v == value) {
        out.push(value.to_string());
    }
}

/// Roles that may own mail/stashes in `dir`: roster members first (legacy scan
/// order), then any on-disk mail roles not already listed.
fn recall_roles_for_dir(dir: &Path) -> Vec<String> {
    let mut roles: Vec<String> = Vec::new();
    if let Ok(roster) = parse_roster_file(dir, "local") {
        for member in &roster.members {
            let raw = if member.role.trim().is_empty() {
                member.name.as_str()
            } else {
                member.role.as_str()
            };
            push_recall_candidate(&mut roles, raw);
        }
    }
    for role in codinghub_mail::steps::stash::list_mail_roles_fs(dir) {
        push_recall_candidate(&mut roles, &role);
    }
    roles
}

/// One stash hit found by the recall-by-stash scan.
struct RecallStashHit {
    root: PathBuf,
    role: String,
    mail_id: Option<String>,
}

fn find_recall_stash(roots: &[PathBuf], stash_id: &str) -> Option<RecallStashHit> {
    for root in roots {
        for role in recall_roles_for_dir(root) {
            if let Some(stash) = codinghub_mail::steps::stash::list_stashes(root, &role)
                .into_iter()
                .find(|s| s.stash_id == stash_id)
            {
                return Some(RecallStashHit {
                    root: root.clone(),
                    role,
                    mail_id: stash.meta.mail_id.clone(),
                });
            }
        }
    }
    None
}

/// Structured business-error result for `mail.admin.recall` (legacy portal
/// contract: `code` carries the machine code, the HTTP layer maps the status).
fn recall_business_error(
    code: &str,
    id: Option<&str>,
    role: Option<&str>,
    stash_id: Option<&str>,
) -> Value {
    let mut obj = json!({
        "ok": false,
        "error": code,
        "code": code,
        "state": Value::Null,
        "deadReason": Value::Null,
        "stashesDeleted": 0,
        "idempotent": false,
    });
    obj["id"] = id.map_or(Value::Null, |v| json!(v));
    obj["role"] = role.map_or(Value::Null, |v| json!(v));
    if let Some(sid) = stash_id {
        obj["stashId"] = json!(sid);
    }
    obj
}

/// Resolve a recall target to `(root, role, mail_id)` (C1517 / D-C1516-1):
/// by `stash_id` the owning project/role and the stash-bound `mailId` win
/// (legacy `findStashOwner`); by `id` without an explicit root every
/// registered project is scanned and a multi-project match is `ambiguous_id`
/// instead of silently taking the first hit. `Err` carries the structured
/// business-error result to return to the caller.
fn resolve_recall_target(
    explicit_root: Option<&str>,
    candidate_dirs: &[PathBuf],
    id_opt: Option<&str>,
    stash_opt: Option<&str>,
    role_param: Option<String>,
) -> Result<(PathBuf, Option<String>, String), Value> {
    if let Some(stash_id) = stash_opt {
        let roots: Vec<PathBuf> = match explicit_root {
            Some(raw) => vec![PathBuf::from(raw)],
            None => candidate_dirs.to_vec(),
        };
        let Some(hit) = find_recall_stash(&roots, stash_id) else {
            return Err(recall_business_error(
                "stash_not_found",
                None,
                None,
                Some(stash_id),
            ));
        };
        let mail_id = hit
            .mail_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(mail_id) = mail_id else {
            return Err(recall_business_error(
                "stash_without_mail",
                None,
                Some(hit.role.as_str()),
                Some(stash_id),
            ));
        };
        return Ok((hit.root, Some(hit.role), mail_id));
    }
    let mail_id = id_opt.unwrap_or_default().trim().to_string();
    if let Some(raw) = explicit_root {
        return Ok((PathBuf::from(raw), role_param, mail_id));
    }
    let mut hits: Vec<(PathBuf, String)> = Vec::new();
    for dir in candidate_dirs {
        for role in recall_roles_for_dir(dir) {
            if codinghub_mail::mail::read_mail(dir, &role, &mail_id).is_some() {
                hits.push((dir.clone(), role));
            }
        }
    }
    if hits.is_empty() {
        return Err(recall_business_error(
            "not_found",
            Some(mail_id.as_str()),
            None,
            None,
        ));
    }
    let mut distinct_roots: Vec<&PathBuf> = Vec::new();
    for (dir, _role) in &hits {
        if !distinct_roots.contains(&dir) {
            distinct_roots.push(dir);
        }
    }
    if distinct_roots.len() > 1 || hits.len() > 1 {
        return Err(recall_business_error(
            "ambiguous_id",
            Some(mail_id.as_str()),
            None,
            None,
        ));
    }
    let (dir, role) = hits.into_iter().next().expect("exactly one hit");
    Ok((dir, Some(role), mail_id))
}

/// Candidate pane identifiers for the post-recall gate recheck (legacy
/// `resolveRecallGatePaneCandidates`): the member's roster `hc_term` plus its
/// live terminal `address` resolution, deduplicated in that order.
fn recall_gate_candidates(root: &Path, role: &str, live: &[NormalizedTerminal]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(roster) = parse_roster_file(root, "local") else {
        return out;
    };
    let Some(member) = roster
        .members
        .iter()
        .find(|m| m.role == role || m.name == role)
    else {
        return out;
    };
    let hc_term = member.hc_term.as_deref().unwrap_or("").trim().to_string();
    push_recall_candidate(&mut out, &hc_term);
    if hc_term.is_empty() || hc_term == "—" {
        return out;
    }
    // Real `address` resolution (legacy `memberPaneAddress`): an exact address
    // match wins; otherwise the roster name maps through live `name -> address`.
    if live
        .iter()
        .any(|t| t.address.as_deref() == Some(hc_term.as_str()))
    {
        return out;
    }
    for term in live {
        if term.name.as_deref() == Some(hc_term.as_str())
            && let Some(address) = term.address.as_deref()
        {
            push_recall_candidate(&mut out, address);
            break;
        }
    }
    out
}

/// Post-recall manual-clear gate recheck (legacy
/// `clearManualClearGateAfterRecall`): clear the candidate pane phase only
/// when no `manual_clear` stash and no non-terminal queued letter remains for
/// those panes; never clear a `rotating` pane.
fn clear_manual_clear_gate_after_recall(
    gate: &GateStateStore,
    root: &Path,
    role: &str,
    candidates: &[String],
) -> bool {
    if candidates.is_empty() {
        return false;
    }
    let has_manual_clear = codinghub_mail::steps::stash::list_stashes(root, role)
        .iter()
        .any(|stash| {
            if stash.meta.state != "manual_clear" {
                return false;
            }
            let term = stash.meta.term.as_deref().unwrap_or("").trim();
            term.is_empty() || candidates.iter().any(|c| c == term)
        });
    if has_manual_clear {
        return false;
    }
    let has_queued = codinghub_mail::mail::list_queue(root, role)
        .iter()
        .any(|letter| {
            let state = letter.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "delivered" || state == "dead" {
                return false;
            }
            let target = letter
                .get("targetTerm")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            target.is_empty() || candidates.iter().any(|c| c == target)
        });
    if has_queued {
        return false;
    }
    let snapshot = gate.list_snapshot();
    let panes = snapshot.get("panes").and_then(Value::as_object);
    let present: Vec<String> = candidates
        .iter()
        .filter(|c| {
            panes.is_some_and(|panes| {
                panes.contains_key(c.as_str()) || panes.contains_key(gate.canonical_id(c).as_str())
            })
        })
        .cloned()
        .collect();
    let targets: Vec<String> = if present.is_empty() {
        vec![candidates[0].clone()]
    } else {
        present
    };
    let mut cleared = false;
    for pane in &targets {
        let rotating = panes.is_some_and(|panes| {
            panes
                .get(pane.as_str())
                .or_else(|| panes.get(gate.canonical_id(pane).as_str()))
                .and_then(|entry| entry.get("rotating"))
                .and_then(Value::as_bool)
                == Some(true)
        });
        if rotating {
            continue;
        }
        gate.set_phase(pane, "", 0);
        cleared = true;
    }
    cleared
}

/// Runs one `mail.admin.{recall,retry,requeue}` action inside `spawn_blocking`.
async fn mail_admin_action(
    root: &Path,
    verified: &codinghub_rpc_types::VerifiedCaller,
    params: &Value,
    action: &str,
) -> Result<Value, CoreRpcError> {
    let id = optional_string_param(params, "id")?
        .or(optional_string_param(params, "mailId")?)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CoreRpcError::invalid_params(format!("mail.admin.{action} 需要非空 id")))?;
    let role_param = optional_string_param(params, "role")?;
    let root_owned = root.to_path_buf();
    let verified_owned = verified.clone();
    let id_for_task = id.clone();
    let action_owned = action.to_string();
    let (role, result) = tokio::task::spawn_blocking(move || {
        let role = match role_param {
            Some(r) => r,
            None => codinghub_mail::mail_admin::find_letter_role(&root_owned, &id_for_task)?,
        };
        let outcome = match action_owned.as_str() {
            "recall" => codinghub_mail::mail_admin::recall_mail(
                &root_owned,
                &role,
                &id_for_task,
                Some(&verified_owned),
            ),
            "retry" => codinghub_mail::mail_admin::retry_mail(
                &root_owned,
                &role,
                &id_for_task,
                Some(&verified_owned),
                None,
            ),
            "requeue" => codinghub_mail::mail_admin::requeue_mail(
                &root_owned,
                &role,
                &id_for_task,
                Some(&verified_owned),
                None,
                None,
            ),
            _ => Err(codinghub_rpc_types::CoreRpcError::invalid_params(
                "unknown mail admin action",
            )),
        }?;
        Ok::<
            (String, codinghub_mail::mail_admin::AdminActionResult),
            codinghub_rpc_types::CoreRpcError,
        >((role, outcome))
    })
    .await
    .map_err(|e| CoreRpcError::internal(format!("mail admin blocking task failed: {e}")))?
    .map_err(map_mail_error)?;
    let mut value = serde_json::to_value(&result)
        .map_err(|e| CoreRpcError::internal(format!("serialize mail admin result: {e}")))?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
        obj.insert("role".to_string(), json!(role));
        obj.insert("command".to_string(), json!(action));
    }
    Ok(value)
}

fn verify_high_priv_caller(
    method: &str,
    caller: &CallerContext,
    env: &HashMap<String, String>,
) -> Result<(), CoreRpcError> {
    if !HIGH_PRIV_WRITE_METHODS.contains(&method) && method != "limits.set" {
        return Ok(());
    }
    let proc_root = proc_root_from_env(env);
    if proc_root != Path::new("/proc") || is_test_mode(env) {
        return Ok(());
    }
    let Some(pid) = caller.pid else {
        return Err(CoreRpcError::caller_unverified(format!(
            "{method} 需要存活的 caller.pid"
        )));
    };
    if !is_pid_alive(pid, &proc_root) {
        return Err(CoreRpcError::caller_unverified(format!(
            "{method} 调用方 PID 不存在或已退出: {pid}"
        )));
    }
    Ok(())
}

fn is_lifecycle_method(method: &str) -> bool {
    matches!(
        method,
        "schedule.list"
            | "schedule.upsert"
            | "schedule.delete"
            | "schedule.toggle"
            | "schedule.runNow"
            | "watchdog.status"
            | "watchdog.tick"
            | "watchdog.start"
            | "watchdog.stop"
            | "watchdog.alerts"
            | "seat.revive"
            | "seat.env"
            | "rotate.capabilities"
            | "rotate.settingsGet"
            | "rotate.settingsSave"
            | "rotate.settingsReset"
            | "limits.get"
            | "limits.set"
            | "rotate.active"
            | "rotate.search"
            | "rotate.prepare"
            | "rotate.exec"
            | "rotate.complete"
            | "rotate.cancel"
            | "rotate.force"
            | "rotate.adopt"
    )
}

/// Reject any external RPC payload attempting to smuggle the internal
/// `watchdog-internal` caller marker (C1472 §5).
fn params_try_spoof_watchdog_internal(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if kl == "watchdoginternal" || kl == "watchdog_internal" || kl == "--watchdog-internal" {
                    return true;
                }
                if params_try_spoof_watchdog_internal(v) {
                    return true;
                }
            }
            false
        }
        Value::Array(items) => items.iter().any(|item| match item {
            Value::String(s) => s.trim() == "--watchdog-internal",
            other => params_try_spoof_watchdog_internal(other),
        }),
        _ => false,
    }
}

fn format_subcli_ops_output(method: &str, cmd_key: &str, json_mode: bool, val: &Value, lang: &str) -> String {
    if json_mode {
        return serde_json::to_string_pretty(val).unwrap_or_default();
    }
    match method {
        "subcli.spawn" => serde_json::from_value::<codinghub_subcli::rpc::SubcliSpawnResult>(val.clone())
            .map(|r| codinghub_subcli::rpc::format_spawn_text(&r))
            .unwrap_or_else(|_| codinghub_cli::format::format_result_text(cmd_key, val, lang)),
        "subcli.run" => serde_json::from_value::<codinghub_subcli::rpc::SubcliRunResult>(val.clone())
            .map(|r| codinghub_subcli::rpc::format_run_text(&r))
            .unwrap_or_else(|_| codinghub_cli::format::format_result_text(cmd_key, val, lang)),
        "subcli.status" => serde_json::from_value::<codinghub_rpc_types::SubcliStatusResult>(val.clone())
            .map(|r| codinghub_subcli::rpc::format_status_text(&r))
            .unwrap_or_else(|_| codinghub_cli::format::format_result_text(cmd_key, val, lang)),
        "subcli.gc" => serde_json::from_value::<codinghub_rpc_types::SubcliGcResult>(val.clone())
            .map(|r| codinghub_subcli::rpc::format_gc_text(&r))
            .unwrap_or_else(|_| codinghub_cli::format::format_result_text(cmd_key, val, lang)),
        _ => {
            if let Some(output) = val.get("output").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                output.to_string()
            } else {
                codinghub_cli::format::format_result_text(cmd_key, val, lang)
            }
        }
    }
}

fn canonical_subcli_idem_payload(payload: &Value, idem_root: &Path) -> Value {
    let mut clean = payload.clone();
    if let Some(obj) = clean.as_object_mut() {
        obj.remove("idempotencyKey");
        obj.remove("dir");
        obj.remove("root");
        obj.insert(
            "projectRoot".to_string(),
            Value::String(idem_root.to_string_lossy().into_owned()),
        );
    }
    if let Ok(mut tp) = serde_json::from_value::<codinghub_rpc_types::SubcliTaskParams>(clean.clone()) {
        tp.project_root = Some(idem_root.to_string_lossy().into_owned());
        let tf = tp.task_file.clone().flatten().or_else(|| tp.file.clone().flatten());
        tp.file = tf.as_ref().map(|s| Some(s.clone()));
        tp.task_file = tf.map(Some);
        let msg = tp.message.clone().flatten().or_else(|| tp.task.clone().flatten());
        tp.task = msg.as_ref().map(|s| Some(s.clone()));
        tp.message = msg.map(Some);
        if let Ok(v) = serde_json::to_value(&tp) {
            return v;
        }
    }
    clean
}

fn map_subcli_err(e: codinghub_subcli::error::SubcliError) -> CoreRpcError {
    CoreRpcError::new(e.code, e.message, e.exit_code)
        .with_details(json!({ "reason": e.reason.unwrap_or_default() }))
}

async fn run_subcli_task_once(
    sc: Arc<codinghub_subcli::rpc::SubcliService>,
    verified: codinghub_rpc_types::VerifiedCaller,
    method: String,
    payload: Value,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, CoreRpcError> {
    let m_err = method.clone();
    tokio::task::spawn_blocking(move || {
        if method == "subcli.run"
            && let Ok(tp) = serde_json::from_value::<codinghub_rpc_types::SubcliTaskParams>(payload.clone())
        {
            return sc
                .run_cancellable(Some(&verified), &tp, cancel)
                .and_then(|r| serde_json::to_value(r).map_err(codinghub_subcli::error::SubcliError::from));
        }
        if method == "subcli.spawn"
            && let Ok(tp) = serde_json::from_value::<codinghub_rpc_types::SubcliTaskParams>(payload.clone())
        {
            let wait_flag = tp.wait.as_ref().is_some_and(|w| !w.is_null() && w != &Value::Bool(false));
            return sc
                .spawn_or_run_cancellable(Some(&verified), &tp, wait_flag, cancel)
                .and_then(|(sp, rn)| {
                    if let Some(r) = rn {
                        serde_json::to_value(r).map_err(codinghub_subcli::error::SubcliError::from)
                    } else {
                        serde_json::to_value(sp).map_err(codinghub_subcli::error::SubcliError::from)
                    }
                });
        }
        sc.dispatch(Some(&verified), &method, payload)
    })
    .await
    .map_err(|e| CoreRpcError::internal(format!("subcli 任务异常终止 ({m_err}): {e}")))?
    .map_err(map_subcli_err)
}

async fn dispatch_subcli_task_idempotent(
    method: &str,
    payload: &Value,
    idem_key: Option<&str>,
    root_for_idem: Option<&Path>,
    verified: &codinghub_rpc_types::VerifiedCaller,
    rt: &ServerRuntimeCtx,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<(Value, bool), CoreRpcError> {
    if let (Some(key), Some(idem_root)) = (idem_key, root_for_idem) {
        let sub = method.strip_prefix("subcli.").unwrap_or(method);
        codinghub_subcli::jobs::assert_entry_allowed(sub, verified).map_err(map_subcli_err)?;
        codinghub_subcli::jobs::assert_caller_resolved(verified).map_err(map_subcli_err)?;
        let canon = canonical_subcli_idem_payload(payload, idem_root);
        let opts = codinghub_mail::idempotency::IdempotencyOptions {
            method,
            key: Some(key),
            payload: &canon,
            ttl_ms: codinghub_mail::idempotency::DEFAULT_TTL_MS,
            max_entries: codinghub_mail::idempotency::DEFAULT_MAX_ENTRIES,
        };
        let sc_c = Arc::clone(&rt.subcli);
        let v_c = verified.clone();
        let m_c = method.to_string();
        let p_c = canon.clone();
        let kick_c = Arc::clone(&rt.delivery_kick);
        let outcome = codinghub_mail::idempotency::with_idempotency_async(
            idem_root,
            &opts,
            |_: &Value| true,
            move || async move {
                // C1547: Shared idempotent task never inherits a single caller's cancel flag.
                let val = run_subcli_task_once(sc_c, v_c, m_c, p_c, None)
                    .await
                    .map_err(|e| codinghub_rpc_types::CoreRpcError::new(e.code, e.message, e.exit_code))?;
                kick_c.notify_one();
                Ok(val)
            },
        )
        .await
        .map_err(map_mail_error)?;
        return Ok((outcome.value, outcome.replayed));
    }
    let val = run_subcli_task_once(
        Arc::clone(&rt.subcli),
        verified.clone(),
        method.to_string(),
        payload.clone(),
        cancel,
    )
    .await?;
    rt.delivery_kick.notify_one();
    Ok((val, false))
}

/// C1483 §2 (Erratum 31): Minimal `ops.exec` dispatcher supporting ONLY `op: "subcli"`.
/// All other legacy ops are removed and rejected with guidance to use the new
/// `codinghub` CLI. Arguments are parsed strictly via `codinghub_cli::parse::parse_cli`
/// (zero hand-rolled flag mapping), `stdout` emits plain `output` text matching the
/// legacy command (unless `--json`), `timeoutMs` enforces `timedOut`, and
/// `idempotencyKey` deduplicates `subcli.spawn` and `subcli.run` via `codinghub_mail::idempotency`.
async fn try_dispatch_ops_native(
    params: &Value,
    verified: &codinghub_rpc_types::VerifiedCaller,
    cfg: &CoreServerConfig,
    rt: &ServerRuntimeCtx,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, CoreRpcError> {
    let Some(op) = params
        .get("op")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(CoreRpcError::invalid_params("ops.exec 缺少 op 参数"));
    };
    let args: Vec<String> = match params.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(CoreRpcError::invalid_params("args 必须是字符串数组"));
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err(CoreRpcError::invalid_params("args 必须是字符串数组")),
    };
    let top_idem: Option<String> = match params.get("idempotencyKey").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Some(_) => return Err(CoreRpcError::invalid_params("idempotencyKey 必须是字符串")),
    };
    let timeout_ms: Option<u64> = match params.get("timeoutMs").filter(|v| !v.is_null()) {
        None => None,
        Some(raw) => {
            let Some(n) = raw.as_i64().filter(|&n| n > 0) else {
                return Err(CoreRpcError::invalid_params("timeoutMs 必须是正整数"));
            };
            Some(n as u64)
        }
    };

    if op != "subcli" {
        return Err(CoreRpcError::invalid_params(format!(
            "ops.exec 不再支持 op={op}；请用新的 codinghub 命令"
        )));
    }

    let make_env = |exit_code: i32, stdout: String, stderr: String, timed_out: bool, replayed: bool| -> Value {
        json!({
            "op": "subcli",
            "exitCode": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "stdoutTruncated": false,
            "stderrTruncated": false,
            "timedOut": timed_out,
            "replayed": replayed,
        })
    };

    let lang = verified.lang.as_deref().unwrap_or("zh").to_string();
    let cwd = if !verified.cwd.as_os_str().is_empty() {
        verified.cwd.clone()
    } else if let Some(ref pr) = verified.project_root {
        pr.clone()
    } else {
        cfg.repo_root.clone()
    };
    let cli_ctx = codinghub_cli::parse::Ctx {
        env: cfg.env.clone(),
        cwd,
        lang: lang.clone(),
    };
    let mut cli_args = Vec::with_capacity(args.len() + 1);
    cli_args.push("subcli".to_string());
    cli_args.extend(args);

    let action = codinghub_cli::parse::parse_cli(&cli_ctx, &cli_args);
    let rpc_action = match action {
        codinghub_cli::parse::Action::Rpc(a) if a.method.starts_with("subcli.") => a,
        codinghub_cli::parse::Action::SubcliAttach { .. } => {
            return Ok(make_env(
                2,
                String::new(),
                "交互子命令 attach 仅支持本地 TTY，禁止经 ops.exec 调用".to_string(),
                false,
                false,
            ));
        }
        codinghub_cli::parse::Action::Help(text) => {
            return Ok(make_env(0, text, String::new(), false, false));
        }
        codinghub_cli::parse::Action::Error { message, exit_code } => {
            return Ok(make_env(exit_code.max(1), String::new(), message, false, false));
        }
        _ => {
            return Ok(make_env(
                2,
                String::new(),
                "ops.exec subcli 参数无法映射到受支持的 subcli 操作".to_string(),
                false,
                false,
            ));
        }
    };

    if verified.is_external && HIGH_PRIV_WRITE_METHODS.contains(&rpc_action.method.as_str()) {
        return Err(CoreRpcError::new(
            "ROLE_FORBIDDEN",
            format!("外部非席位调用方禁止调用写方法 {}", rpc_action.method),
            2,
        ));
    }

    let mut payload = rpc_action.params;
    if let Some(obj) = payload.as_object_mut() {
        let missing_root = obj
            .get("projectRoot")
            .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()));
        if missing_root {
            if let Some(r) = params
                .get("projectRoot")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                obj.insert("projectRoot".to_string(), Value::String(r.to_string()));
            } else if let Some(ref pr) = verified.project_root {
                obj.insert(
                    "projectRoot".to_string(),
                    Value::String(pr.to_string_lossy().into_owned()),
                );
            }
        }
    }

    let method = rpc_action.method;
    let cmd_key = rpc_action.cmd_key;
    let json_mode = rpc_action.json;
    let effective_timeout_ms = timeout_ms.or(rpc_action.timeout_ms);
    let effective_idem = top_idem.or(rpc_action.idempotency_key);
    let root_for_idem = payload
        .get("projectRoot")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| verified.project_root.clone());

    let sc = Arc::clone(&rt.subcli);
    let v = verified.clone();
    let kick = Arc::clone(&rt.delivery_kick);
    let cancel_flag = cancel.unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let cancel_for_exec = Arc::clone(&cancel_flag);
    let exec_fut = async move {
        if matches!(method.as_str(), "subcli.spawn" | "subcli.run") {
            let res = dispatch_subcli_task_idempotent(
                &method,
                &payload,
                effective_idem.as_deref(),
                root_for_idem.as_deref(),
                &v,
                rt,
                Some(Arc::clone(&cancel_for_exec)),
            )
            .await;
            return match res {
                Ok((val, replayed)) => {
                    let out = format_subcli_ops_output(&method, &cmd_key, json_mode, &val, &lang);
                    Ok(make_env(0, out, String::new(), false, replayed))
                }
                Err(e) if e.code == "IDEMPOTENCY_CONFLICT" => Err(e),
                Err(e) => Ok(make_env(e.exit_code.max(1), String::new(), e.message, false, false)),
            };
        }

        let m_c = method.clone();
        let r = tokio::task::spawn_blocking(move || sc.dispatch(Some(&v), &m_c, payload))
            .await
            .map_err(|e| CoreRpcError::internal(format!("ops.exec {method} panicked: {e}")))?;
        Ok(match r {
            Ok(val) => {
                if HIGH_PRIV_WRITE_METHODS.contains(&method.as_str()) {
                    kick.notify_one();
                }
                let out = format_subcli_ops_output(&method, &cmd_key, json_mode, &val, &lang);
                make_env(0, out, String::new(), false, false)
            }
            Err(e) => make_env(e.exit_code.max(1), String::new(), e.message, false, false),
        })
    };

    if let Some(ms) = effective_timeout_ms {
        match tokio::time::timeout(Duration::from_millis(ms), exec_fut).await {
            Ok(res) => res,
            Err(_) => {
                // C1486 §2: Release wait.lock promptly on ops.exec timeout.
                cancel_flag.store(true, Ordering::Release);
                Ok(make_env(
                    124,
                    String::new(),
                    format!("ops.exec subcli 超时（{ms}ms）"),
                    true,
                    false,
                ))
            }
        }
    } else {
        exec_fut.await
    }
}

async fn dispatch_request(
    method: &str,
    params: &Value,
    caller: &CallerContext,
    peer_pid: Option<u32>,
    cfg: &CoreServerConfig,
    rt: &ServerRuntimeCtx,
) -> Result<Value, CoreRpcError> {
    dispatch_request_with_cancel(method, params, caller, peer_pid, cfg, rt, None).await
}

async fn dispatch_request_with_cancel(
    method: &str,
    params: &Value,
    caller: &CallerContext,
    peer_pid: Option<u32>,
    cfg: &CoreServerConfig,
    rt: &ServerRuntimeCtx,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<Value, CoreRpcError> {
    let loop_flags = rt.loop_flags;
    let loop_runtime = &rt.loop_runtime;
    let seat_enabled = is_seat_state_enabled(&cfg.env);

    verify_high_priv_caller(method, caller, &cfg.env)?;

    match method {
        "core.health" => {
            let herdr_stats = cfg.herdr.stats().await;
            let override_path = cfg
                .env
                .get("CODINGHUB_ENGINES_JSON")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let catalog = load_engine_capabilities(override_path.as_deref());
            let engines_summary = build_engine_capabilities_summary(&catalog);
            Ok(json!({
                "ok": true,
                "pid": std::process::id(),
                "socketPath": cfg.socket_path.to_string_lossy(),
                "herdr": {
                    "connected": herdr_stats.connected,
                    "lastEventMs": herdr_stats.last_event_ms,
                    "reconnects": herdr_stats.reconnects,
                    "seq": herdr_stats.seq,
                    "terminalCount": herdr_stats.terminal_count,
                },
                "methods": active_rpc_methods(seat_enabled),
                "scriptsDir": cfg.repo_root.join("scripts").to_string_lossy(),
                "version": CORE_VERSION_TAG,
                "protocolVersion": CORE_PROTOCOL_VERSION,
                "capabilities": active_capabilities(seat_enabled),
                "engines": engines_summary,
                "loops": loop_flags.loops_json(),
                "loopEnv": CoreLoopFlags::loop_env_json(),
                "loopsRunning": loop_runtime.running_json(),
                "loopsLastRunMs": loop_runtime.last_run_ms_json(),
                "loopsLastRunByProject": loop_runtime.last_run_by_project_json(),
                "loopsInFlight": loop_runtime.in_flight_json(),
                "loopsErrors": loop_runtime.errors_json(),
            }))
        }

        "hc.list" => {
            let all = optional_bool_param(params, "all")?;
            let fresh = optional_bool_param(params, "fresh")?;
            let explicit_project_root = optional_string_param(params, "projectRoot")?;
            let seat_state_enabled = is_seat_state_enabled(&cfg.env);
            let include_core_seat_state =
                seat_state_enabled && optional_bool_param(params, "includeCoreSeatState")?;
            let include_foreground = optional_bool_param(params, "includeForeground")?;

            let (raw_terminals, from_cache): (Arc<Vec<NormalizedTerminal>>, bool) = if fresh {
                let val = cfg
                    .herdr
                    .rpc_call("terminal.list", json!({ "all": all }), None)
                    .await?;
                let arr = val
                    .as_array()
                    .or_else(|| val.get("terminals").and_then(|v| v.as_array()));
                (
                    Arc::new(
                        arr.map(|a| a.iter().map(normalize_terminal).collect())
                            .unwrap_or_default(),
                    ),
                    false,
                )
            } else if !cfg.herdr.is_snapshot_ready() {
                let val = cfg
                    .herdr
                    .rpc_call("terminal.list", json!({ "all": all }), None)
                    .await?;
                let arr = val
                    .as_array()
                    .or_else(|| val.get("terminals").and_then(|v| v.as_array()));
                (
                    Arc::new(
                        arr.map(|a| a.iter().map(normalize_terminal).collect())
                            .unwrap_or_default(),
                    ),
                    false,
                )
            } else {
                (cfg.herdr.list_snapshot_arc().await, true)
            };

            let herdr_seq = cfg.herdr.stats().await.seq;
            let project_root = optional_project_context(
                explicit_project_root.as_deref(),
                caller,
                &cfg.env,
                &raw_terminals,
            );
            let proc_root = proc_root_from_env(&cfg.env);
            let override_path = cfg
                .env
                .get("CODINGHUB_ENGINES_JSON")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let catalog = load_engine_capabilities(override_path.as_deref());

            let roster_members = project_root
                .as_deref()
                .and_then(|root| parse_roster_file(root, "local").ok())
                .map(|r| r.members)
                .unwrap_or_default();
            // C1580: snapshot seat_state ONCE per request instead of per-terminal get_state().
            let seat_map = if seat_state_enabled {
                Some(cfg.seat_state.snapshot_map().await)
            } else {
                None
            };
            let mut probe_cache: HashMap<String, crate::herdr_adapter::WatchAndSubcliProbe> =
                HashMap::new();
            let terminals_iter = raw_terminals
                .iter()
                .filter(|t| all || t.state.as_deref() == Some("live"));
            let mut enriched = Vec::with_capacity(if all { raw_terminals.len() } else { 16 });
            for t in terminals_iter {
                enriched.push(enrich_terminal_view(
                    t,
                    project_root.as_deref(),
                    &roster_members,
                    &proc_root,
                    &catalog,
                    seat_map.as_ref(),
                    &mut probe_cache,
                    include_core_seat_state,
                    include_foreground,
                ));
            }
            Ok(json!({
                "fromCache": from_cache,
                "seq": herdr_seq,
                "terminals": enriched,
            }))
        }

        "hc.get" => {
            let id = params
                .get("terminal")
                .or_else(|| params.get("id"))
                .or_else(|| params.get("address"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreRpcError::invalid_params("hc.get 需要非空 terminal"))?;
            let fresh = optional_bool_param(params, "fresh")?;
            let explicit_project_root = optional_string_param(params, "projectRoot")?;
            let seat_state_enabled = is_seat_state_enabled(&cfg.env);
            let include_core_seat_state =
                seat_state_enabled && optional_bool_param(params, "includeCoreSeatState")?;
            let include_foreground = optional_bool_param(params, "includeForeground")?;

            let (term, from_cache) = if !fresh {
                if let Some(t) = cfg.herdr.get_snapshot(id).await {
                    (t, true)
                } else {
                    let raw = cfg
                        .herdr
                        .rpc_call("terminal.get", json!({ "terminal": id }), None)
                        .await
                        .map_err(|e| {
                            if e.code == "NOT_FOUND" {
                                CoreRpcError::not_found(format!("未找到终端：{id}"))
                            } else {
                                e
                            }
                        })?;
                    (normalize_terminal(&raw), false)
                }
            } else {
                let raw = cfg
                    .herdr
                    .rpc_call("terminal.get", json!({ "terminal": id }), None)
                    .await
                    .map_err(|e| {
                        if e.code == "NOT_FOUND" {
                            CoreRpcError::not_found(format!("未找到终端：{id}"))
                        } else {
                            e
                        }
                    })?;
                (normalize_terminal(&raw), false)
            };

            let ctx_arc = cfg.herdr.list_snapshot_arc().await;
            let project_root = if ctx_arc
                .iter()
                .any(|t| t.address == term.address && t.name == term.name)
            {
                optional_project_context(
                    explicit_project_root.as_deref(),
                    caller,
                    &cfg.env,
                    &ctx_arc,
                )
            } else {
                let mut ctx_terms = ctx_arc.as_ref().clone();
                ctx_terms.push(term.clone());
                optional_project_context(
                    explicit_project_root.as_deref(),
                    caller,
                    &cfg.env,
                    &ctx_terms,
                )
            };
            let proc_root = proc_root_from_env(&cfg.env);
            let override_path = cfg
                .env
                .get("CODINGHUB_ENGINES_JSON")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let catalog = load_engine_capabilities(override_path.as_deref());
            let roster_members = project_root
                .as_deref()
                .and_then(|root| parse_roster_file(root, "local").ok())
                .map(|r| r.members)
                .unwrap_or_default();
            let seat_map = if seat_state_enabled {
                Some(cfg.seat_state.snapshot_map().await)
            } else {
                None
            };
            let mut probe_cache = HashMap::new();
            let view = enrich_terminal_view(
                &term,
                project_root.as_deref(),
                &roster_members,
                &proc_root,
                &catalog,
                seat_map.as_ref(),
                &mut probe_cache,
                include_core_seat_state,
                include_foreground,
            );
            Ok(json!({
                "fromCache": from_cache,
                "terminal": view,
            }))
        }

        "project.resolve" => {
            let explicit = optional_string_param(params, "projectRoot")?;
            let live = cfg.herdr.list_snapshot().await;
            let verified = verify_caller_strict(explicit.as_deref(), caller, peer_pid, &cfg.env, &live)?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            let resolved = resolve_project(explicit.as_deref(), caller, &cfg.env, &live);
            if !resolved.ok || resolved.project_root.is_none() {
                return Err(CoreRpcError::new(
                    "PROJECT_NOT_FOUND",
                    resolved
                        .reason
                        .unwrap_or_else(|| "未能在注册表项目中定位调用方归属（终端与 cwd 均未命中）".to_string()),
                    3,
                ));
            }
            Ok(resolved.to_rpc_value())
        }

        "who.list" => {
            let explicit = optional_string_param(params, "projectRoot")?;
            let live = cfg.herdr.list_snapshot().await;
            let _ = verify_caller_strict(explicit.as_deref(), caller, peer_pid, &cfg.env, &live)?;
            let resolved = resolve_project(explicit.as_deref(), caller, &cfg.env, &live);
            let Some(root_str) = resolved.project_root.as_deref() else {
                return Err(CoreRpcError::new(
                    "PROJECT_NOT_FOUND",
                    resolved.reason.unwrap_or_else(|| {
                        "who.list 未找到项目根，请传 projectRoot 或设置 CODINGHUB_PROJECT_ROOT"
                            .to_string()
                    }),
                    3,
                ));
            };
            let proc_root = proc_root_from_env(&cfg.env);
            let override_path = cfg
                .env
                .get("CODINGHUB_ENGINES_JSON")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let catalog = load_engine_capabilities(override_path.as_deref());
            let seat_states = if is_seat_state_enabled(&cfg.env) {
                Some(cfg.seat_state.snapshot_map().await)
            } else {
                None
            };
            let res = build_who_list(
                Path::new(root_str),
                resolved.rpc_via(),
                &live,
                &proc_root,
                &catalog,
                seat_states.as_ref(),
            )?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }

        "ledger.read" => {
            let is_en = normalize_caller_lang(caller.lang.as_deref()) == Some("en");
            let explicit = optional_string_param(params, "projectRoot")?;
            let live = cfg.herdr.list_snapshot().await;
            let _ = verify_caller_strict(explicit.as_deref(), caller, peer_pid, &cfg.env, &live)?;
            let resolved = resolve_project(explicit.as_deref(), caller, &cfg.env, &live);
            let Some(root_str) = resolved.project_root.as_deref() else {
                return Err(CoreRpcError::new(
                    "PROJECT_NOT_FOUND",
                    if is_en {
                        "ledger.read could not resolve project root; pass projectRoot or set CODINGHUB_PROJECT_ROOT"
                            .to_string()
                    } else {
                        resolved.reason.unwrap_or_else(|| {
                            "ledger.read 未找到项目根，请传 projectRoot 或设置 CODINGHUB_PROJECT_ROOT"
                                .to_string()
                        })
                    },
                    3,
                ));
            };
            let category = params
                .get("category")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CoreRpcError::invalid_params(if is_en {
                        "ledger.read missing required category parameter"
                    } else {
                        "ledger.read 缺少 category 参数"
                    })
                })?;
            let selector = match params.get("selector") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                }
                Some(Value::Number(n)) => Some(n.to_string()),
                Some(_) => {
                    return Err(CoreRpcError::invalid_params(if is_en {
                        "selector must be a string or number"
                    } else {
                        "selector 必须是字符串或数字"
                    }));
                }
            };
            let latest = match params.get("latest") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => match n.as_u64() {
                    Some(v) if v > 0 => Some(v),
                    _ => {
                        return Err(CoreRpcError::invalid_params(if is_en {
                            "latest must be a positive integer"
                        } else {
                            "latest 必须为正整数"
                        }));
                    }
                },
                Some(_) => {
                    return Err(CoreRpcError::invalid_params(if is_en {
                        "latest must be a positive integer"
                    } else {
                        "latest 必须为正整数"
                    }));
                }
            };
            let res = read_ledger_document_with_lang(
                Path::new(root_str),
                category,
                selector.as_deref(),
                latest,
                caller.lang.as_deref(),
            )?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }

        "decision.nextId" | "decision.append" | "decision.amend" => {
            let explicit = optional_string_param(params, "projectRoot")?;
            let live = cfg.herdr.list_snapshot().await;
            let verified =
                verify_caller_strict(explicit.as_deref(), caller, peer_pid, &cfg.env, &live)?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            let root = verified
                .require_project_root()
                .map_err(|e| CoreRpcError::new(e.code, e.message, e.exit_code))?
                .to_path_buf();
            let roster_md = codinghub_scaffold::decision::read_roster_text(&root);
            let has_arch = codinghub_scaffold::decision::has_on_duty_architect(&roster_md);
            let dc = codinghub_scaffold::decision::decision_caller_from_verified(
                Some(&verified),
                has_arch,
            )
            .map_err(|e| CoreRpcError::new(e.code, e.message, e.exit_code))?;

            // Reject privilege escalation via `from` / `owner` params by non-human callers.
            if !verified.is_verified_host_human() {
                for key in ["from", "owner"] {
                    if let Some(claimed) = optional_string_param(params, key)? {
                        let c = claimed.trim();
                        if !c.is_empty()
                            && verified.seat.as_deref() != Some(c)
                            && verified.position.as_deref() != Some(c)
                        {
                            return Err(CoreRpcError::new(
                                "DECISION_FORBIDDEN",
                                format!(
                                    "[DECISION_FORBIDDEN] Cannot claim {key}=\"{c}\" as {}",
                                    verified.owner_label()
                                ),
                                2,
                            ));
                        }
                    }
                }
            }

            let map_err = |e: codinghub_scaffold::decision::DecisionError| {
                CoreRpcError::new(e.code, e.message, e.exit_code)
            };
            let resolve_body = || -> Result<String, CoreRpcError> {
                if let Some(body) = optional_string_param(params, "body")? {
                    return Ok(body);
                }
                if let Some(body_file) = optional_string_param(params, "bodyFile")? {
                    let path = verified
                        .resolve_path_checked(&body_file)
                        .map_err(|e| CoreRpcError::new(e.code, e.message, e.exit_code))?;
                    return std::fs::read_to_string(&path).map_err(|err| {
                        CoreRpcError::new(
                            "BODY_NOT_FOUND",
                            format!("无法读取 bodyFile {}: {err}", path.display()),
                            2,
                        )
                    });
                }
                Ok(String::new())
            };

            match method {
                "decision.nextId" => {
                    let out = codinghub_scaffold::decision::next_id(&root, &dc).map_err(map_err)?;
                    Ok(json!({ "ok": true, "id": out.id, "num": out.num }))
                }
                "decision.append" => {
                    let title = optional_string_param(params, "title")?.unwrap_or_default();
                    let body = resolve_body()?;
                    let opts = codinghub_scaffold::decision::DecisionAppendOpts {
                        title,
                        body,
                        id: optional_string_param(params, "id")?,
                        date: optional_string_param(params, "date")?,
                    };
                    let res = codinghub_scaffold::decision::append_decision(&root, &dc, &opts)
                        .map_err(map_err)?;
                    serde_json::to_value(res)
                        .map_err(|e| CoreRpcError::internal(format!("serialize decision: {e}")))
                }
                "decision.amend" => {
                    let id = optional_string_param(params, "id")?.unwrap_or_default();
                    let body = resolve_body()?;
                    let opts = codinghub_scaffold::decision::DecisionAmendOpts { id, body };
                    let res = codinghub_scaffold::decision::amend_decision(&root, &dc, &opts)
                        .map_err(map_err)?;
                    serde_json::to_value(res)
                        .map_err(|e| CoreRpcError::internal(format!("serialize decision: {e}")))
                }
                _ => unreachable!(),
            }
        }

        "coord.nextId" => {
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            let idempotency_key = optional_string_param(params, "idempotencyKey")?;
            let result = codinghub_mail::core_send::allocate_coord_id_core(
                &root,
                Some(&verified),
                idempotency_key.as_deref(),
            )
            .await
            .map_err(map_mail_error)?;
            serde_json::to_value(result)
                .map_err(|e| CoreRpcError::internal(format!("serialize coord.nextId: {e}")))
        }

        "mail.send" => {
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            // Idempotency (incl. in-flight coalescing) lives inside
            // `send_mail_core` via `with_idempotency_async`.
            let send_params = parse_send_mail_params(params)?;
            let live_terms: Vec<String> = cfg
                .herdr
                .list_snapshot()
                .await
                .iter()
                .flat_map(|t| [t.address.clone(), t.name.clone()])
                .flatten()
                .collect();
            let probe = |term: &str| live_terms.iter().any(|t| t.as_str() == term);
            let result = if cfg.herdr.is_snapshot_ready() {
                codinghub_mail::core_send::send_mail_core(
                    &root,
                    &send_params,
                    Some(&verified),
                    Some(&probe as &(dyn Fn(&str) -> bool + Sync)),
                )
                .await
            } else {
                codinghub_mail::core_send::send_mail_core(
                    &root,
                    &send_params,
                    Some(&verified),
                    None,
                )
                .await
            }
            .map_err(map_mail_error)?;
            rt.delivery_kick.notify_one();
            serde_json::to_value(result)
                .map_err(|e| CoreRpcError::internal(format!("serialize mail.send: {e}")))
        }

        "mail.read" => {
            let is_en = normalize_caller_lang(caller.lang.as_deref()) == Some("en");
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            verified.require_not_subcli().map_err(map_mail_error)?;
            let requested = optional_string_param(params, "role")?;
            let target_role = if verified.is_verified_host_human() {
                let Some(role) = requested else {
                    return Err(CoreRpcError::invalid_params(if is_en {
                        "Host call to mail.read requires role"
                    } else {
                        "宿主机调用 mail.read 必须传入 role"
                    }));
                };
                let is_member = crate::registry::parse_roster_file(&root, "local")
                    .map(|roster| {
                        roster
                            .members
                            .iter()
                            .any(|m| (m.role == role || m.name == role) && m.role != "human")
                    })
                    .unwrap_or(false);
                if !is_member {
                    return Err(CoreRpcError::new(
                        "ROLE_UNMAPPED",
                        if is_en {
                            format!("Role is not a non-human member in project roster: {role}")
                        } else {
                            format!("role 不在项目 roster 非 human 成员内：{role}")
                        },
                        3,
                    ));
                }
                role
            } else {
                let own = codinghub_mail::mail::resolve_read_role(Some(&verified)).map_err(|e| {
                    let mut mapped = map_mail_error(e);
                    if is_en && mapped.code == "ROLE_UNMAPPED" && verified.hc_term.is_some() {
                        mapped.message = "Unable to map caller herdr terminal to a project roster seat; mailbox read denied".to_string();
                    }
                    mapped
                })?;
                if let Some(req) = requested.as_deref()
                    && req != own
                {
                    return Err(CoreRpcError::new(
                        "ROLE_UNMAPPED",
                        format!("越权：只能读取本人席位（{own}）的信箱，拒绝代读 {req}"),
                        3,
                    ));
                }
                own
            };
            let root_owned = root.clone();
            let verified_owned = verified.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                codinghub_mail::mail::read_own_mailbox(
                    &root_owned,
                    &target_role,
                    Some(&verified_owned),
                    None,
                    None,
                    None,
                )
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("mail.read blocking task failed: {e}")))?
            .map_err(map_mail_error)?;
            let mut output = outcome.lines.join("\n");
            if is_en && outcome.count == 0 && output.contains("没有未读信") {
                output = format!("(Post office: {} has no unread mail)", outcome.role);
            }
            let mut obj = serde_json::Map::new();
            obj.insert("ok".into(), json!(outcome.ok));
            obj.insert("projectRoot".into(), json!(root.display().to_string()));
            obj.insert("role".into(), json!(outcome.role));
            obj.insert("count".into(), json!(outcome.count));
            obj.insert("delivered".into(), json!(outcome.delivered));
            obj.insert("remaining".into(), json!(outcome.remaining));
            obj.insert("heldForRotate".into(), json!(outcome.held_for_rotate));
            obj.insert("output".into(), json!(output));
            if let Some(ref e) = outcome.error {
                obj.insert("error".into(), json!(e));
            }
            if let Some(ref fid) = outcome.failed_id {
                obj.insert("failedId".into(), json!(fid));
            }
            if let Some(ref det) = outcome.detail {
                obj.insert("detail".into(), json!(det));
            }
            if let Some(ref rearm) = outcome.rearm_instruction {
                obj.insert("rearmInstruction".into(), json!(rearm));
            }
            Ok(Value::Object(obj))
        }

        "mail.inbox" => {
            let is_en = normalize_caller_lang(caller.lang.as_deref()) == Some("en");
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            verified.require_not_subcli().map_err(map_mail_error)?;
            let requested = optional_string_param(params, "role")?;
            let target_role = if let Some(req) = requested {
                if verified.is_verified_host_human() || verified.is_leader() {
                    req
                } else {
                    let own = codinghub_mail::mail::resolve_read_role(Some(&verified)).map_err(|e| {
                        let mut mapped = map_mail_error(e);
                        if is_en && mapped.code == "ROLE_UNMAPPED" && verified.hc_term.is_some() {
                            mapped.message = "Unable to map caller herdr terminal to a project roster seat; mailbox read denied".to_string();
                        }
                        mapped
                    })?;
                    if req != own {
                        return Err(CoreRpcError::new(
                            "ROLE_UNMAPPED",
                            format!("越权：只能读取本人席位（{own}）的信箱，拒绝代读 {req}"),
                            3,
                        ));
                    }
                    own
                }
            } else if verified.is_verified_host_human() {
                return Err(CoreRpcError::invalid_params(if is_en {
                    "Host call to mail.inbox requires role"
                } else {
                    "宿主机调用 mail.inbox 必须传入 role"
                }));
            } else {
                codinghub_mail::mail::resolve_read_role(Some(&verified)).map_err(|e| {
                    let mut mapped = map_mail_error(e);
                    if is_en && mapped.code == "ROLE_UNMAPPED" && verified.hc_term.is_some() {
                        mapped.message = "Unable to map caller herdr terminal to a project roster seat; mailbox read denied".to_string();
                    }
                    mapped
                })?
            };
            let root_owned = root.clone();
            let role_owned = target_role.clone();
            let letters = tokio::task::spawn_blocking(move || {
                codinghub_mail::mail::list_queue(&root_owned, &role_owned)
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("mail.inbox blocking task failed: {e}")))?;
            let count = letters.len();
            Ok(json!({
                "ok": true,
                "projectRoot": root.display().to_string(),
                "role": target_role,
                "count": count,
                "letters": letters,
            }))
        }

        "mail.state" => {
            // Read-only portal mail state (C1459 §二.1): mirrors `MailStateHttpResult`
            // / `MailStatePane` from `handlePortalMailState` (`server.mjs:4195-4303`).
            let explicit_root = optional_string_param(params, "projectRoot")?
                .or(optional_string_param(params, "dir")?);
            let is_watch = optional_bool_param(params, "watch")?;
            let roots: Vec<PathBuf> = if let Some(ref raw) = explicit_root {
                let p = PathBuf::from(raw);
                if p.join("ledger").join("roster.md").is_file() {
                    vec![p]
                } else {
                    Vec::new()
                }
            } else {
                crate::registry::list_registered_project_dirs(&cfg.env)
                    .into_iter()
                    .filter(|p| p.join("ledger").join("roster.md").is_file())
                    .collect()
            };
            let live_terms = cfg.herdr.list_snapshot().await;
            // C1465 §3 / C1483 §3.1: only verified host human or leader may see stash draft text;
            // everyone else is forced into read-only (redacted) mode.
            let verified = verify_caller_strict(
                explicit_root.as_deref(),
                caller,
                peer_pid,
                &cfg.env,
                &live_terms,
            )?;
            let is_watch = is_watch
                || !(verified.is_verified_host_human() || verified.is_leader());
            let mut addr_by_name: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut live_addrs: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for t in &live_terms {
                if let Some(ref addr) = t.address {
                    live_addrs.insert(addr.clone());
                    if let Some(ref name) = t.name {
                        addr_by_name.insert(name.clone(), addr.clone());
                    }
                    addr_by_name.insert(addr.clone(), addr.clone());
                }
            }
            let panes = tokio::task::spawn_blocking(move || {
                build_mail_state_panes(&roots, &addr_by_name, &live_addrs, is_watch)
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("mail.state blocking task failed: {e}")))?;
            Ok(json!({ "ok": true, "panes": panes }))
        }

        "gate.list" => {
            let live = cfg.herdr.list_snapshot().await;
            rt.gate.update_aliases_from_terminals(&live);
            Ok(rt.gate.list_snapshot())
        }

        "gate.reportHumanInput" => {
            let live = cfg.herdr.list_snapshot().await;
            let verified = verify_caller_strict(None, caller, peer_pid, &cfg.env, &live)?;
            // C1483 §3.3: Only host human (web portal) may report human typing input.
            if verified.is_external || verified.is_subcli || !verified.is_verified_host_human() {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    "gate.reportHumanInput 仅允许宿主机（网页）调用",
                    2,
                ));
            }
            let pane_id = optional_string_param(params, "pane_id")?
                .or(optional_string_param(params, "paneId")?)
                .ok_or_else(|| CoreRpcError::invalid_params("gate.reportHumanInput 缺少 pane_id"))?;
            rt.gate.update_aliases_from_terminals(&live);
            let at = optional_i64_param(params, "at")?;
            let recorded_at = rt.gate.report_human_input(&pane_id, at);
            Ok(json!({
                "ok": true,
                "pane_id": rt.gate.canonical_id(&pane_id),
                "at": recorded_at,
            }))
        }

        "mail.systemNow" => {
            // High-priv write (C1459 §二.2 / C1470 §4): letter ID only (never body text).
            // Runs 3 prechecks before calling `deliver_system_now`:
            //  1) letter exists (else 404 NOT_FOUND `unknown_id`)
            //  2) hold/rotating & not rotate-passable (return `{ok:false,state:"hold",code:"hold"}`)
            //  3) same seat delivery lock active (return `{ok:false,state:"busy",code:"busy"}`)
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            // C1479 §1.3: systemNow is restricted to host human or leader.
            require_host_or_leader("mail.systemNow", &verified)?;
            for forbidden in ["body", "text", "signed", "freeText"] {
                if params.get(forbidden).is_some_and(|v| !v.is_null()) {
                    return Err(CoreRpcError::invalid_params(format!(
                        "mail.systemNow 只收信的编号，拒绝传入正文参数：{forbidden}"
                    )));
                }
            }
            let role = optional_string_param(params, "role")?.ok_or_else(|| {
                CoreRpcError::invalid_params("mail.systemNow 缺少必需参数 role")
            })?;
            let id = optional_string_param(params, "id")?.ok_or_else(|| {
                CoreRpcError::invalid_params("mail.systemNow 缺少必需参数 id")
            })?;
            if role.is_empty() || id.is_empty() {
                return Err(CoreRpcError::invalid_params(
                    "mail.systemNow 的 role 与 id 不能为空",
                ));
            }
            let await_ms = optional_i64_param(params, "awaitMs")?
                .map(|v| v.max(0) as u64)
                .unwrap_or(60_000);
            let engine = optional_string_param(params, "engine")?;
            let term = optional_string_param(params, "term")?;

            // Precheck 1: letter exists
            let letter = codinghub_mail::mail::read_mail(&root, &role, &id).ok_or_else(|| {
                CoreRpcError::not_found(format!("unknown_id: {id}"))
            })?;

            // Precheck 2: rotating or awaiting_rotate and letter is not passable -> hold
            let live_terms = cfg.herdr.list_snapshot().await;
            let member = parse_roster_file(&root, "M")
                .ok()
                .and_then(|r| r.members.into_iter().find(|m| m.role == role));
            let member_exists = member.is_some();
            let cur_native = member
                .as_ref()
                .and_then(|m| m.native_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "—");
            let term_labels: Map<String, Value> = member
                .as_ref()
                .and_then(|m| {
                    let tname = m.hc_term.as_deref()?.trim();
                    live_terms.iter().find(|t| {
                        t.address.as_deref() == Some(tname) || t.name.as_deref() == Some(tname)
                    })
                })
                .map(|t| t.labels.clone())
                .unwrap_or_default();
            let rotating_state =
                codinghub_mail::courier::rotating_state_safe(&root, &role, &term_labels);
            let lock_file_rotating = if rotating_state.is_none()
                && !term_labels.contains_key("codinghub.lifecycle")
            {
                let lock_path = root
                    .join("work")
                    .join("handoffs")
                    .join(&role)
                    .join(".rotate.lock");
                std::fs::read(&lock_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|lock| {
                        lock.get("blocked").and_then(Value::as_bool) != Some(true)
                            && matches!(
                                lock.get("phase").and_then(Value::as_str),
                                Some("preparing" | "switching" | "awaiting_new")
                            )
                    })
            } else {
                false
            };
            let is_rotating = rotating_state.as_deref() == Some("rotating") || lock_file_rotating;
            let awaiting_rotate = !is_rotating
                && codinghub_project::rotate_overlimit::is_seat_hold_active_for_rotate_with_env(
                    &root,
                    &role,
                    cur_native,
                    &cfg.env,
                    member_exists,
                );
            if (is_rotating || awaiting_rotate)
                && !codinghub_project::rotate_overlimit::is_rotate_passable_letter(&letter)
            {
                let reason = if is_rotating {
                    "rotating"
                } else {
                    "awaiting_rotate"
                };
                return Ok(json!({
                    "ok": false,
                    "id": id,
                    "state": "hold",
                    "code": "hold",
                    "holdReason": reason,
                }));
            }

            // Precheck 3: same seat currently delivering -> busy
            if codinghub_mail::steps::lock::has_fresh_deliver_lock(&root, &role, now_ms()) {
                return Ok(json!({
                    "ok": false,
                    "id": id,
                    "state": "busy",
                    "code": "busy",
                }));
            }

            // C1483 §4.2: Acquire the shared canonical per-project delivery mutex
            // with a 10s ceiling so portal sends return `busy` instead of hanging.
            let plock = lock_for_project(&rt.delivery_project_locks, &root);
            let Ok(_proj_guard) = tokio::time::timeout(Duration::from_secs(10), plock.lock()).await else {
                return Ok(json!({
                    "ok": false,
                    "id": id,
                    "state": "busy",
                    "code": "busy",
                }));
            };
            let ctx = build_core_courier_ctx(
                root,
                &cfg.env,
                Arc::clone(&rt.gate),
                Arc::clone(&rt.seat_mirror),
                Arc::clone(&rt.breaker),
            );
            let fresh_pre_captured_id = letter
                .get("freshPreCapturedId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "?" && *s != "—")
                .map(str::to_string);
            let opts = codinghub_mail::courier::DeliverSystemNowOpts {
                await_ms,
                from: "watchdog".to_string(),
                msg_type: None,
                engine,
                term,
                enqueued_id: Some(id.clone()),
                session_scoped: false,
                bound_native_id: None,
                urgent: false,
                fresh_pre_captured_id,
            };
            let res = tokio::task::spawn_blocking(move || {
                codinghub_mail::flow::deliver_system_now(&ctx, &role, "", &opts)
            })
            .await
            .map_err(|e| {
                CoreRpcError::internal(format!("mail.systemNow blocking task failed: {e}"))
            })?;
            if res.code.as_deref() == Some("unknown_id") {
                return Err(CoreRpcError::not_found(format!("unknown_id: {id}")));
            }
            serde_json::to_value(res)
                .map_err(|e| CoreRpcError::internal(format!("serialize mail.systemNow: {e}")))
        }

        "mail.admin.manualSend" => {
            let pane_id = optional_string_param(params, "pane_id")?
                .or(optional_string_param(params, "paneId")?)
                .ok_or_else(|| {
                    CoreRpcError::invalid_params("mail.admin.manualSend 缺少 pane_id")
                })?;
            let role_opt = optional_string_param(params, "role")?;
            let explicit_root = optional_string_param(params, "projectRoot")?
                .or(optional_string_param(params, "dir")?);
            let live_terms = cfg.herdr.list_snapshot().await;
            rt.gate.update_aliases_from_terminals(&live_terms);
            // 080 B2 / server.mjs::findProjectByPane contract: when projectRoot is omitted
            // (portal manual-send), pane_id MUST be an exact live terminal `address` — never
            // resolve a roster/terminal `name` (such as "verifier") to an address.
            let is_exact_live_addr = live_terms
                .iter()
                .any(|t| t.state.as_deref() == Some("live") && t.address.as_deref() == Some(pane_id.as_str()));
            if explicit_root.is_none() && !is_exact_live_addr {
                return Ok(json!({ "ok": false, "error": "no_route" }));
            }
            let canon_pane = rt.gate.canonical_id(&pane_id);
            // C1471 #4: resolve owning registered project by pane_id when projectRoot is omitted.
            let target_root: Option<PathBuf> = if let Some(raw) = explicit_root {
                let p = PathBuf::from(raw);
                p.join("ledger").join("roster.md").is_file().then_some(p)
            } else {
                crate::registry::list_registered_project_dirs(&cfg.env)
                    .into_iter()
                    .find(|dir| {
                    parse_roster_file(dir, "M").ok().is_some_and(|roster| {
                        roster.members.iter().any(|m| {
                            m.hc_term.as_deref().is_some_and(|t| {
                                let t_trim = t.trim();
                                t_trim == pane_id || rt.gate.canonical_id(t_trim) == canon_pane
                            })
                        })
                    })
                })
            };
            let Some(root) = target_root else {
                return Ok(json!({ "ok": false, "error": "no_route" }));
            };
            let verified = verify_caller_strict(
                Some(&root.to_string_lossy()),
                caller,
                peer_pid,
                &cfg.env,
                &live_terms,
            )?;
            // C1479 §1.3: manualSend is restricted to host human or leader.
            require_host_or_leader("mail.admin.manualSend", &verified)?;
            // C1483 §4.2: Acquire the shared canonical per-project delivery mutex
            // with a 10s ceiling so portal sends return `busy` instead of hanging.
            let plock = lock_for_project(&rt.delivery_project_locks, &root);
            let Ok(_proj_guard) = tokio::time::timeout(Duration::from_secs(10), plock.lock()).await else {
                return Ok(json!({
                    "ok": false,
                    "state": "busy",
                    "code": "busy",
                    "error": "busy",
                }));
            };
            let ctx = build_core_courier_ctx(
                root,
                &cfg.env,
                Arc::clone(&rt.gate),
                Arc::clone(&rt.seat_mirror),
                Arc::clone(&rt.breaker),
            );
            let res = tokio::task::spawn_blocking(move || {
                codinghub_mail::flow::manual_send(&ctx, &pane_id, role_opt.as_deref())
            })
            .await
            .map_err(|e| {
                CoreRpcError::internal(format!("mail.admin.manualSend blocking task failed: {e}"))
            })?;
            rt.delivery_kick.notify_one();
            serde_json::to_value(res)
                .map_err(|e| CoreRpcError::internal(format!("serialize mail.admin.manualSend: {e}")))
        }

        "mail.admin.copied" => {
            let stash_id = optional_string_param(params, "stash_id")?
                .or(optional_string_param(params, "stashId")?)
                .ok_or_else(|| {
                    CoreRpcError::invalid_params("mail.admin.copied 缺少 stash_id")
                })?;
            let explicit_root = optional_string_param(params, "projectRoot")?
                .or(optional_string_param(params, "dir")?);
            let live_terms = cfg.herdr.list_snapshot().await;
            let verified = verify_caller_strict(
                explicit_root.as_deref(),
                caller,
                peer_pid,
                &cfg.env,
                &live_terms,
            )?;
            // C1479 §1.3 / C1483 §3.4: Marking stash copied starts the 10-minute
            // deletion clock; strictly restrict to host human or leader, and a seat
            // may only mark stashes belonging to its own project.
            require_host_or_leader("mail.admin.copied", &verified)?;
            let roots: Vec<PathBuf> = if !verified.is_verified_host_human() {
                vec![verified
                    .require_project_root()
                    .map_err(map_mail_error)?
                    .to_path_buf()]
            } else if let Some(raw) = explicit_root {
                vec![PathBuf::from(raw)]
            } else {
                crate::registry::list_registered_project_dirs(&cfg.env)
                    .into_iter()
                    .filter(|p| p.join("ledger").join("roster.md").is_file())
                    .collect()
            };
            let sid = stash_id.clone();
            let found = tokio::task::spawn_blocking(move || {
                for r in roots {
                    for role in codinghub_mail::steps::stash::list_mail_roles_fs(&r) {
                        if codinghub_mail::steps::stash::read_stash(&r, &role, &sid).is_some() {
                            let mut patch = Map::new();
                            patch.insert("copiedAt".to_string(), json!(now_ms()));
                            let ok = codinghub_mail::steps::stash::update_stash_meta(
                                &r, &role, &sid, &patch,
                            );
                            return Ok::<Option<String>, CoreRpcError>(if ok {
                                Some(role)
                            } else {
                                return Err(CoreRpcError::internal("meta_write_failed"));
                            });
                        }
                    }
                }
                Ok(None)
            })
            .await
            .map_err(|e| {
                CoreRpcError::internal(format!("mail.admin.copied blocking task failed: {e}"))
            })??;
            match found {
                Some(role) => Ok(json!({ "ok": true, "stashId": stash_id, "role": role })),
                None => Ok(json!({ "ok": false, "stashId": stash_id, "error": "stash_not_found" })),
            }
        }

        "mail.admin.list" => {
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            let root_owned = root.clone();
            let verified_owned = verified.clone();
            let (admin, rows) = tokio::task::spawn_blocking(move || {
                let admin = codinghub_mail::mail_admin::resolve_admin_caller(
                    &root_owned,
                    Some(&verified_owned),
                )?;
                let rows = codinghub_mail::mail_admin::list_undelivered(
                    &root_owned,
                    Some(&verified_owned),
                    None,
                )?;
                Ok::<
                    (
                        codinghub_mail::mail_admin::AdminCaller,
                        Vec<codinghub_mail::mail_admin::UndeliveredMailRow>,
                    ),
                    codinghub_rpc_types::CoreRpcError,
                >((admin, rows))
            })
            .await
            .map_err(|e| {
                CoreRpcError::internal(format!("mail.admin.list blocking task failed: {e}"))
            })?
            .map_err(map_mail_error)?;
            let letters = serde_json::to_value(&rows)
                .map_err(|e| CoreRpcError::internal(format!("serialize mail.admin.list: {e}")))?;
            Ok(json!({
                "ok": true,
                "caller": admin.role,
                "mode": admin.mode,
                "count": rows.len(),
                "letters": letters,
            }))
        }

        "mail.admin.recall" | "mail.admin.retry" | "mail.admin.requeue" => {
            let action = method.rsplit('.').next().unwrap_or(method).to_string();
            if action == "recall" {
                // C1517 / D-C1516-1: portal recall sends only `id` or only
                // `stash_id` (projectRoot usually omitted). Resolve the owning
                // project/role/mailId first (stash-bound mailId wins; a letter
                // id present in multiple registered projects is `ambiguous_id`,
                // never the first hit), then run the original recall flow and,
                // on success, recheck-and-clear the manual-clear gate phase.
                let id_opt = optional_string_param(params, "id")?
                    .or(optional_string_param(params, "mailId")?);
                let stash_opt = optional_string_param(params, "stash_id")?
                    .or(optional_string_param(params, "stashId")?);
                let explicit_root = optional_string_param(params, "projectRoot")?
                    .or(optional_string_param(params, "dir")?)
                    .or(optional_string_param(params, "root")?);
                let role_param = optional_string_param(params, "role")?;
                if id_opt.is_some() == stash_opt.is_some() {
                    return Ok(recall_business_error(
                        "invalid_target",
                        id_opt.as_deref(),
                        role_param.as_deref(),
                        stash_opt.as_deref(),
                    ));
                }
                let candidate_dirs: Vec<PathBuf> = if explicit_root.is_none() {
                    recall_candidate_dirs(cfg)
                } else {
                    Vec::new()
                };
                let (root, resolved_role, mail_id) = match resolve_recall_target(
                    explicit_root.as_deref(),
                    &candidate_dirs,
                    id_opt.as_deref(),
                    stash_opt.as_deref(),
                    role_param,
                ) {
                    Ok(target) => target,
                    Err(business) => return Ok(business),
                };
                let live = cfg.herdr.list_snapshot().await;
                rt.gate.update_aliases_from_terminals(&live);
                let verified = verify_caller_strict(
                    Some(&root.to_string_lossy()),
                    caller,
                    peer_pid,
                    &cfg.env,
                    &live,
                )?;
                let role_final = match resolved_role {
                    Some(role) => role,
                    None => match codinghub_mail::mail_admin::find_letter_role(&root, &mail_id) {
                        Ok(role) => role,
                        Err(e) if e.code == codinghub_rpc_types::error::codes::NOT_FOUND => {
                            return Ok(recall_business_error(
                                "not_found",
                                Some(mail_id.as_str()),
                                None,
                                None,
                            ));
                        }
                        Err(e)
                            if e.code
                                == codinghub_rpc_types::error::codes::INVALID_PARAMS
                                && e.message.starts_with("ambiguous_id") =>
                        {
                            return Ok(recall_business_error(
                                "ambiguous_id",
                                Some(mail_id.as_str()),
                                None,
                                None,
                            ));
                        }
                        Err(e) => return Err(map_mail_error(e)),
                    },
                };
                // Legacy order: collect gate candidates before the recall, then
                // recheck-and-clear only after a successful recall.
                let candidates = recall_gate_candidates(&root, &role_final, &live);
                let mut params_owned = params.clone();
                if let Some(obj) = params_owned.as_object_mut() {
                    obj.insert("id".to_string(), json!(mail_id));
                    obj.insert("role".to_string(), json!(role_final));
                }
                let res = mail_admin_action(&root, &verified, &params_owned, &action).await?;
                if res.get("ok").and_then(Value::as_bool) == Some(true) {
                    let _ =
                        clear_manual_clear_gate_after_recall(&rt.gate, &root, &role_final, &candidates);
                }
                return Ok(res);
            }
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            let res = mail_admin_action(&root, &verified, params, &action).await?;
            if action == "retry" || action == "requeue" {
                rt.delivery_kick.notify_one();
            }
            Ok(res)
        }

        "mail.admin.dead" => {
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            let id = optional_string_param(params, "id")?
                .or(optional_string_param(params, "mailId")?)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| CoreRpcError::invalid_params("mail.admin.dead 需要非空 id"))?;
            let role_param = optional_string_param(params, "role")?;
            let reason = optional_string_param(params, "reason")?
                .unwrap_or_else(|| "manual_dead".to_string());
            let root_owned = root.clone();
            let verified_owned = verified.clone();
            let id_owned = id.clone();
            let reason_owned = reason.clone();
            let out = tokio::task::spawn_blocking(move || -> Result<Value, CoreRpcError> {
                codinghub_mail::mail_admin::resolve_admin_caller(
                    &root_owned,
                    Some(&verified_owned),
                )
                .map_err(map_mail_error)?;
                let role = match role_param {
                    Some(r) => r,
                    None => codinghub_mail::mail_admin::find_letter_role(&root_owned, &id_owned)
                        .map_err(map_mail_error)?,
                };
                let Some(record) =
                    codinghub_mail::mail::read_mail(&root_owned, &role, &id_owned)
                else {
                    return Ok(json!({ "ok": false, "error": "not_found", "role": role, "id": id_owned }));
                };
                let state = record.get("state").and_then(Value::as_str).unwrap_or("");
                if state == "delivered" {
                    return Ok(json!({ "ok": false, "error": "already_read", "state": "delivered", "role": role, "id": id_owned }));
                }
                if state == "dead" {
                    return Ok(json!({
                        "ok": true,
                        "idempotent": true,
                        "state": "dead",
                        "deadReason": record.get("deadReason").cloned().unwrap_or(Value::Null),
                        "role": role,
                        "id": id_owned,
                    }));
                }
                let mut patch = Map::new();
                patch.insert("state".into(), Value::from("dead"));
                patch.insert("deadReason".into(), Value::from(reason_owned.clone()));
                patch.insert("holdReason".into(), Value::Null);
                patch.insert("escalatedAt".into(), Value::Null);
                let Some(merged) = codinghub_mail::mail::transition_mail(
                    &root_owned,
                    &role,
                    &id_owned,
                    patch,
                    Some("dead"),
                )
                .map_err(map_mail_error)?
                else {
                    return Ok(json!({ "ok": false, "error": "transition_refused", "role": role, "id": id_owned }));
                };
                let stashes_deleted = codinghub_mail::mail::delete_stashes_for_mail(
                    &root_owned,
                    &role,
                    &id_owned,
                )
                .map_err(map_mail_error)?;
                let from = record.get("from").and_then(Value::as_str).unwrap_or("");
                let _ = codinghub_mail::mail::append_mail_log(
                    &root_owned,
                    &role,
                    "dead",
                    codinghub_mail::mail::LogFields {
                        from,
                        to: &role,
                        id: &id_owned,
                        reason: &reason_owned,
                        extra: "",
                        now: None,
                    },
                    None,
                );
                let _ = codinghub_mail::mail::kick_mail(&root_owned, &role);
                Ok(json!({
                    "ok": true,
                    "state": "dead",
                    "deadReason": reason_owned,
                    "stashesDeleted": stashes_deleted,
                    "role": role,
                    "id": id_owned,
                    "record": merged,
                }))
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("mail.admin.dead task failed: {e}")))??;
            Ok(out)
        }

        "mail.admin.clearStash" => {
            let (verified, root) = verified_mail_caller(params, caller, peer_pid, cfg).await?;
            let stash_id = optional_string_param(params, "stashId")?
                .or(optional_string_param(params, "stash_id")?)
                .or(optional_string_param(params, "id")?)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    CoreRpcError::invalid_params("mail.admin.clearStash 需要非空 stashId")
                })?;
            let role_param = optional_string_param(params, "role")?;
            let root_owned = root.clone();
            let verified_owned = verified.clone();
            let out = tokio::task::spawn_blocking(move || -> Result<Value, CoreRpcError> {
                codinghub_mail::mail_admin::resolve_admin_caller(
                    &root_owned,
                    Some(&verified_owned),
                )
                .map_err(map_mail_error)?;
                let roles = match role_param {
                    Some(r) => vec![r],
                    None => codinghub_mail::steps::stash::list_mail_roles_fs(&root_owned),
                };
                for role in roles {
                    if codinghub_mail::steps::stash::read_stash(&root_owned, &role, &stash_id)
                        .is_some()
                    {
                        codinghub_mail::steps::stash::delete_stash_files(
                            &root_owned,
                            &role,
                            &stash_id,
                        );
                        return Ok(json!({
                            "ok": true,
                            "deleted": true,
                            "role": role,
                            "stashId": stash_id,
                        }));
                    }
                }
                Err(CoreRpcError::not_found(format!(
                    "stash_not_found: {stash_id}"
                )))
            })
            .await
            .map_err(|e| {
                CoreRpcError::internal(format!("mail.admin.clearStash task failed: {e}"))
            })??;
            Ok(out)
        }

        "ops.exec" => {
            let explicit = optional_string_param(params, "projectRoot")?;
            let live = cfg.herdr.list_snapshot().await;
            let verified = verify_caller_strict(
                explicit.as_deref(),
                caller,
                peer_pid,
                &cfg.env,
                &live,
            )?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            if verified.is_subcli {
                return Err(CoreRpcError::new(
                    "SUBCLI_FORBIDDEN",
                    "subcli 任务内禁止调用 ops.exec",
                    2,
                ));
            }
            if verified.is_external {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    "外部调用方禁止调用 ops.exec",
                    2,
                ));
            }
            try_dispatch_ops_native(params, &verified, cfg, rt, cancel).await
        }

        "seat.state.list" => {
            if !seat_enabled {
                return Err(CoreRpcError::new(
                    "METHOD_DISABLED",
                    "seat.state.list 已被 CODINGHUB_CORE_SEAT_STATE=0 禁用",
                    3,
                ));
            }
            let filter = optional_string_param(params, "projectRoot")?;
            let fresh = optional_bool_param(params, "fresh")?;
            if fresh {
                let _ = cfg.seat_state.tick_once().await;
            }
            Ok(cfg.seat_state.list_states(filter.as_deref()).await)
        }

        "seat.state.get" => {
            if !seat_enabled {
                return Err(CoreRpcError::new(
                    "METHOD_DISABLED",
                    "seat.state.get 已被 CODINGHUB_CORE_SEAT_STATE=0 禁用",
                    3,
                ));
            }
            let project_root = optional_string_param(params, "projectRoot")?;
            let seat = optional_string_param(params, "seat")?;
            let terminal = if params.get("terminal").is_some() {
                optional_string_param(params, "terminal")?
            } else {
                optional_string_param(params, "address")?
            };
            let fresh = optional_bool_param(params, "fresh")?;
            if terminal.is_none() && seat.is_none() {
                return Err(CoreRpcError::invalid_params(
                    "seat.state.get 至少需要提供 seat 或 terminal",
                ));
            }
            if fresh {
                let _ = cfg.seat_state.tick_once().await;
            }
            match cfg
                .seat_state
                .get_state(terminal.as_deref(), seat.as_deref(), project_root.as_deref())
                .await
            {
                Some(rec) => Ok(json!({ "seat": rec, "record": rec })),
                None => Err(CoreRpcError::not_found("未找到匹配的席位状态")),
            }
        }

        "decision.dismiss" => {
            let explicit = optional_string_param(params, "projectRoot")?
                .or(optional_string_param(params, "dir")?);
            let explicit_str = explicit
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreRpcError::invalid_params("decision.dismiss 缺少 projectRoot"))?;
            let seat = optional_string_param(params, "seat")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CoreRpcError::invalid_params("decision.dismiss 缺少 seat"))?;
            if seat.contains('/') || seat.contains('\\') || seat.contains("..") {
                return Err(CoreRpcError::invalid_params("decision.dismiss 非法 seat"));
            }
            let live = cfg.herdr.list_snapshot().await;
            let verified =
                verify_caller_strict(Some(explicit_str), caller, peer_pid, &cfg.env, &live)?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            if verified.is_subcli {
                return Err(CoreRpcError::new(
                    "SUBCLI_FORBIDDEN",
                    "subcli 任务内禁止调用 decision.dismiss",
                    2,
                ));
            }
            if verified.is_external {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    "外部非席位调用方禁止调用 decision.dismiss",
                    2,
                ));
            }
            let root = verified
                .require_project_root()
                .map_err(|e| CoreRpcError::invalid_params(format!("decision.dismiss 无效项目根: {e}")))?;
            let roster = parse_roster_file(root, "M").map_err(|e| {
                CoreRpcError::invalid_params(format!("decision.dismiss 无法读取项目花名册: {e}"))
            })?;
            let target_member = roster
                .members
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(&seat))
                .or_else(|| {
                    crate::seat_state::decision_d133::is_decision_eligible_position(Some(&seat))
                        .then(|| {
                            roster
                                .members
                                .iter()
                                .find(|m| m.position.eq_ignore_ascii_case(&seat))
                        })
                        .flatten()
                })
                .ok_or_else(|| {
                    CoreRpcError::new(
                        "ROLE_FORBIDDEN",
                        format!("decision.dismiss 席位 {seat} 不在项目花名册中"),
                        2,
                    )
                })?;
            if !crate::seat_state::decision_d133::is_decision_eligible_position(Some(
                &target_member.position,
            )) {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    format!(
                        "decision.dismiss 仅允许对 leader/architect 消标（{} 为 {}）",
                        target_member.name, target_member.position
                    ),
                    2,
                ));
            }
            let is_self = verified
                .seat
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&target_member.name));
            if !verified.is_host_human && !is_self {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    format!(
                        "仅 human 或 {} 本人可消标（当前调用方: {:?}）",
                        target_member.name, verified.seat
                    ),
                    2,
                ));
            }
            let dismissed = cfg
                .seat_state
                .dismiss_decision(&root.to_string_lossy(), &target_member.name)
                .await;
            Ok(json!({ "ok": true, "seat": target_member.name, "dismissed": dismissed }))
        }

        m if SUBCLI_RPC_METHODS.contains(&m) => {
            let explicit = params
                .get("projectRoot")
                .or_else(|| params.get("dir"))
                .or_else(|| params.get("root"))
                .and_then(|v| v.as_str());
            let live = cfg.herdr.list_snapshot().await;
            let verified =
                verify_caller_strict(explicit, caller, peer_pid, &cfg.env, &live)?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            // C1483 §3.2: Reject external callers on subcli.* write methods.
            if verified.is_external && HIGH_PRIV_WRITE_METHODS.contains(&m) {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    format!("外部非席位调用方禁止调用写方法 {m}"),
                    2,
                ));
            }
            if matches!(m, "subcli.spawn" | "subcli.run") {
                let idem_key = optional_string_param(params, "idempotencyKey")?;
                let root_for_idem = explicit
                    .map(PathBuf::from)
                    .or_else(|| verified.project_root.clone());
                let (mut val, replayed) = dispatch_subcli_task_idempotent(
                    m,
                    params,
                    idem_key.as_deref(),
                    root_for_idem.as_deref(),
                    &verified,
                    rt,
                    cancel,
                )
                .await?;
                if idem_key.is_some()
                    && let Some(obj) = val.as_object_mut()
                {
                    obj.insert("replayed".to_string(), Value::Bool(replayed));
                }
                return Ok(val);
            }
            let method_owned = m.to_string();
            let params_owned = params.clone();
            let subcli = Arc::clone(&rt.subcli);
            let res = tokio::task::spawn_blocking(move || {
                subcli.dispatch(Some(&verified), &method_owned, params_owned)
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("subcli 任务异常终止 ({m}): {e}")))?
            .map_err(map_subcli_err)?;
            if matches!(
                m,
                "subcli.cancel" | "subcli.merge" | "subcli.discard" | "subcli.rollback" | "subcli.reap"
            ) {
                rt.delivery_kick.notify_one();
            }
            Ok(res)
        }

        m if is_lifecycle_method(m) => {
            if params_try_spoof_watchdog_internal(params) {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    "外部请求禁止携带 watchdog-internal 内部标记",
                    2,
                ));
            }
            let explicit = params
                .get("projectRoot")
                .or_else(|| params.get("dir"))
                .or_else(|| params.get("root"))
                .and_then(|v| v.as_str());
            let live = cfg.herdr.list_snapshot().await;
            let verified =
                verify_caller_strict(explicit, caller, peer_pid, &cfg.env, &live)?;
            ensure_herdr_available_for_caller(cfg, &live, &verified)?;
            if verified.is_subcli {
                return Err(CoreRpcError::new(
                    "SUBCLI_FORBIDDEN",
                    format!(
                        "subcli 任务内禁止调用 {m}（{}）",
                        verified.subcli_job.as_deref().unwrap_or("unknown")
                    ),
                    2,
                ));
            }
            if verified.is_external && (HIGH_PRIV_WRITE_METHODS.contains(&m) || m == "limits.set") {
                return Err(CoreRpcError::new(
                    "ROLE_FORBIDDEN",
                    format!("外部非席位调用方禁止调用写方法 {m}"),
                    2,
                ));
            }
            let method_owned = m.to_string();
            let params_owned = params.clone();
            let lc = Arc::clone(&rt.lifecycle);
            let res = tokio::task::spawn_blocking(move || {
                lc.dispatch_json(&method_owned, Some(&verified), params_owned)
            })
            .await
            .map_err(|e| CoreRpcError::internal(format!("lifecycle 任务异常终止 ({m}): {e}")))?
            .map_err(|e| {
                let mut err = CoreRpcError::new(e.code, e.message, e.exit_code);
                if let Some(d) = e.details {
                    err = err.with_details(d);
                }
                err
            })?;
            if m == "schedule.runNow" {
                rt.delivery_kick.notify_one();
            }
            Ok(res)
        }

        other => Err(CoreRpcError::new(
            "UNKNOWN_METHOD",
            format!("未知方法：{other}"),
            2,
        )),
    }
}

fn find_roster_member_for_terminal<'a>(
    members: &'a [RosterMember],
    term: &NormalizedTerminal,
    seat_label: Option<&str>,
) -> Option<&'a RosterMember> {
    // C1486 §1: Reuse the single shared normalization helpers from `herdr_adapter`.
    let names = terminal_names(term);
    if let Some(m) = find_member_by_names(members, &names) {
        return Some(m);
    }
    if let Some(sl) = seat_label {
        return members
            .iter()
            .find(|m| !m.role.eq_ignore_ascii_case("human") && m.name.trim() == sl);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn enrich_terminal_view(
    term: &NormalizedTerminal,
    project_root: Option<&Path>,
    roster_members: &[RosterMember],
    proc_root: &Path,
    catalog: &std::collections::BTreeMap<String, EngineCapability>,
    seat_map: Option<&HashMap<String, crate::seat_state::SeatStateRecord>>,
    probe_cache: &mut HashMap<String, crate::herdr_adapter::WatchAndSubcliProbe>,
    include_core_seat_state: bool,
    include_foreground: bool,
) -> Value {
    let seat_label = term
        .labels
        .get("codinghub.seat")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let member = find_roster_member_for_terminal(roster_members, term, seat_label);
    let member_name = member
        .map(|m| m.name.trim())
        .filter(|s| !s.is_empty())
        .or(seat_label);

    let probe = match (project_root, member_name) {
        (Some(root), Some(name)) => probe_cache
            .entry(name.to_string())
            .or_insert_with(|| probe_project_watch_and_subcli(root, name, proc_root))
            .clone(),
        _ => Default::default(),
    };

    let status_app = term
        .status
        .as_ref()
        .and_then(|s| s.get("app"))
        .and_then(|v| v.as_str());
    let label_engine = term.labels.get("codinghub.engine").and_then(|v| v.as_str());
    let member_engine = member.and_then(|m| m.engine.as_deref());

    let seat_rec = match (seat_map, term.address.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
        (Some(map), Some(addr)) => map.get(addr).or_else(|| {
            map.values().find(|r| {
                r.terminal.as_deref() == Some(addr) || r.terminal_name.as_deref() == Some(addr)
            })
        }),
        _ => None,
    };
    let rec_engine = seat_rec.and_then(|r| r.engine.as_deref());

    let watch_idle_correction = [status_app, label_engine, member_engine, rec_engine]
        .into_iter()
        .flatten()
        .any(|hint| engine_uses_watch_idle_correction(hint, catalog));

    let mut effective_state = compute_effective_state(
        term,
        probe.watch_armed,
        probe.watch_idle,
        probe.running_subclis,
        watch_idle_correction,
    )
    .to_string();

    let mut watch_armed = probe.watch_armed;
    if let Some(rec) = seat_rec {
        if rec.state != "unknown" {
            effective_state = rec.state.clone();
        }
        watch_armed = rec.watch_armed;
    }

    // Legacy 11-field whitelist (`core/l3/methods.mjs:333-363`) + locked `watchArmed`.
    // `coreSeatState` is attached ONLY when `includeCoreSeatState == true` AND seat state is enabled.
    // `agent` / `title` / `foreground` are attached ONLY when `includeForeground == true`.
    let mut obj = Map::new();
    obj.insert("address".to_string(), json!(term.address));
    obj.insert("name".to_string(), json!(term.name));
    obj.insert("state".to_string(), json!(term.state));
    obj.insert("pid".to_string(), json!(term.pid));
    obj.insert("fgPid".to_string(), json!(term.fg_pid));
    obj.insert("cwd".to_string(), json!(term.cwd));
    obj.insert("status".to_string(), json!(term.status));
    obj.insert("statusMs".to_string(), json!(term.status_ms));
    obj.insert("turn".to_string(), json!(term.turn));
    obj.insert("labels".to_string(), json!(term.labels));
    obj.insert("effectiveState".to_string(), Value::String(effective_state));
    obj.insert("watchArmed".to_string(), Value::Bool(watch_armed));
    if include_core_seat_state && seat_map.is_some() {
        obj.insert(
            "coreSeatState".to_string(),
            seat_rec
                .and_then(|rec| serde_json::to_value(rec).ok())
                .unwrap_or(Value::Null),
        );
    }
    if include_foreground {
        let agent = term.raw.get("agent").cloned().unwrap_or(Value::Null);
        let fg_name = term
            .raw
            .get("foreground")
            .and_then(|v| v.as_object())
            .and_then(|f| f.get("name"))
            .cloned()
            .unwrap_or(Value::Null);
        obj.insert("agent".to_string(), agent);
        obj.insert("title".to_string(), json!(term.title));
        obj.insert(
            "foreground".to_string(),
            json!({
                "name": fg_name,
                "argv": term.fg_argv,
                "pid": term.fg_pid,
            }),
        );
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn core_health_and_live_socket_conflict_protection() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("core.sock");
        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![json!({
                "address": "t1",
                "name": "leader",
                "state": "live",
                "status": { "state": "idle", "app": "claude" }
            })])
            .await;
        let seat_state = SeatStateManager::new(Arc::clone(&herdr));
        seat_state.spawn_background();

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_CORE_SOCK".to_string(),
            sock.to_string_lossy().into_owned(),
        );

        let server = CoreRpcServer::bind(CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: dir.path().to_path_buf(),
            env: env.clone(),
            herdr: Arc::clone(&herdr),
            seat_state: Arc::clone(&seat_state),
            stream_heartbeat_ms: 5_000,
        })
        .await
        .unwrap();

        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // Second bind on the same live socket MUST fail with CORE_UNAVAILABLE (exitCode 3).
        let conflict = CoreRpcServer::bind(CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: dir.path().to_path_buf(),
            env: env.clone(),
            herdr: Arc::clone(&herdr),
            seat_state: Arc::clone(&seat_state),
            stream_heartbeat_ms: 5_000,
        })
        .await;
        let err = conflict.err().expect("second bind must fail");
        assert_eq!(err.code, "CORE_UNAVAILABLE");
        assert_eq!(err.exit_code, 3);

        // Call core.health, hc.list, unknown method, seat.state.get missing params, project.resolve missing
        let mut client = UnixStream::connect(&sock).await.unwrap();
        client
            .write_all(b"{\"v\":1,\"id\":1,\"method\":\"core.health\",\"params\":{}}\n")
            .await
            .unwrap();
        client
            .write_all(b"{\"v\":1,\"id\":2,\"method\":\"hc.list\",\"params\":{}}\n")
            .await
            .unwrap();
        client
            .write_all(b"{\"v\":1,\"id\":3,\"method\":\"no.such.method\",\"params\":{}}\n")
            .await
            .unwrap();
        client
            .write_all(b"{\"v\":1,\"id\":4,\"method\":\"seat.state.get\",\"params\":{}}\n")
            .await
            .unwrap();
        client
            .write_all(b"{\"v\":1,\"id\":5,\"method\":\"project.resolve\",\"params\":{}}\n")
            .await
            .unwrap();
        let _ = client.shutdown().await;

        let mut buf = String::new();
        client.read_to_string(&mut buf).await.unwrap();
        let lines: Vec<Value> = buf
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["ok"], Value::Bool(true));
        assert_eq!(lines[0]["result"]["methods"].as_array().unwrap().len(), 69);
        let herdr_obj = lines[0]["result"]["herdr"].as_object().unwrap();
        assert_eq!(herdr_obj.len(), 5, "core.health.herdr must have exact 5 keys");
        assert!(herdr_obj.contains_key("connected"));
        assert!(herdr_obj.contains_key("lastEventMs"));
        assert!(herdr_obj.contains_key("reconnects"));
        assert!(herdr_obj.contains_key("seq"));
        assert!(herdr_obj.contains_key("terminalCount"));

        assert_eq!(lines[1]["ok"], Value::Bool(true));
        assert_eq!(lines[1]["result"]["fromCache"], Value::Bool(true));
        assert!(lines[1]["result"].get("seq").is_some());
        let t0 = &lines[1]["result"]["terminals"][0];
        assert_eq!(t0["effectiveState"], Value::String("idle".to_string()));
        assert_eq!(t0["watchArmed"], Value::Bool(false));

        // Unknown method -> UNKNOWN_METHOD (exitCode 2)
        assert_eq!(lines[2]["ok"], Value::Bool(false));
        assert_eq!(lines[2]["error"]["code"], json!("UNKNOWN_METHOD"));
        assert_eq!(lines[2]["error"]["exitCode"], json!(2));

        // seat.state.get with neither terminal nor seat -> INVALID_PARAMS (exitCode 2)
        assert_eq!(lines[3]["ok"], Value::Bool(false));
        assert_eq!(lines[3]["error"]["code"], json!("INVALID_PARAMS"));
        assert_eq!(lines[3]["error"]["exitCode"], json!(2));

        // project.resolve with no matching project -> PROJECT_NOT_FOUND (exitCode 3)
        assert_eq!(lines[4]["ok"], Value::Bool(false));
        assert_eq!(lines[4]["error"]["code"], json!("PROJECT_NOT_FOUND"));
        assert_eq!(lines[4]["error"]["exitCode"], json!(3));

        // seat.events.subscribe returns flattened initial snapshot
        let mut sub_client = UnixStream::connect(&sock).await.unwrap();
        sub_client
            .write_all(b"{\"v\":1,\"id\":6,\"method\":\"seat.events.subscribe\",\"params\":{}}\n")
            .await
            .unwrap();
        let mut sub_reader = BufReader::new(sub_client);
        let mut first_line = String::new();
        sub_reader.read_line(&mut first_line).await.unwrap();
        let sub_resp: Value = serde_json::from_str(first_line.trim()).unwrap();
        assert_eq!(sub_resp["ok"], Value::Bool(true));
        assert!(sub_resp["result"].get("subscribed").is_none(), "must be flattened");
        assert!(sub_resp["result"].get("seats").is_some());
        assert!(sub_resp["result"].get("seq").is_some());
        drop(sub_reader);

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
        assert!(!sock.exists(), "socket should be cleanly unlinked on shutdown");
    }

    #[tokio::test]
    async fn subscribers_release_all_64_slots_immediately_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("core-sub64.sock");
        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr.set_snapshot_for_test(vec![]).await;
        let seat_state = SeatStateManager::new(Arc::clone(&herdr));
        seat_state.spawn_background();

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: dir.path().to_path_buf(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        let mut clients = Vec::with_capacity(MAX_STREAM_SUBSCRIBERS);
        for i in 0..MAX_STREAM_SUBSCRIBERS {
            let mut c = UnixStream::connect(&sock).await.unwrap();
            let req = format!(
                "{{\"v\":1,\"id\":{i},\"method\":\"seat.events.subscribe\",\"params\":{{}}}}\n"
            );
            c.write_all(req.as_bytes()).await.unwrap();
            let mut reader = BufReader::new(c);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(v["ok"], Value::Bool(true), "slot {i} must succeed");
            clients.push(reader);
        }

        // 65th subscriber must fail with TOO_MANY_SUBSCRIBERS
        let mut c65 = UnixStream::connect(&sock).await.unwrap();
        c65.write_all(b"{\"v\":1,\"id\":65,\"method\":\"seat.events.subscribe\",\"params\":{}}\n")
            .await
            .unwrap();
        let mut r65 = BufReader::new(c65);
        let mut l65 = String::new();
        r65.read_line(&mut l65).await.unwrap();
        let v65: Value = serde_json::from_str(l65.trim()).unwrap();
        assert_eq!(v65["ok"], Value::Bool(false));
        assert_eq!(v65["error"]["code"], json!("TOO_MANY_SUBSCRIBERS"));
        drop(r65);

        // Close all 64 connections; a new subscriber must succeed well within 1s (not 15s heartbeat).
        drop(clients);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut succeeded = false;
        while tokio::time::Instant::now() < deadline {
            let mut c_new = UnixStream::connect(&sock).await.unwrap();
            c_new
                .write_all(b"{\"v\":1,\"id\":66,\"method\":\"seat.events.subscribe\",\"params\":{}}\n")
                .await
                .unwrap();
            let mut r_new = BufReader::new(c_new);
            let mut l_new = String::new();
            r_new.read_line(&mut l_new).await.unwrap();
            let v_new: Value = serde_json::from_str(l_new.trim()).unwrap();
            if v_new["ok"] == Value::Bool(true) {
                succeeded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(succeeded, "new subscriber must succeed within 1s after 64 slots close");

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    async fn send_rpc_one(sock: &Path, req: Value) -> Value {
        let mut client = UnixStream::connect(sock).await.unwrap();
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        client.write_all(line.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let mut out = String::new();
        reader.read_line(&mut out).await.unwrap();
        serde_json::from_str(out.trim()).unwrap()
    }

    #[tokio::test]
    async fn c1371_gaps_over_real_socket_ops_lang_foreground_agy_subcli_and_idempotency() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(repo.join("core/l3")).unwrap();
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::create_dir_all(proj.join("work/runtime/mail-watch/agyseat")).unwrap();

        // Roster with an `agy` seat (no status.app on terminal)
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| agyseat | supervisor | agy | t-agy | — | local | 在线 | — |\n",
        )
        .unwrap();
        std::fs::write(
            proj.join("ledger/decisions.md"),
            "# Decisions\n| 编号 | Title |\n|---|---|\n| D-001 | Alpha |\n",
        )
        .unwrap();

        // Live watch state for agyseat using current process pid (alive) + fresh heartbeat
        let my_pid = std::process::id();
        let now = crate::now_ms();
        std::fs::write(
            proj.join("work/runtime/mail-watch/agyseat/watch.pid"),
            format!("{my_pid}\n"),
        )
        .unwrap();
        std::fs::write(
            proj.join("work/runtime/mail-watch/agyseat/watch.state.json"),
            format!("{{\"state\":\"armed\",\"heartbeatAt\":{now},\"pid\":{my_pid}}}\n"),
        )
        .unwrap();

        // Stub scripts/seat-env.mjs echoing argv + CODINGHUB_LANG
        std::fs::write(
            repo.join("scripts/seat-env.mjs"),
            "console.log(JSON.stringify({ argv: process.argv.slice(2), lang: process.env.CODINGHUB_LANG || null }));\n",
        )
        .unwrap();

        // Stub core/l3/methods.mjs: sleeps 120ms, increments counter file, echoes caller.lang + id
        let counter_path = dir.path().join("bridge-counter.txt");
        std::fs::write(&counter_path, "0").unwrap();
        let bridge_script = format!(
            "import fs from 'node:fs';\n\
             let raw = '';\n\
             process.stdin.on('data', c => raw += c);\n\
             process.stdin.on('end', () => {{\n\
               const req = JSON.parse(raw);\n\
               setTimeout(() => {{\n\
                 const cur = Number(fs.readFileSync({counter}, 'utf8')) + 1;\n\
                 fs.writeFileSync({counter}, String(cur));\n\
                 console.log(JSON.stringify({{ ok: true, result: {{ id: 'C' + cur, lang: req.caller?.lang ?? null, replayed: false }} }}));\n\
               }}, 120);\n\
             }});\n",
            counter = serde_json::to_string(&counter_path.to_string_lossy().to_string()).unwrap(),
        );
        std::fs::write(repo.join("core/l3/methods.mjs"), bridge_script).unwrap();

        let sock = dir.path().join("core-c1371.sock");
        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![json!({
                "address": "t-agy",
                "name": "t-agy",
                "state": "live",
                "pid": my_pid,
                "cwd": proj.to_string_lossy(),
                "agent": "antigravity",
                "title": "Agy Session",
                "foreground": { "name": "agy", "argv": ["agy", "--watch"], "pid": my_pid },
                "status": { "state": "working" },
                "labels": {}
            })])
            .await;

        let seat_state = SeatStateManager::new(Arc::clone(&herdr));
        // Seed a herdr-only `working` seat_state record (no transcript evidence, no subcli/subagent/bg)
        seat_state
            .upsert_record(
                "t-agy".to_string(),
                crate::seat_state::SeatStateRecord {
                    project_root: Some(proj.to_string_lossy().into_owned()),
                    seat: Some("agyseat".to_string()),
                    position: Some("supervisor".to_string()),
                    terminal: Some("t-agy".to_string()),
                    terminal_name: Some("t-agy".to_string()),
                    engine: Some("agy".to_string()),
                    native_id: None,
                    terminal_live: true,
                    state: "working".to_string(),
                    reasons: vec!["main_turn".to_string()],
                    foreground_busy: true,
                    mail_deliverable: false,
                    blocked_reason: None,
                    error_detail: None,
                    unknown_reason: None,
                    herdr_raw_state: Some("working".to_string()),
                    herdr_record_ids: Vec::new(),
                    watch_armed: false,
                    running_subclis: 0,
                    running_native_subagents: 0,
                    running_bg_commands: 0,
                    unattributed_pids: Vec::new(),
                    state_since_ms: 1,
                    last_stopped_at_ms: None,
                    updated_at_ms: 1,
                    probe_tier: "certified".to_string(),
                    needs_decision: false,
                    decision_count: 0,
                    decision_question: None,
                    has_transcript_evidence: false,
                },
                "seat.added",
            )
            .await;

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());
        let empty_proc = dir.path().join("empty-proc");
        std::fs::create_dir_all(&empty_proc).unwrap();
        env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            empty_proc.to_string_lossy().into_owned(),
        );
        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: repo.clone(),
            env,
            herdr,
            seat_state: Arc::clone(&seat_state),
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // --- Gap 3 & P1-2 unified state: hc.list default (no foreground) + unified with seat_state ---
        let hc_def = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 1, "method": "hc.list", "params": { "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        assert_eq!(hc_def["ok"], Value::Bool(true));
        let t_def = &hc_def["result"]["terminals"][0];
        assert!(t_def.get("agent").is_none());
        assert!(t_def.get("title").is_none());
        assert!(t_def.get("foreground").is_none());
        assert_eq!(
            t_def["effectiveState"],
            json!("working"),
            "P1-2: hc.list must unify with non-unknown seat_state without herdr-only bypass"
        );

        // --- Gap 3: hc.get with includeForeground: true ---
        let hc_fg = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 2, "method": "hc.get",
                "params": { "terminal": "t-agy", "projectRoot": proj.to_string_lossy(), "includeForeground": true }
            }),
        )
        .await;
        assert_eq!(hc_fg["ok"], Value::Bool(true));
        let t_fg = &hc_fg["result"]["terminal"];
        assert_eq!(t_fg["agent"], json!("antigravity"));
        assert_eq!(t_fg["title"], json!("Agy Session"));
        assert_eq!(t_fg["foreground"]["name"], json!("agy"));
        assert_eq!(t_fg["foreground"]["argv"], json!(["agy", "--watch"]));
        assert_eq!(t_fg["foreground"]["pid"], json!(my_pid));

        // --- P1-2 unified state: when seat_state transitions to idle + watch_armed, hc.get matches ---
        let mut idle_rec = seat_state.get_state(Some("t-agy"), None, None).await.unwrap();
        idle_rec.state = "idle".to_string();
        idle_rec.reasons.clear();
        idle_rec.watch_armed = true;
        idle_rec.has_transcript_evidence = true;
        seat_state
            .upsert_record("t-agy".to_string(), idle_rec, "seat.changed")
            .await;
        let hc_real = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 3, "method": "hc.get", "params": { "terminal": "t-agy", "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        assert_eq!(
            hc_real["result"]["terminal"]["effectiveState"],
            json!("idle"),
            "hc.get must unify with seat_state idle"
        );
        assert_eq!(hc_real["result"]["terminal"]["watchArmed"], Value::Bool(true));

        // --- Gap 1 & Gap 2: C1483 §2 minimal ops.exec (subcli only, rejects others) ---
        let ops_ok = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 4, "method": "ops.exec",
                "caller": { "pid": my_pid, "lang": "en" },
                "params": { "op": "subcli", "args": ["status"], "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(ops_ok["ok"], Value::Bool(true), "{ops_ok}");
        assert_eq!(ops_ok["result"]["op"], json!("subcli"));
        assert_eq!(ops_ok["result"]["exitCode"], json!(0), "{ops_ok}");
        let ops_out = ops_ok["result"]["stdout"].as_str().unwrap();
        assert!(!ops_out.trim_start().starts_with('{'), "plain stdout must not be JSON: {ops_out}");

        let ops_eq = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 5, "method": "ops.exec",
                "caller": { "pid": my_pid, "lang": "fr" },
                "params": { "op": "subcli", "args": ["status", "--json", format!("--project-root={}", proj.to_string_lossy())], "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(ops_eq["ok"], Value::Bool(true), "{ops_eq}");
        assert_eq!(ops_eq["result"]["exitCode"], json!(0));
        let ops_json: Value = serde_json::from_str(ops_eq["result"]["stdout"].as_str().unwrap().trim()).unwrap();
        assert!(ops_json.is_object());

        // Non-subcli legacy ops (e.g. seat-env, rotate) must be rejected with guidance
        let ops_removed = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 6, "method": "ops.exec",
                "caller": { "pid": my_pid },
                "params": { "op": "seat-env", "args": ["list"], "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(ops_removed["ok"], Value::Bool(false));
        assert_eq!(ops_removed["error"]["code"], json!("INVALID_PARAMS"));
        assert!(
            ops_removed["error"]["message"].as_str().unwrap_or("").contains("请用新的 codinghub 命令"),
            "{ops_removed}"
        );

        // Unknown subcli flag must be rejected by codinghub_cli::parse::parse_cli
        let ops_bad_flag = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 7, "method": "ops.exec",
                "caller": { "pid": my_pid },
                "params": { "op": "subcli", "args": ["status", "--bogus-flag"], "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(ops_bad_flag["ok"], Value::Bool(true), "{ops_bad_flag}");
        assert_ne!(ops_bad_flag["result"]["exitCode"], json!(0), "{ops_bad_flag}");

        // --- Gap 2: ledger.read bilingual zh / en error messages ---
        let led_en = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 8, "method": "ledger.read",
                "caller": { "lang": "en" },
                "params": { "projectRoot": proj.to_string_lossy(), "category": "bogus" }
            }),
        )
        .await;
        assert_eq!(led_en["ok"], Value::Bool(false));
        assert_eq!(led_en["error"]["code"], json!("INVALID_PARAMS"));
        assert!(
            led_en["error"]["message"].as_str().unwrap().contains("Unknown ledger category"),
            "en caller must receive English error"
        );

        let led_zh = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 9, "method": "ledger.read",
                "caller": { "lang": "zh" },
                "params": { "projectRoot": proj.to_string_lossy(), "category": "bogus" }
            }),
        )
        .await;
        assert_eq!(led_zh["ok"], Value::Bool(false));
        assert!(
            led_zh["error"]["message"].as_str().unwrap().contains("未知台账类别"),
            "zh caller must receive Chinese error"
        );

        // --- Gap 6: subcli identity calling write method -> SUBCLI_FORBIDDEN (exitCode 2, Erratum 9) ---
        let sub_rej = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 10, "method": "mail.send",
                "caller": { "pid": my_pid, "subcliJob": "job-999" },
                "params": { "projectRoot": proj.to_string_lossy(), "to": "leader" }
            }),
        )
        .await;
        assert_eq!(sub_rej["ok"], Value::Bool(false));
        assert_eq!(sub_rej["error"]["code"], json!("SUBCLI_FORBIDDEN"));
        assert_eq!(sub_rej["error"]["exitCode"], json!(2));

        // --- Gap 5: native coord.nextId concurrent same-idempotencyKey coalescing (never hits bridge) ---
        let req_a = json!({
            "v": 1, "id": 11, "method": "coord.nextId",
            "caller": { "pid": my_pid, "lang": "en" },
            "params": { "projectRoot": proj.to_string_lossy(), "idempotencyKey": "k-race-1" }
        });
        let req_b = json!({
            "v": 1, "id": 12, "method": "coord.nextId",
            "caller": { "pid": my_pid, "lang": "en" },
            "params": { "projectRoot": proj.to_string_lossy(), "idempotencyKey": "k-race-1" }
        });
        let (ra, rb) = tokio::join!(send_rpc_one(&sock, req_a), send_rpc_one(&sock, req_b));
        assert_eq!(ra["ok"], Value::Bool(true));
        assert_eq!(rb["ok"], Value::Bool(true));
        let cid_a = ra["result"]["coordId"].as_str().expect("coordId string");
        assert!(cid_a.starts_with('C'), "unexpected coordId: {cid_a}");
        assert_eq!(ra["result"]["coordId"], rb["result"]["coordId"]);
        assert!(
            ra["result"]["replayed"] == Value::Bool(true) || rb["result"]["replayed"] == Value::Bool(true),
            "one of the concurrent callers must be replayed"
        );
        assert_eq!(
            std::fs::read_to_string(&counter_path).unwrap().trim(),
            "0",
            "native coord.nextId must NOT invoke transitional bridge"
        );

        // Concurrent calls WITHOUT idempotencyKey must NOT coalesce (must allocate distinct IDs)
        let req_c = json!({
            "v": 1, "id": 13, "method": "coord.nextId",
            "caller": { "pid": my_pid },
            "params": { "projectRoot": proj.to_string_lossy() }
        });
        let req_d = json!({
            "v": 1, "id": 14, "method": "coord.nextId",
            "caller": { "pid": my_pid },
            "params": { "projectRoot": proj.to_string_lossy() }
        });
        let (rc, rd) = tokio::join!(send_rpc_one(&sock, req_c), send_rpc_one(&sock, req_d));
        assert_eq!(rc["ok"], Value::Bool(true));
        assert_eq!(rd["ok"], Value::Bool(true));
        assert_ne!(
            rc["result"]["coordId"], rd["result"]["coordId"],
            "calls without idempotencyKey must allocate distinct coordIds"
        );
        assert_eq!(
            std::fs::read_to_string(&counter_path).unwrap().trim(),
            "0",
            "native coord.nextId must NOT invoke transitional bridge"
        );

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn c1373_hc_list_all_optional_project_and_native_param_validation() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("core.sock");
        let herdr_sock = dir.path().join("herdr.sock");
        let repo = dir.path().join("repo");
        let proj = dir.path().join("proj");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::create_dir_all(proj.join("work/runtime/mail-watch/leader")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let my_pid = std::process::id();
        let now = crate::now_ms();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | leader | agy | t-live | — | local | 在线 | — |\n",
        )
        .unwrap();
        std::fs::write(
            proj.join("work/runtime/mail-watch/leader/watch.pid"),
            format!("{my_pid}\n"),
        )
        .unwrap();
        std::fs::write(
            proj.join("work/runtime/mail-watch/leader/watch.state.json"),
            format!("{{\"state\":\"armed\",\"heartbeatAt\":{now},\"pid\":{my_pid}}}\n"),
        )
        .unwrap();

        let projects_file = dir.path().join("projects.json");
        std::fs::write(
            &projects_file,
            serde_json::to_string(&json!({
                "version": 2,
                "projects": [
                    { "dir": proj.to_string_lossy(), "mode": "M" }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let raw_terminals = json!([
            {
                "address": "t-live",
                "name": "t-live",
                "state": "live",
                "pid": my_pid,
                "fg_pid": my_pid,
                "cwd": proj.to_string_lossy(),
                "status": { "state": "working" },
                "labels": { "codinghub.seat": "leader" }
            },
            {
                "address": "t-fin",
                "name": "t-fin",
                "state": "finished",
                "pid": null,
                "cwd": proj.to_string_lossy()
            },
            {
                "address": "t-exit",
                "name": "t-exit",
                "state": "exited",
                "pid": null,
                "cwd": proj.to_string_lossy()
            }
        ]);

        // Mock herdr UDS RPC server recording received `terminal.list` params (`all`).
        let seen_all_args: Arc<tokio::sync::Mutex<Vec<Option<bool>>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_all_args);
        let raw_terms_clone = raw_terminals.clone();
        let herdr_listener = UnixListener::bind(&herdr_sock).unwrap();
        let herdr_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = herdr_listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen_clone);
                let terms = raw_terms_clone.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        if let Ok(req) = serde_json::from_str::<Value>(line.trim()) {
                            let id = req.get("id").cloned().unwrap_or(Value::Null);
                            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let resp = if method == "terminal.list" {
                                let all_param = req
                                    .get("params")
                                    .and_then(|p| p.get("all"))
                                    .and_then(|v| v.as_bool());
                                seen.lock().await.push(all_param);
                                // Return all 3 regardless to also verify core-side filtering when all=false
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "terminals": terms } })
                            } else if method == "terminal.get" {
                                json!({ "jsonrpc": "2.0", "id": id, "result": terms[0] })
                            } else {
                                json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                            };
                            let mut s = serde_json::to_string(&resp).unwrap();
                            s.push('\n');
                            let _ = w.write_all(s.as_bytes()).await;
                        }
                        line.clear();
                    }
                });
            }
        });

        let herdr = HerdrAdapter::new(herdr_sock.clone());
        let seat_state = SeatStateManager::new(Arc::clone(&herdr));
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            projects_file.to_string_lossy().into_owned(),
        );
        env.insert("HOME".to_string(), dir.path().to_string_lossy().into_owned());
        let fake_proc = dir.path().join("fake-proc");
        let pdir = fake_proc.join(my_pid.to_string());
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("stat"), format!("{my_pid} (node) S 1 0 0 0 0\n")).unwrap();
        std::fs::write(pdir.join("cmdline"), b"node\0watch-once.mjs\0").unwrap();
        std::fs::write(pdir.join("environ"), b"HC_TERMINAL_ID=t-live\0").unwrap();
        env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            fake_proc.to_string_lossy().into_owned(),
        );

        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: repo.clone(),
            env,
            herdr: Arc::clone(&herdr),
            seat_state,
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // 1) Snapshot-not-ready path: default (all omitted) -> only live, passes all=false to herdr
        let r_unready_def = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 1, "method": "hc.list",
                "caller": { "cwd": proj.to_string_lossy() },
                "params": {}
            }),
        )
        .await;
        assert_eq!(r_unready_def["ok"], Value::Bool(true));
        assert_eq!(r_unready_def["result"]["fromCache"], Value::Bool(false));
        let list_unready = r_unready_def["result"]["terminals"].as_array().unwrap();
        assert_eq!(list_unready.len(), 1);
        assert_eq!(list_unready[0]["address"], json!("t-live"));
        // Without explicit projectRoot, caller.cwd in project resolves roster + watchArmed -> idle!
        assert_eq!(list_unready[0]["watchArmed"], Value::Bool(true));
        assert_eq!(list_unready[0]["effectiveState"], json!("idle"));

        // Snapshot-not-ready path with all=true -> all 3, passes all=true to herdr
        let r_unready_all = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 2, "method": "hc.list", "params": { "all": true } }),
        )
        .await;
        assert_eq!(r_unready_all["ok"], Value::Bool(true));
        assert_eq!(
            r_unready_all["result"]["terminals"].as_array().unwrap().len(),
            3
        );
        assert_eq!(*seen_all_args.lock().await, vec![Some(false), Some(true)]);

        // 2) Seed snapshot cache (live + finished + exited)
        herdr
            .set_snapshot_for_test(raw_terminals.as_array().unwrap().clone())
            .await;

        // Cache path: default (omitted), false, true
        let r_cache_def = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 3, "method": "hc.list",
                "caller": { "cwd": proj.to_string_lossy() },
                "params": {}
            }),
        )
        .await;
        assert_eq!(r_cache_def["ok"], Value::Bool(true));
        assert_eq!(r_cache_def["result"]["fromCache"], Value::Bool(true));
        assert_eq!(
            r_cache_def["result"]["terminals"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            r_cache_def["result"]["terminals"][0]["watchArmed"],
            Value::Bool(true)
        );

        let r_cache_false = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 4, "method": "hc.list", "params": { "all": false } }),
        )
        .await;
        assert_eq!(r_cache_false["ok"], Value::Bool(true));
        assert_eq!(
            r_cache_false["result"]["terminals"].as_array().unwrap().len(),
            1
        );

        let r_cache_true = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 5, "method": "hc.list", "params": { "all": true } }),
        )
        .await;
        assert_eq!(r_cache_true["ok"], Value::Bool(true));
        assert_eq!(
            r_cache_true["result"]["terminals"].as_array().unwrap().len(),
            3
        );

        // 3) fresh=true path: passes all=false / all=true to herdr and filters consistently
        let r_fresh_false = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 6, "method": "hc.list", "params": { "fresh": true, "all": false } }),
        )
        .await;
        assert_eq!(r_fresh_false["ok"], Value::Bool(true));
        assert_eq!(r_fresh_false["result"]["fromCache"], Value::Bool(false));
        assert_eq!(
            r_fresh_false["result"]["terminals"].as_array().unwrap().len(),
            1
        );

        let r_fresh_true = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 7, "method": "hc.list", "params": { "fresh": true, "all": true } }),
        )
        .await;
        assert_eq!(r_fresh_true["ok"], Value::Bool(true));
        assert_eq!(
            r_fresh_true["result"]["terminals"].as_array().unwrap().len(),
            3
        );
        assert_eq!(
            *seen_all_args.lock().await,
            vec![Some(false), Some(true), Some(false), Some(true)]
        );

        // 4) Non-boolean `all` -> INVALID_PARAMS (exitCode 2, "all 必须是布尔值")
        let r_bad_all = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 8, "method": "hc.list", "params": { "all": "yes" } }),
        )
        .await;
        assert_eq!(r_bad_all["ok"], Value::Bool(false));
        assert_eq!(r_bad_all["error"]["code"], json!("INVALID_PARAMS"));
        assert_eq!(r_bad_all["error"]["exitCode"], json!(2));
        assert!(
            r_bad_all["error"]["message"]
                .as_str()
                .unwrap()
                .contains("all 必须是布尔值")
        );

        // 5) hc.get without projectRoot: in-project caller recognizes watch; outside caller does not fail
        let r_get_in = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 9, "method": "hc.get",
                "caller": { "cwd": proj.to_string_lossy() },
                "params": { "terminal": "t-live" }
            }),
        )
        .await;
        assert_eq!(r_get_in["ok"], Value::Bool(true));
        assert_eq!(r_get_in["result"]["terminal"]["watchArmed"], Value::Bool(true));
        assert_eq!(r_get_in["result"]["terminal"]["effectiveState"], json!("idle"));

        let r_get_out = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 10, "method": "hc.get",
                "caller": { "cwd": outside.to_string_lossy() },
                "params": { "terminal": "t-live" }
            }),
        )
        .await;
        assert_eq!(r_get_out["ok"], Value::Bool(true));
        assert_eq!(
            r_get_out["result"]["terminal"]["watchArmed"],
            Value::Bool(false)
        );

        // 6) hc.get empty terminal -> INVALID_PARAMS (exitCode 2)
        let r_get_empty = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 11, "method": "hc.get", "params": { "terminal": "   " } }),
        )
        .await;
        assert_eq!(r_get_empty["ok"], Value::Bool(false));
        assert_eq!(r_get_empty["error"]["code"], json!("INVALID_PARAMS"));
        assert_eq!(r_get_empty["error"]["exitCode"], json!(2));

        // 7) Cross-method native parameter validation checks
        let invalid_cases = vec![
            json!({ "v": 1, "id": 20, "method": "core.health", "params": [1, 2] }),
            json!({ "v": 1, "id": 21, "method": "project.resolve", "params": { "projectRoot": 123 } }),
            json!({ "v": 1, "id": 22, "method": "who.list", "params": { "projectRoot": true } }),
            json!({ "v": 1, "id": 23, "method": "ledger.read", "params": { "projectRoot": 42, "category": "design" } }),
            json!({ "v": 1, "id": 24, "method": "ops.exec", "params": { "op": "subcli", "args": [123] } }),
            json!({ "v": 1, "id": 25, "method": "ops.exec", "params": { "op": "subcli", "args": ["status"], "timeoutMs": 0 } }),
            json!({ "v": 1, "id": 26, "method": "ops.exec", "params": { "op": "subcli", "args": ["status"], "idempotencyKey": 99 } }),
            json!({ "v": 1, "id": 27, "method": "seat.state.list", "params": { "fresh": "yes" } }),
            json!({ "v": 1, "id": 28, "method": "seat.state.get", "params": { "seat": "leader", "fresh": 1 } }),
            json!({ "v": 1, "id": 29, "method": "seat.events.subscribe", "params": { "projectRoot": 123 } }),
        ];
        for req in invalid_cases {
            let resp = send_rpc_one(&sock, req.clone()).await;
            assert_eq!(
                resp["ok"],
                Value::Bool(false),
                "expected INVALID_PARAMS for {req}"
            );
            assert_eq!(
                resp["error"]["code"],
                json!("INVALID_PARAMS"),
                "wrong error code for {req}: {resp}"
            );
            assert_eq!(
                resp["error"]["exitCode"],
                json!(2),
                "wrong exitCode for {req}: {resp}"
            );
        }

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
        herdr_task.abort();
    }

    #[tokio::test]
    async fn c1382_p1_2_unifies_hc_list_hc_get_who_list_and_seat_state_over_real_socket() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let proj = dir.path().join("proj");
        let home = dir.path().join("home");
        let watch_dir = proj.join("work/runtime/mail-watch/agy1");
        let brain_dir = home.join(".gemini/antigravity/brain/conv-u1");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&brain_dir).unwrap();

        let my_pid = std::process::id();
        let now = crate::now_ms();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| agy1 | supervisor | agy | t-agy | conv-u1 | local | 在线 | — |\n",
        )
        .unwrap();
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!("{{\"pid\":{my_pid},\"heartbeatAt\":{now},\"state\":\"armed\"}}\n"),
        )
        .unwrap();

        let projects_file = dir.path().join("projects.json");
        std::fs::write(
            &projects_file,
            serde_json::to_string(&json!({
                "version": 2,
                "projects": [{ "dir": proj.to_string_lossy(), "mode": "M" }]
            }))
            .unwrap(),
        )
        .unwrap();

        let sock = dir.path().join("core-c1382.sock");
        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![json!({
                "address": "t-agy",
                "name": "t-agy",
                "state": "live",
                "pid": my_pid,
                "cwd": proj.to_string_lossy(),
                "status": { "state": "working", "app": "agy" },
                "labels": { "codinghub.seat": "agy1" }
            })])
            .await;

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            projects_file.to_string_lossy().into_owned(),
        );
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        let fake_proc = dir.path().join("fake-proc");
        let pdir = fake_proc.join(my_pid.to_string());
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("stat"), format!("{my_pid} (node) S 1 0 0 0 0\n")).unwrap();
        std::fs::write(pdir.join("cmdline"), b"node\0watch-once.mjs\0").unwrap();
        std::fs::write(pdir.join("environ"), b"HC_TERMINAL_ID=t-agy\0").unwrap();
        env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            fake_proc.to_string_lossy().into_owned(),
        );

        let seat_state = SeatStateManager::with_env(Arc::clone(&herdr), env.clone());
        let _ = seat_state.tick_once().await;

        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: repo,
            env,
            herdr,
            seat_state: Arc::clone(&seat_state),
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // Scenario A: No transcript yet -> seat.state.get, hc.list, hc.get, who.list ALL unify to "working"
        let s_get = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 1, "method": "seat.state.get", "params": { "terminal": "t-agy" } }),
        )
        .await;
        let hc_list = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 2, "method": "hc.list", "params": { "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        let hc_get = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 3, "method": "hc.get", "params": { "terminal": "t-agy", "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        let who_list = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 4, "method": "who.list", "params": { "projectRoot": proj.to_string_lossy() } }),
        )
        .await;

        assert_eq!(s_get["result"]["record"]["state"], json!("working"));
        assert_eq!(s_get["result"]["record"]["watchArmed"], Value::Bool(true));
        assert_eq!(hc_list["result"]["terminals"][0]["effectiveState"], json!("working"));
        assert_eq!(hc_list["result"]["terminals"][0]["watchArmed"], Value::Bool(true));
        assert_eq!(hc_get["result"]["terminal"]["effectiveState"], json!("working"));
        assert_eq!(hc_get["result"]["terminal"]["watchArmed"], Value::Bool(true));
        assert_eq!(who_list["result"]["liveByTerm"]["t-agy"]["effectiveState"], json!("working"));

        // Scenario B: seat_state transitions to idle (e.g. finished quiet transcript) -> ALL 4 unify to "idle"
        let mut idle_rec = seat_state.get_state(Some("t-agy"), None, None).await.unwrap();
        idle_rec.state = "idle".to_string();
        idle_rec.reasons.clear();
        idle_rec.watch_armed = true;
        idle_rec.has_transcript_evidence = true;
        seat_state
            .upsert_record("t-agy".to_string(), idle_rec, "seat.changed")
            .await;

        let s_get2 = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 5, "method": "seat.state.get", "params": { "terminal": "t-agy" } }),
        )
        .await;
        let hc_list2 = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 6, "method": "hc.list", "params": { "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        let hc_get2 = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 7, "method": "hc.get", "params": { "terminal": "t-agy", "projectRoot": proj.to_string_lossy() } }),
        )
        .await;
        let who_list2 = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 8, "method": "who.list", "params": { "projectRoot": proj.to_string_lossy() } }),
        )
        .await;

        assert_eq!(s_get2["result"]["record"]["state"], json!("idle"));
        assert_eq!(hc_list2["result"]["terminals"][0]["effectiveState"], json!("idle"));
        assert_eq!(hc_get2["result"]["terminal"]["effectiveState"], json!("idle"));
        assert_eq!(who_list2["result"]["liveByTerm"]["t-agy"]["effectiveState"], json!("idle"));

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn c1411_decision_rpc_uses_verified_caller_and_caller_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# roster\n\n| 名字 | 职位 | 引擎 | hc 终端 |\n|---|---|---|---|\n| boss | leader | claude | t-boss |\n| dev | supervisor | codex | t-dev |\n",
        )
        .unwrap();
        let caller_cwd = tmp.path().join("caller-cwd");
        std::fs::create_dir_all(&caller_cwd).unwrap();
        std::fs::write(caller_cwd.join("body.md"), "Decision body from caller cwd.\n").unwrap();
        std::fs::write(caller_cwd.join("amend.md"), "- **【增补 2026-12-24】** extra line\n").unwrap();

        let sock = tmp.path().join("core.sock");
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({ "address": "t-boss", "name": "boss", "state": "done" }),
                json!({ "address": "t-dev", "name": "dev", "state": "done" }),
            ])
            .await;
        let empty_proc = tmp.path().join("empty-proc");
        std::fs::create_dir_all(&empty_proc).unwrap();
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("CODINGHUB_CORE_SOCK".to_string(), sock.to_string_lossy().into_owned());
        env.insert("CODINGHUB_CORE_SEAT_STATE".to_string(), "0".to_string());
        env.insert("CODINGHUB_SUBCLI_PROC_ROOT".to_string(), empty_proc.to_string_lossy().into_owned());
        let seat_state = SeatStateManager::with_env(Arc::clone(&herdr), env.clone());
        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: tmp.path().to_path_buf(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // supervisor forbidden even when spoofing `from: "leader"`
        let r_sup = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 1, "method": "decision.nextId",
                "caller": { "hcTerminalId": "t-dev", "projectRoot": proj.to_string_lossy(), "cwd": caller_cwd.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy(), "from": "leader" }
            }),
        ).await;
        assert_eq!(r_sup["ok"], json!(false));
        assert_eq!(r_sup["error"]["code"], json!("DECISION_FORBIDDEN"));

        // subcli forbidden even if claiming leader terminal
        let r_sub = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 2, "method": "decision.nextId",
                "caller": { "hcTerminalId": "t-boss", "subcliJob": "subcli2-x", "projectRoot": proj.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        ).await;
        assert_eq!(r_sub["ok"], json!(false));
        assert_eq!(r_sub["error"]["code"], json!("SUBCLI_FORBIDDEN"));
        assert_eq!(r_sub["error"]["exitCode"], json!(2));

        // external caller forbidden
        let r_ext = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 3, "method": "decision.nextId",
                "caller": { "env": { "CODINGHUB_EXTERNAL_FROM": "ext-leader" }, "projectRoot": proj.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        ).await;
        assert_eq!(r_ext["ok"], json!(false));
        assert_eq!(r_ext["error"]["code"], json!("DECISION_FORBIDDEN"));

        // leader allowed: nextId -> append with relative bodyFile (resolved via caller.cwd) -> amend
        let r_id = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 4, "method": "decision.nextId",
                "caller": { "hcTerminalId": "t-boss", "projectRoot": proj.to_string_lossy(), "cwd": caller_cwd.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        ).await;
        assert_eq!(r_id["ok"], json!(true), "{r_id}");
        let id = r_id["result"]["id"].as_str().unwrap().to_string();
        assert_eq!(id, "D-001");

        let r_app = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 5, "method": "decision.append",
                "caller": { "hcTerminalId": "t-boss", "projectRoot": proj.to_string_lossy(), "cwd": caller_cwd.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy(), "id": id, "title": "First", "bodyFile": "body.md", "date": "2026-12-24" }
            }),
        ).await;
        assert_eq!(r_app["ok"], json!(true), "{r_app}");

        let r_amend = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 6, "method": "decision.amend",
                "caller": { "hcTerminalId": "t-boss", "projectRoot": proj.to_string_lossy(), "cwd": caller_cwd.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy(), "id": id, "bodyFile": "amend.md" }
            }),
        ).await;
        assert_eq!(r_amend["ok"], json!(true), "{r_amend}");
        let content = std::fs::read_to_string(proj.join("ledger/decisions.md")).unwrap();
        assert!(content.contains("## D-001"));
        assert!(content.contains("Decision body from caller cwd."));
        assert!(content.contains("【增补 2026-12-24】"));

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn c1416_peer_cred_catches_spoofed_and_anonymous_subcli() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# roster\n\n| 名字 | 职位 | 引擎 | hc 终端 |\n|---|---|---|---|\n| boss | leader | claude | t-boss |\n| dev | supervisor | codex | t-dev |\n",
        )
        .unwrap();

        // Fake /proc tree where our own PID (returned by SO_PEERCRED) runs inside a subcli job
        let fake_proc = tmp.path().join("proc");
        let my_pid = std::process::id();
        std::fs::create_dir_all(fake_proc.join(my_pid.to_string())).unwrap();
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("environ"),
            b"CODINGHUB_SUBCLI_JOB=subcli2-secret\0",
        )
        .unwrap();
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("stat"),
            format!("{my_pid} (test) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 1 1"),
        )
        .unwrap();

        let sock = tmp.path().join("core-peer.sock");
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({ "address": "t-boss", "name": "boss", "state": "done" }),
                json!({ "address": "t-dev", "name": "dev", "state": "done" }),
            ])
            .await;
        let empty_proc = tmp.path().join("empty-proc");
        std::fs::create_dir_all(&empty_proc).unwrap();
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("CODINGHUB_CORE_SOCK".to_string(), sock.to_string_lossy().into_owned());
        env.insert("CODINGHUB_CORE_SEAT_STATE".to_string(), "0".to_string());
        env.insert("CODINGHUB_SUBCLI_PROC_ROOT".to_string(), empty_proc.to_string_lossy().into_owned());
        env.insert("CODINGHUB_SUBCLI_PROC_ROOT".to_string(), fake_proc.to_string_lossy().into_owned());
        let seat_state = SeatStateManager::with_env(Arc::clone(&herdr), env.clone());
        let server = CoreRpcServer::bind(CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: tmp.path().to_path_buf(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 15_000,
        })
        .await
        .unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // Anonymous caller (no pid/hc/subcli reported) -> kernel peer_cred flags subcli!
        let r_anon = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 1, "method": "decision.nextId",
                "caller": {},
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(r_anon["ok"], json!(false), "{r_anon}");
        assert_eq!(r_anon["error"]["code"], json!("SUBCLI_FORBIDDEN"), "{r_anon}");
        assert_eq!(r_anon["error"]["exitCode"], json!(2));

        // Caller claims different PID (non-subcli) + leader term -> peer_cred still catches subcli!
        let r_spoof = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 2, "method": "decision.nextId",
                "caller": { "pid": 999999, "hcTerminalId": "t-boss" },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(r_spoof["ok"], json!(false), "{r_spoof}");
        assert_eq!(r_spoof["error"]["code"], json!("SUBCLI_FORBIDDEN"), "{r_spoof}");

        // Now test terminal mismatch (peer is supervisor t-dev, claims leader t-boss)
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("environ"),
            b"HC_TERMINAL_ID=t-dev\0",
        )
        .unwrap();
        let r_mismatch = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 3, "method": "decision.nextId",
                "caller": { "pid": 999999, "hcTerminalId": "t-boss" },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(r_mismatch["ok"], json!(false), "{r_mismatch}");
        // C1483 §3.1: decision.* uses verify_caller_strict, so SO_PEERCRED mismatch
        // is rejected immediately at the single strict entry point as ROLE_FORBIDDEN.
        assert_eq!(r_mismatch["error"]["code"], json!("ROLE_FORBIDDEN"), "{r_mismatch}");

        // Resident relay (daemon outside hc/subcli) relaying leader terminal still works!
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("environ"),
            b"PATH=/usr/bin\0",
        )
        .unwrap();
        let r_relay = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 4, "method": "decision.nextId",
                "caller": { "pid": 999999, "hcTerminalId": "t-boss" },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(r_relay["ok"], json!(true), "{r_relay}");

        // Resident external relay passing CODINGHUB_EXTERNAL_FROM remains external (denied decision)
        let r_external = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 5, "method": "decision.nextId",
                "caller": { "env": { "CODINGHUB_EXTERNAL_FROM": "ext-leader" } },
                "params": { "projectRoot": proj.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(r_external["ok"], json!(false), "{r_external}");
        assert_eq!(r_external["error"]["code"], json!("DECISION_FORBIDDEN"), "{r_external}");

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn c1483_auth_permissions_and_system_now_root_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let proj_a = tmp.path().join("proj-a");
        let proj_b = tmp.path().join("proj-b");
        let outside_cwd = tmp.path().join("outside");
        let fake_proc = tmp.path().join("fake-proc");
        let sock = tmp.path().join("core.sock");
        let cfg_dir = tmp.path().join("cfg");
        let reg_file = cfg_dir.join("projects.json");
        std::fs::create_dir_all(proj_a.join("ledger")).unwrap();
        std::fs::create_dir_all(proj_b.join("ledger")).unwrap();
        std::fs::create_dir_all(&outside_cwd).unwrap();
        std::fs::create_dir_all(&fake_proc).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        std::fs::write(
            proj_a.join("ledger/roster.md"),
            "# roster\n模式：M\n| 名字 | 职位 | 引擎 | hc 终端 | 原生会话 id |\n| --- | --- | --- | --- | --- |\n| leader | leader | claude | t-a-lead | — |\n",
        )
        .unwrap();
        std::fs::write(
            proj_b.join("ledger/roster.md"),
            "# roster\n模式：M\n| 名字 | 职位 | 引擎 | hc 终端 | 原生会话 id |\n| --- | --- | --- | --- | --- |\n| leader | leader | claude | t-b-lead | — |\n",
        )
        .unwrap();
        std::fs::write(
            &reg_file,
            serde_json::to_string(&json!({
                "projects": [
                    { "dir": proj_a.to_string_lossy() },
                    { "dir": proj_b.to_string_lossy() }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        // Create a stash in proj-b so we can verify proj-a's leader cannot mark it copied.
        let stash_dir_b = proj_b.join("work/mail/leader/.stash");
        std::fs::create_dir_all(&stash_dir_b).unwrap();
        std::fs::write(stash_dir_b.join("st-b1.txt"), "draft-b").unwrap();
        std::fs::write(
            stash_dir_b.join("st-b1.meta.json"),
            serde_json::to_string(&json!({ "id": "st-b1", "role": "leader" })).unwrap(),
        )
        .unwrap();

        // Create a queued letter in proj-b only (not proj-a) with a valid mail id.
        let mail_id_b = "1798123456789-000001-watchdog";
        let q_b = proj_b.join("work/mail/leader/queue");
        std::fs::create_dir_all(&q_b).unwrap();
        std::fs::write(
            q_b.join(format!("{mail_id_b}.json")),
            serde_json::to_string(&json!({
                "id": mail_id_b,
                "from": "watchdog",
                "to": "leader",
                "type": "notify",
                "body": "ping-b",
                "state": "queued"
            }))
            .unwrap(),
        )
        .unwrap();

        let my_pid = std::process::id();
        std::fs::create_dir_all(fake_proc.join(my_pid.to_string())).unwrap();
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("stat"),
            format!("{my_pid} (test) S 1 0 0 0 0\n"),
        )
        .unwrap();
        std::fs::write(
            fake_proc.join(my_pid.to_string()).join("environ"),
            b"PATH=/usr/bin\0",
        )
        .unwrap();

        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("CODINGHUB_PROJECTS_FILE".to_string(), reg_file.to_string_lossy().into_owned());
        env.insert("CODINGHUB_SUBCLI_PROC_ROOT".to_string(), fake_proc.to_string_lossy().into_owned());
        let herdr = HerdrAdapter::new(tmp.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({ "address": "t-a-lead", "name": "a-lead", "state": "done" }),
                json!({ "address": "t-b-lead", "name": "b-lead", "state": "done" }),
            ])
            .await;
        let seat_state = SeatStateManager::with_env(Arc::clone(&herdr), env.clone());
        let server = CoreRpcServer::bind(CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: outside_cwd.clone(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 15_000,
        })
        .await
        .unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });

        // 1) core.health exposes loopsInFlight (C1483 §4.4)
        let health = send_rpc_one(
            &sock,
            json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
        )
        .await;
        assert!(health["result"]["loopsInFlight"].is_object(), "{health}");

        // 2) external caller rejected on subcli.* write methods (C1483 §3.2)
        let ext_spawn = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 2, "method": "subcli.spawn",
                "caller": { "env": { "CODINGHUB_EXTERNAL_FROM": "webhook" } },
                "params": { "projectRoot": proj_a.to_string_lossy(), "message": "hi" }
            }),
        )
        .await;
        assert_eq!(ext_spawn["ok"], json!(false), "{ext_spawn}");
        assert_eq!(ext_spawn["error"]["code"], json!("ROLE_FORBIDDEN"), "{ext_spawn}");

        // 3) non-host caller (subcli / external) rejected on gate.reportHumanInput (C1483 §3.3)
        let ext_gate = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 3, "method": "gate.reportHumanInput",
                "caller": { "env": { "CODINGHUB_EXTERNAL_FROM": "webhook" } },
                "params": { "pane_id": "t-a-lead" }
            }),
        )
        .await;
        assert_eq!(ext_gate["ok"], json!(false), "{ext_gate}");
        assert_eq!(ext_gate["error"]["code"], json!("ROLE_FORBIDDEN"), "{ext_gate}");

        let sub_gate = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 4, "method": "gate.reportHumanInput",
                "caller": { "subcliJob": "subcli2-test" },
                "params": { "pane_id": "t-a-lead" }
            }),
        )
        .await;
        assert_eq!(sub_gate["ok"], json!(false), "{sub_gate}");
        assert_eq!(sub_gate["error"]["code"], json!("ROLE_FORBIDDEN"), "{sub_gate}");

        // 4) seat (leader) calling mail.admin.copied on proj-a cannot mark proj-b's stash (C1483 §3.4)
        let copied_cross = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 5, "method": "mail.admin.copied",
                "caller": { "hcTerminalId": "t-a-lead" },
                "params": { "stash_id": "st-b1", "projectRoot": proj_a.to_string_lossy() }
            }),
        )
        .await;
        assert_eq!(copied_cross["ok"], json!(true), "{copied_cross}");
        assert_eq!(copied_cross["result"]["ok"], json!(false), "{copied_cross}");
        assert_eq!(copied_cross["result"]["error"], json!("stash_not_found"), "{copied_cross}");

        // 5) mail.systemNow using `root` (portal wire field) with 2 projects and core cwd outside both (C1483 §3.6)
        // Must resolve proj-b (NOT fail PROJECT_NOT_FOUND and NOT route to proj-a).
        // Pass unknown id on proj-a -> NOT_FOUND, and real id m-b1 on proj-b -> NOT "PROJECT_NOT_FOUND" / NOT "unknown_id".
        let sn_a = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 6, "method": "mail.systemNow",
                "params": { "root": proj_a.to_string_lossy(), "role": "leader", "id": mail_id_b }
            }),
        )
        .await;
        assert_eq!(sn_a["ok"], json!(false), "{sn_a}");
        assert_eq!(sn_a["error"]["code"], json!("NOT_FOUND"), "{sn_a}");

        let sn_b = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 7, "method": "mail.systemNow",
                "params": { "root": proj_b.to_string_lossy(), "role": "leader", "id": mail_id_b, "awaitMs": 0 }
            }),
        )
        .await;
        assert_ne!(
            sn_b["error"]["code"],
            json!("NOT_FOUND"),
            "root alias must find {mail_id_b} in proj-b: {sn_b}"
        );
        assert_ne!(
            sn_b["error"]["code"],
            json!("PROJECT_NOT_FOUND"),
            "root alias must resolve proj-b when core cwd is outside both: {sn_b}"
        );

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }

    fn recall_test_project(root: &Path, hc_term: &str) {
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::create_dir_all(root.join("work/mail/supervisor/queue")).unwrap();
        std::fs::create_dir_all(root.join("work/mail/supervisor/.stash")).unwrap();
        std::fs::write(
            root.join("ledger/roster.md"),
            format!(
                "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — |\n| leader | leader | claude | t-leader | nid-L | local | 在线 | — |\n| supervisor | supervisor | claude | {hc_term} | nid-S | local | 在线 | — |\n"
            ),
        )
        .unwrap();
    }

    fn recall_write_stash(
        root: &Path,
        stash_id: &str,
        state: &str,
        term: Option<&str>,
        mail_id: Option<&str>,
    ) {
        let dir = root.join("work/mail/supervisor/.stash");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{stash_id}.md")), "draft").unwrap();
        std::fs::write(
            dir.join(format!("{stash_id}.json")),
            serde_json::to_string(&json!({
                "v": 1, "stashId": stash_id, "role": "supervisor", "term": term,
                "engine": Value::Null, "createdAt": 1700000000000i64, "state": state,
                "mailId": mail_id, "chars": 5, "sha256": "x"
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn recall_remove_stash(root: &Path, stash_id: &str) {
        let dir = root.join("work/mail/supervisor/.stash");
        let _ = std::fs::remove_file(dir.join(format!("{stash_id}.md")));
        let _ = std::fs::remove_file(dir.join(format!("{stash_id}.json")));
    }

    fn recall_write_letter(root: &Path, id: &str, state: &str, target_term: Option<&str>) {
        let dir = root.join("work/mail/supervisor/queue");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&json!({
                "id": id, "from": "leader", "to": "supervisor", "state": state,
                "targetTerm": target_term
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn recall_remove_letter(root: &Path, id: &str) {
        let _ = std::fs::remove_file(
            root.join("work/mail/supervisor/queue")
                .join(format!("{id}.json")),
        );
    }

    #[test]
    fn recall_target_resolution_c1517_stash_and_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("proj-a");
        let proj_b = dir.path().join("proj-b");
        recall_test_project(&proj_a, "sup-name");
        recall_test_project(&proj_b, "sup-name");
        let mail_a = "1798123456789-000001-recall-a";
        let mail_shared = "1798123456789-000002-recall-shared";
        recall_write_letter(&proj_a, mail_a, "queued", None);
        recall_write_letter(&proj_a, mail_shared, "queued", None);
        recall_write_letter(&proj_b, mail_shared, "queued", None);
        recall_write_stash(&proj_a, "stash-bound", "manual_clear", Some("sup-name"), Some(mail_a));
        recall_write_stash(&proj_a, "stash-unbound", "card", Some("sup-name"), None);
        recall_write_stash(&proj_a, "stash-empty", "card", Some("sup-name"), Some(""));
        let candidates = vec![proj_a.clone(), proj_b.clone()];

        // stash_id -> owning project/role + stash-bound mailId.
        let bound = resolve_recall_target(None, &candidates, None, Some("stash-bound"), None)
            .expect("bound stash resolves");
        assert_eq!(bound, (proj_a.clone(), Some("supervisor".to_string()), mail_a.to_string()));
        // Explicit root still resolves by stash_id.
        let bound_explicit = resolve_recall_target(
            Some(proj_a.to_string_lossy().as_ref()),
            &[],
            None,
            Some("stash-bound"),
            None,
        )
        .expect("explicit-root bound stash resolves");
        assert_eq!(bound_explicit, bound);
        // Stash without a bound mail -> stash_without_mail (missing or empty).
        for sid in ["stash-unbound", "stash-empty"] {
            let err = resolve_recall_target(None, &candidates, None, Some(sid), None)
                .expect_err("unbound stash must fail");
            assert_eq!(err["code"], json!("stash_without_mail"), "{err}");
            assert_eq!(err["role"], json!("supervisor"), "{err}");
        }
        // Unknown stash -> stash_not_found.
        let err = resolve_recall_target(None, &candidates, None, Some("stash-nope"), None)
            .expect_err("unknown stash must fail");
        assert_eq!(err["code"], json!("stash_not_found"), "{err}");
        // Same letter id in two registered projects -> ambiguous_id (no first-pick).
        let err = resolve_recall_target(None, &candidates, Some(mail_shared), None, None)
            .expect_err("shared id must be ambiguous");
        assert_eq!(err["code"], json!("ambiguous_id"), "{err}");
        // Unique id -> its sole project/role.
        let only = resolve_recall_target(None, &candidates, Some(mail_a), None, None)
            .expect("unique id resolves");
        assert_eq!(only, (proj_a.clone(), Some("supervisor".to_string()), mail_a.to_string()));
        // Unknown id -> not_found.
        let err = resolve_recall_target(
            None,
            &candidates,
            Some("1798123456789-000099-recall-x"),
            None,
            None,
        )
        .expect_err("unknown id must fail");
        assert_eq!(err["code"], json!("not_found"), "{err}");
    }

    #[test]
    fn recall_gate_candidates_resolve_roster_name_to_live_address() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        recall_test_project(&proj, "sup-name");
        let live = vec![
            NormalizedTerminal {
                address: Some("t-sup-addr".to_string()),
                name: Some("sup-name".to_string()),
                ..Default::default()
            },
            NormalizedTerminal {
                address: Some("t-leader".to_string()),
                name: Some("leader".to_string()),
                ..Default::default()
            },
        ];
        assert_eq!(
            recall_gate_candidates(&proj, "supervisor", &live),
            vec!["sup-name".to_string(), "t-sup-addr".to_string()]
        );
        // hc_term already an address: single candidate.
        let proj_addr = dir.path().join("proj-addr");
        recall_test_project(&proj_addr, "t-sup-addr");
        assert_eq!(
            recall_gate_candidates(&proj_addr, "supervisor", &live),
            vec!["t-sup-addr".to_string()]
        );
    }

    #[test]
    fn recall_gate_clear_c1517_recheck_blockers_and_rotating() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        recall_test_project(&proj, "t-sup");
        let candidates = vec!["t-sup".to_string()];
        let gate = GateStateStore::with_lock_grace_ms(0);
        let phase = |gate: &GateStateStore| gate.list_snapshot()["panes"]["t-sup"]["phase"].clone();

        // No blockers -> clears manual_clear phase.
        gate.set_phase("t-sup", "manual_clear", 0);
        assert!(clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!(""));

        // Another manual_clear stash for this pane blocks clearing.
        recall_write_stash(&proj, "stash-block", "manual_clear", Some("t-sup"), Some("1798123456789-000003-recall-b"));
        gate.set_phase("t-sup", "manual_clear", 0);
        assert!(!clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!("manual_clear"));
        recall_remove_stash(&proj, "stash-block");

        // A non-terminal queued letter targeting this pane blocks clearing.
        recall_write_letter(&proj, "1798123456789-000004-recall-q", "queued", Some("t-sup"));
        assert!(!clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!("manual_clear"));
        recall_remove_letter(&proj, "1798123456789-000004-recall-q");

        // Rotating panes are never cleared even with no blockers.
        gate.set_rotating("t-sup", true);
        assert!(!clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!("manual_clear"));
        gate.set_rotating("t-sup", false);

        // Blockers bound to another pane do not block this pane.
        recall_write_stash(&proj, "stash-other", "manual_clear", Some("t-other"), Some("1798123456789-000005-recall-o"));
        recall_write_letter(&proj, "1798123456789-000006-recall-other", "queued", Some("t-other"));
        assert!(clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!(""));

        // A queued letter with no targetTerm still blocks (legacy empty-target rule).
        recall_write_letter(&proj, "1798123456789-000007-recall-open", "queued", None);
        gate.set_phase("t-sup", "manual_clear", 0);
        assert!(!clear_manual_clear_gate_after_recall(&gate, &proj, "supervisor", &candidates));
        assert_eq!(phase(&gate), json!("manual_clear"));
    }

    #[tokio::test]
    async fn c1738_rule4_decision_dismiss_auth_and_roster_checks() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "| 名字 | 职位 | 引擎 | hc 终端 |\n|---|---|---|---|\n| leader | leader | claude | t-lead |\n| ext-architect | architect | agy | ext-architect |\n| supervisor | supervisor | codex | t-sup |\n",
        )
        .unwrap();

        let sock = dir.path().join("core.sock");
        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({ "address": "t-lead", "name": "leader", "cwd": proj.to_string_lossy(), "state": "done" }),
                json!({ "address": "t-sup", "name": "supervisor", "cwd": proj.to_string_lossy(), "state": "done" }),
            ])
            .await;
        let empty_proc = dir.path().join("empty-proc");
        std::fs::create_dir_all(&empty_proc).unwrap();
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("CODINGHUB_CORE_SOCK".to_string(), sock.to_string_lossy().into_owned());
        env.insert("CODINGHUB_CORE_SEAT_STATE".to_string(), "0".to_string());
        env.insert("CODINGHUB_SUBCLI_PROC_ROOT".to_string(), empty_proc.to_string_lossy().into_owned());
        let seat_state = SeatStateManager::with_env(Arc::clone(&herdr), env.clone());
        let cfg = CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: dir.path().to_path_buf(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 15_000,
        };
        let server = CoreRpcServer::bind(cfg).await.unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move { server.serve().await });
        let latch_file = proj.join("work/runtime/decision-latch.json");

        // 1. supervisor trying to dismiss leader -> ROLE_FORBIDDEN, no latch file created
        let r_sup = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 1, "method": "decision.dismiss",
                "caller": { "hcTerminalId": "t-sup", "projectRoot": proj.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy(), "seat": "leader" }
            }),
        )
        .await;
        assert_eq!(r_sup["ok"], json!(false), "{r_sup}");
        assert_eq!(r_sup["error"]["code"], json!("ROLE_FORBIDDEN"), "{r_sup}");
        assert!(!latch_file.exists());

        // 2. non-existent seat or supervisor target -> ROLE_FORBIDDEN, no latch file created
        let r_missing = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 2, "method": "decision.dismiss",
                "params": { "projectRoot": proj.to_string_lossy(), "seat": "nobody" }
            }),
        )
        .await;
        assert_eq!(r_missing["ok"], json!(false), "{r_missing}");
        let r_non_eligible = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 3, "method": "decision.dismiss",
                "params": { "projectRoot": proj.to_string_lossy(), "seat": "supervisor" }
            }),
        )
        .await;
        assert_eq!(r_non_eligible["ok"], json!(false), "{r_non_eligible}");
        assert!(!latch_file.exists());

        // 3. human can dismiss ext-architect by position fallback ("architect") or name
        let r_arch = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 4, "method": "decision.dismiss",
                "params": { "projectRoot": proj.to_string_lossy(), "seat": "architect" }
            }),
        )
        .await;
        assert_eq!(r_arch["ok"], json!(true), "{r_arch}");
        assert_eq!(r_arch["result"]["seat"], json!("ext-architect"));

        // 4. leader can dismiss self
        let r_self = send_rpc_one(
            &sock,
            json!({
                "v": 1, "id": 5, "method": "decision.dismiss",
                "caller": { "hcTerminalId": "t-lead", "projectRoot": proj.to_string_lossy() },
                "params": { "projectRoot": proj.to_string_lossy(), "seat": "leader" }
            }),
        )
        .await;
        assert_eq!(r_self["ok"], json!(true), "{r_self}");
        assert_eq!(r_self["result"]["seat"], json!("leader"));

        let _ = shutdown.send(true);
        handle.await.unwrap().unwrap();
    }
}
