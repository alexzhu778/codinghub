use crate::auth::json_resp;
use crate::core_rpc::call_core_rpc;
use crate::static_dist::RespBody;
use bytes::{BufMut, Bytes, BytesMut};
use http::{Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

pub const WS_GATE_REFUSE_CODE: &str = "input_not_ready";
pub const WS_GATE_ROTATING_CODE: &str = "rotating";
pub const WS_GATE_READONLY_CODE: &str = "subcli_readonly";
pub const WS_GATE_SUBMIT_DROP_MESSAGE: &str = "邮局投递中，未发送，请稍后重发";
pub const WS_GATE_INPUT_PAUSE_MESSAGE: &str = "邮局投递中，输入暂停";
pub const WS_GATE_ROTATING_MESSAGE: &str = "会话新生中，暂拒输入";
pub const WS_GATE_ROTATING_SUBMIT_MESSAGE: &str = "会话新生中，未发送，请稍后重发";
pub const WS_GATE_READONLY_MESSAGE: &str = "只读 · subcli 任务窗格不接收输入";
pub const WS_GATE_READONLY_SUBMIT_MESSAGE: &str = "只读 · subcli 任务窗格不接收输入，文字已保留";
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const HTTP_BODY_LIMIT: usize = 1024 * 1024;
pub const DEFAULT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);
pub const REPORT_THROTTLE: Duration = Duration::from_millis(200);

const GUARDED_HTTP_PATHS: &[&str] = &[
    "/api/pane/input", "/api/pane/keys", "/api/pane/prompt",
    "/api/pane/prompt/answer", "/_portal/api/pane/keys",
];
const LOCK_BLOCKED_WS_TYPES: &[&str] = &["input", "keys", "insert", "secret", "submit", "pending-action", "notice-answer"];
const WATCH_BLOCKED_WS_TYPES: &[&str] = &[
    "input", "keys", "insert", "secret", "submit", "pending-action",
    "take-over", "resize", "release-size", "browser-control", "browser-input",
    "notice-answer", "browser-take", "browser-release", "browser-open", "browser-close",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneLock {
    pub epoch: u64,
    pub reason: String,
    pub rotating: bool,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct WsGateConfig {
    pub core_sock: PathBuf,
    pub heartbeat_timeout: Duration,
    pub report_throttle: Duration,
}

impl WsGateConfig {
    pub fn new(core_sock: PathBuf) -> Self {
        Self { core_sock, heartbeat_timeout: DEFAULT_HEARTBEAT_TIMEOUT, report_throttle: REPORT_THROTTLE }
    }
}

#[derive(Default)]
struct GateState {
    locks: HashMap<String, PaneLock>,
    waiters: HashMap<String, HashSet<u64>>,
    conns: HashMap<u64, mpsc::UnboundedSender<String>>,
    last_human_report: HashMap<String, Instant>,
    next_epoch: u64,
}

pub struct WsGate {
    cfg: WsGateConfig,
    state: Mutex<GateState>,
    next_conn_id: AtomicU64,
}

impl WsGate {
    pub fn new(cfg: WsGateConfig) -> Arc<Self> {
        Arc::new(Self { cfg, state: Mutex::new(GateState::default()), next_conn_id: AtomicU64::new(1) })
    }

    pub fn is_guarded_http_path(pathname: &str) -> bool { GUARDED_HTTP_PATHS.contains(&pathname) }
    pub fn get_lock(&self, pane_id: &str) -> Option<PaneLock> { self.state.lock().unwrap().locks.get(pane_id).cloned() }
    pub fn lock_count(&self) -> usize { self.state.lock().unwrap().locks.len() }

    pub fn spawn_core_subscriber(self: &Arc<Self>, shutdown_rx: watch::Receiver<bool>) {
        let gate = Arc::clone(self);
        tokio::spawn(async move { gate.run_core_loop(shutdown_rx).await; });
    }

    async fn run_core_loop(self: Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let mut backoff_ms: u64 = 0;
        loop {
            if *shutdown_rx.borrow() { break; }
            if backoff_ms > 0 {
                tokio::select! {
                    _ = shutdown_rx.changed() => if *shutdown_rx.borrow() { break; },
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
            }
            let connected = self.run_core_session(&mut shutdown_rx).await;
            self.unlock_all_on_disconnect();
            if *shutdown_rx.borrow() { break; }
            backoff_ms = if connected { 0 } else if backoff_ms == 0 { 50 } else { (backoff_ms * 2).min(1000) };
        }
    }

    async fn run_core_session(&self, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
        let Ok(stream) = UnixStream::connect(&self.cfg.core_sock).await else { return false };
        let (reader, mut writer) = stream.into_split();
        let sub = "{\"v\":1,\"id\":1,\"method\":\"gate.events.subscribe\",\"params\":{}}\n";
        if writer.write_all(sub.as_bytes()).await.is_err() || writer.flush().await.is_err() { return false; }

        let (mut lines, mut buf) = (BufReader::new(reader), String::new());
        let (mut subscribed, mut snapshot_pending, mut buffered) = (false, false, Vec::new());

        loop {
            buf.clear();
            let read_res = tokio::select! {
                _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { return subscribed; } continue; }
                r = tokio::time::timeout(self.cfg.heartbeat_timeout, lines.read_line(&mut buf)) => r,
            };
            match read_res {
                Ok(Ok(n)) if n > 0 => {}
                Ok(Ok(_)) => { debug!("gate core stream EOF"); return subscribed; }
                Ok(Err(e)) => { debug!(error = %e, "gate core read error"); return subscribed; }
                Err(_) => { warn!("gate core heartbeat timeout; disconnecting"); return subscribed; }
            }
            let Ok(val) = serde_json::from_str::<Value>(buf.trim()) else { continue };

            if let Some(id_num) = val.get("id").and_then(Value::as_u64) {
                if id_num == 1 && val.get("ok").and_then(Value::as_bool) == Some(true) {
                    subscribed = true;
                    snapshot_pending = true;
                    let req = "{\"v\":1,\"id\":2,\"method\":\"gate.list\",\"params\":{}}\n";
                    if writer.write_all(req.as_bytes()).await.is_err() || writer.flush().await.is_err() { return true; }
                    continue;
                }
                if id_num == 2 {
                    if val.get("ok").and_then(Value::as_bool) == Some(true) && let Some(res) = val.get("result") {
                        self.replace_locks_from_value(res);
                    }
                    snapshot_pending = false;
                    for ev in buffered.drain(..) { self.apply_gate_event(&ev); }
                    continue;
                }
            }
            match val.get("method").or_else(|| val.get("event")).and_then(Value::as_str).unwrap_or("") {
                "gate.heartbeat" => {}
                "gate.snapshot" => self.replace_locks_from_value(val.get("params").unwrap_or(&val)),
                "gate.event" if snapshot_pending => buffered.push(val),
                "gate.event" => self.apply_gate_event(&val),
                _ => {}
            }
        }
    }

    pub fn replace_locks_from_value(&self, val: &Value) {
        let mut next = HashMap::new();
        let panes = val.get("panes").or_else(|| val.pointer("/snapshot/panes")).or_else(|| val.get("locks")).unwrap_or(val);
        if let Some(obj) = panes.as_object() {
            for (k, v) in obj { if let Some(l) = parse_lock_entry(v) { next.insert(k.clone(), l); } }
        } else if let Some(arr) = panes.as_array() {
            for v in arr {
                if let Some(k) = v.get("pane_id").or_else(|| v.get("paneId")).and_then(Value::as_str)
                    && let Some(l) = parse_lock_entry(v)
                { next.insert(k.to_string(), l); }
            }
        }
        let mut st = self.state.lock().unwrap();
        let unlocked: Vec<String> = st.locks.keys().filter(|k| !next.contains_key(*k)).cloned().collect();
        st.locks = next;
        notify_unlocked(&mut st, &unlocked);
    }

    pub fn apply_gate_event(&self, val: &Value) {
        let p = val.get("params").unwrap_or(val);
        let Some(pane_id) = extract_pane_id(p) else { return };
        let ev_type = p.get("type").and_then(Value::as_str).unwrap_or("");
        let phase = p.get("phase").and_then(Value::as_str).unwrap_or("");
        let is_unlock = ev_type == "unlock"
            || matches!(phase, "unlocked" | "idle" | "open")
            || p.get("locked").and_then(Value::as_bool) == Some(false);

        let mut st = self.state.lock().unwrap();
        if is_unlock {
            st.locks.remove(&pane_id);
            notify_unlocked(&mut st, &[pane_id]);
            return;
        }
        let reason = p.get("reason").and_then(Value::as_str)
            .unwrap_or(if phase == "rotating" { "rotating" } else { "mail_delivering" }).to_string();
        let rotating = p.get("rotating").and_then(Value::as_bool).unwrap_or(false) || phase == "rotating" || reason == "rotating";
        let read_only = p.get("read_only").or_else(|| p.get("readOnly")).and_then(Value::as_bool).unwrap_or(false) || reason == "subcli_readonly";
        let epoch = p.get("epoch").and_then(Value::as_u64).unwrap_or_else(|| { st.next_epoch += 1; st.next_epoch });
        st.locks.insert(pane_id, PaneLock { epoch, reason, rotating, read_only });
    }

    pub fn unlock_all_on_disconnect(&self) {
        let mut st = self.state.lock().unwrap();
        let mut panes: Vec<String> = st.locks.keys().cloned().collect();
        st.locks.clear();
        for k in st.waiters.keys() { if !panes.contains(k) { panes.push(k.clone()); } }
        notify_unlocked(&mut st, &panes);
    }

    pub fn report_human_input(&self, pane_id: &str) {
        if pane_id.is_empty() { return; }
        {
            let mut st = self.state.lock().unwrap();
            if st.last_human_report.get(pane_id).is_some_and(|t| t.elapsed() < self.cfg.report_throttle) { return; }
            st.last_human_report.insert(pane_id.to_string(), Instant::now());
        }
        let (sock, pid) = (self.cfg.core_sock.clone(), pane_id.to_string());
        tokio::spawn(async move {
            let _ = call_core_rpc(&sock, "gate.reportHumanInput", json!({ "pane_id": pid }), Duration::from_secs(2)).await;
        });
    }

    /// Reads body up to 1 MiB, checks pane lock, and returns exact original bytes when allowed.
    pub async fn http_guard_body(&self, mut body: Incoming, fallback_pane: Option<&str>) -> Result<Bytes, Response<RespBody>> {
        let mut buf = BytesMut::new();
        let read_res = tokio::time::timeout(crate::proxy::BODY_READ_TIMEOUT, async {
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|_| json_resp(StatusCode::BAD_REQUEST, json!({"error":"读取请求体失败","code":"invalid_body"}), &[]))?;
                if let Some(data) = frame.data_ref() {
                    if buf.len() + data.len() > HTTP_BODY_LIMIT {
                        return Err(json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({"error":"请求体超过 1 MiB 限制","code":"payload_too_large"}), &[]));
                    }
                    buf.extend_from_slice(data);
                }
            }
            Ok(())
        }).await;
        match read_res {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return Err(resp),
            Err(_) => return Err(json_resp(StatusCode::REQUEST_TIMEOUT, json!({"error":"读取请求体超时","code":"body_read_timeout"}), &[])),
        }
        let bytes = buf.freeze();
        let pane_id = if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            let mut vals: Vec<&str> = Vec::new();
            for k in ["pane_id", "paneId", "pane", "id"] {
                if let Some(s) = v.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    vals.push(s);
                }
            }
            if let Some(fb) = fallback_pane.map(str::trim).filter(|s| !s.is_empty()) {
                vals.push(fb);
            }
            if vals.len() > 1 && !vals.iter().all(|s| *s == vals[0]) {
                return Err(json_resp(StatusCode::BAD_REQUEST, json!({"error":"pane 参数冲突","code":"conflicting_pane_id"}), &[]));
            }
            vals.first().map(|s| (*s).to_string())
        } else {
            fallback_pane.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
        };
        if let Some(pid) = pane_id {
            let resolved = call_core_rpc(&self.cfg.core_sock, "hc.get", json!({"terminal": pid}), Duration::from_secs(2))
                .await
                .and_then(|v| v.pointer("/terminal/address").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from));
            let Some(canonical) = resolved else {
                return Err(json_resp(StatusCode::NOT_FOUND, json!({"error":"无法解析目标终端编号","code":"pane_lookup_failed","pane_id":pid}), &[]));
            };
            if let Some(lock) = self.get_lock(&canonical) {
                let (code, msg) = if lock.read_only { (WS_GATE_READONLY_CODE, WS_GATE_READONLY_MESSAGE) }
                    else if lock.rotating { (WS_GATE_ROTATING_CODE, WS_GATE_ROTATING_MESSAGE) }
                    else { ("mail_delivering", WS_GATE_INPUT_PAUSE_MESSAGE) };
                return Err(json_resp(StatusCode::LOCKED, json!({"error":msg,"code":code,"pane_id":canonical}), &[]));
            }
        }
        Ok(bytes)
    }

    fn register_conn(&self) -> (u64, mpsc::UnboundedReceiver<String>) {
        let id = self.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.state.lock().unwrap().conns.insert(id, tx);
        (id, rx)
    }

    fn unregister_conn(&self, id: u64) {
        let mut st = self.state.lock().unwrap();
        st.conns.remove(&id);
        for set in st.waiters.values_mut() { set.remove(&id); }
        st.waiters.retain(|_, s| !s.is_empty());
    }

    fn get_lock_and_record_waiter(
        &self,
        conn_id: u64,
        pane_id: &str,
        last_notified_epoch: Option<u64>,
    ) -> Option<PaneLock> {
        let mut st = self.state.lock().unwrap();
        let lock = st.locks.get(pane_id).cloned()?;
        if !lock.read_only && last_notified_epoch != Some(lock.epoch) {
            st.waiters.entry(pane_id.to_string()).or_default().insert(conn_id);
        }
        Some(lock)
    }

    pub async fn relay_websocket<C, U>(
        self: Arc<Self>,
        client: C,
        upstream: U,
        is_watch: bool,
        default_pane: Option<String>,
        shutdown_rx: watch::Receiver<bool>,
    ) where
        C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        U: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.relay_websocket_with_device(client, upstream, is_watch, default_pane, shutdown_rx, None).await;
    }

    pub async fn relay_websocket_with_device<C, U>(
        self: Arc<Self>,
        client: C,
        upstream: U,
        is_watch: bool,
        default_pane: Option<String>,
        mut shutdown_rx: watch::Receiver<bool>,
        revoked_watch: Option<(String, tokio::sync::broadcast::Receiver<String>)>,
    ) where
        C: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        U: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (conn_id, mut notify_rx) = self.register_conn();
        let ((mut c_read, mut c_write), (mut u_read, mut u_write)) = (tokio::io::split(client), tokio::io::split(upstream));
        let (inject_tx, mut inject_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let (gate_c2u, inject_c2u) = (Arc::clone(&self), inject_tx.clone());
        let c2u = tokio::spawn(async move {
            let mut notified_epochs: HashMap<String, u64> = HashMap::new();
            let mut addr_cache: HashMap<String, String> = HashMap::new();
            let (mut frag_op, mut frag_payload, mut frag_raw): (Option<u8>, Vec<u8>, Vec<u8>) = (None, Vec::new(), Vec::new());

            loop {
                let frame = match read_ws_frame(&mut c_read, MAX_PAYLOAD_BYTES, true).await {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(_) => { let _ = inject_c2u.send(encode_ws_frame(0x8, &1002u16.to_be_bytes())); break; }
                };
                if frame.opcode >= 0x8 {
                    if u_write.write_all(&frame.raw).await.is_err() || frame.opcode == 0x8 { break; }
                    continue;
                }
                let (opcode, payload, raw) = if frame.fin && frag_op.is_none() {
                    (frame.opcode, frame.payload, frame.raw)
                } else {
                    if (frame.opcode != 0 && frag_op.is_some()) || (frame.opcode == 0 && frag_op.is_none()) {
                        let _ = inject_c2u.send(encode_ws_frame(0x8, &1002u16.to_be_bytes()));
                        break;
                    }
                    if frame.opcode != 0 { frag_op = Some(frame.opcode); }
                    if frag_payload.len() + frame.payload.len() > MAX_PAYLOAD_BYTES {
                        let _ = inject_c2u.send(encode_ws_frame(0x8, &1009u16.to_be_bytes()));
                        break;
                    }
                    frag_payload.extend_from_slice(&frame.payload);
                    frag_raw.extend_from_slice(&frame.raw);
                    if !frame.fin { continue; }
                    (frag_op.take().unwrap(), std::mem::take(&mut frag_payload), std::mem::take(&mut frag_raw))
                };

                if opcode == 0x1 || opcode == 0x2 {
                    let parsed = std::str::from_utf8(&payload)
                        .ok()
                        .and_then(|text| serde_json::from_str::<Value>(text).ok())
                        .filter(|v| v.is_object());
                    let Some(val) = parsed else {
                        let err = json!({"type":"error","code":"invalid_frame","message":"WebSocket 帧必须是合法 UTF-8 JSON 对象"});
                        let _ = inject_c2u.send(encode_ws_frame(0x1, err.to_string().as_bytes()));
                        continue;
                    };
                    let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                    let pane_id = if msg_type == "notice-answer" {
                        extract_pane_id(&val)
                    } else {
                        extract_pane_id(&val).or_else(|| default_pane.clone())
                    };
                    let resolved_pane = if let Some(ref pid) = pane_id {
                        if let Some(cached) = addr_cache.get(pid) {
                            Some(cached.clone())
                        } else {
                            let resolved = call_core_rpc(&gate_c2u.cfg.core_sock, "hc.get", json!({"terminal": pid}), Duration::from_millis(500))
                                .await
                                .and_then(|v| v.pointer("/terminal/address").and_then(Value::as_str).map(String::from))
                                .unwrap_or_else(|| pid.clone());
                            addr_cache.insert(pid.clone(), resolved.clone());
                            Some(resolved)
                        }
                    } else {
                        None
                    };

                    if is_watch && is_watch_blocked(&val, msg_type) {
                        let mut err = json!({"type":"error","code":"read_only","message":"只读角色无权执行写操作"});
                        if let Some(ref pid) = resolved_pane { err["pane_id"] = json!(pid); }
                        let _ = inject_c2u.send(encode_ws_frame(0x1, err.to_string().as_bytes()));
                        continue;
                    }
                    if LOCK_BLOCKED_WS_TYPES.contains(&msg_type) && !(msg_type == "input" && is_terminal_auto_reply(&val)) {
                        if let Some(ref pid) = resolved_pane
                            && let Some(lock) = gate_c2u.get_lock_and_record_waiter(conn_id, pid, notified_epochs.get(pid).copied())
                        {
                            if notified_epochs.get(pid).copied() != Some(lock.epoch) {
                                notified_epochs.insert(pid.clone(), lock.epoch);
                                let (code, msg) = lock_error_tuple(&lock, msg_type == "submit");
                                let err = json!({"type":"error","code":code,"pane_id":pid,"message":msg});
                                let _ = inject_c2u.send(encode_ws_frame(0x1, err.to_string().as_bytes()));
                            }
                            continue;
                        }
                        if matches!(msg_type, "input" | "keys" | "insert") && let Some(ref pid) = resolved_pane {
                            gate_c2u.report_human_input(pid);
                        }
                    }
                }
                if u_write.write_all(&raw).await.is_err() { break; }
            }
            let _ = u_write.shutdown().await;
        });

        let u2c = tokio::spawn(async move {
            let (mut raw_mode, mut tmp) = (false, vec![0u8; 8192]);
            loop {
                tokio::select! {
                    biased;
                    Some(msg) = inject_rx.recv() => { if c_write.write_all(&msg).await.is_err() { break; } }
                    Some(pid) = notify_rx.recv() => {
                        let f = encode_ws_frame(0x1, json!({"type":"input-ready","pane_id":pid}).to_string().as_bytes());
                        if c_write.write_all(&f).await.is_err() { break; }
                    }
                    res = async {
                        if raw_mode { u_read.read(&mut tmp).await.map(|n| (n, None)) }
                        else {
                            match read_ws_frame(&mut u_read, MAX_PAYLOAD_BYTES, false).await {
                                Ok(Some(f)) => Ok((f.raw.len(), Some(f.raw))),
                                Ok(None) => Ok((0, None)),
                                Err(raw_bytes) => { raw_mode = true; Ok((raw_bytes.len(), Some(raw_bytes))) }
                            }
                        }
                    } => match res {
                        Ok((0, _)) | Err(_) => break,
                        Ok((n, None)) => if c_write.write_all(&tmp[..n]).await.is_err() { break; },
                        Ok((_, Some(b))) => if c_write.write_all(&b).await.is_err() { break; },
                    }
                }
            }
            let _ = c_write.shutdown().await;
        });

        let c2u_abort = c2u.abort_handle();
        let u2c_abort = u2c.abort_handle();
        tokio::select! {
            _ = c2u => {}
            _ = u2c => {}
            _ = shutdown_rx.changed() => {}
            _ = wait_revoked_opt(revoked_watch) => {}
        }
        c2u_abort.abort();
        u2c_abort.abort();
        self.unregister_conn(conn_id);
    }
}

pub async fn wait_device_revoked(mut rx: tokio::sync::broadcast::Receiver<String>, target_id: &str) {
    loop {
        match rx.recv().await {
            Ok(id) if id == target_id => return,
            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

async fn wait_revoked_opt(revoked_watch: Option<(String, tokio::sync::broadcast::Receiver<String>)>) {
    match revoked_watch {
        Some((id, rx)) => wait_device_revoked(rx, &id).await,
        None => std::future::pending::<()>().await,
    }
}

fn lock_error_tuple(lock: &PaneLock, is_submit: bool) -> (&'static str, &'static str) {
    if lock.read_only {
        (WS_GATE_READONLY_CODE, if is_submit { WS_GATE_READONLY_SUBMIT_MESSAGE } else { WS_GATE_READONLY_MESSAGE })
    } else if lock.rotating {
        (WS_GATE_ROTATING_CODE, if is_submit { WS_GATE_ROTATING_SUBMIT_MESSAGE } else { WS_GATE_ROTATING_MESSAGE })
    } else {
        (WS_GATE_REFUSE_CODE, if is_submit { WS_GATE_SUBMIT_DROP_MESSAGE } else { WS_GATE_INPUT_PAUSE_MESSAGE })
    }
}

fn parse_lock_entry(entry: &Value) -> Option<PaneLock> {
    let phase = entry.get("phase").and_then(Value::as_str).unwrap_or("");
    let reason = entry.get("reason").and_then(Value::as_str)
        .unwrap_or(if phase == "rotating" { "rotating" } else { "mail_delivering" }).to_string();
    let rotating = entry.get("rotating").and_then(Value::as_bool).unwrap_or(false) || phase == "rotating" || reason == "rotating";
    let read_only = entry.get("read_only").or_else(|| entry.get("readOnly")).and_then(Value::as_bool).unwrap_or(false) || reason == "subcli_readonly";
    let active = match entry.get("locked").and_then(Value::as_bool) {
        Some(b) => b || rotating || read_only,
        None => matches!(phase, "locked" | "delivering" | "rotating" | "holding") || rotating || read_only || entry.get("until").and_then(Value::as_i64).is_some(),
    };
    active.then(|| PaneLock { epoch: entry.get("epoch").and_then(Value::as_u64).unwrap_or(1), reason, rotating, read_only })
}

fn notify_unlocked(st: &mut GateState, panes: &[String]) {
    for pane_id in panes {
        if let Some(waiters) = st.waiters.remove(pane_id) {
            for cid in waiters { if let Some(tx) = st.conns.get(&cid) { let _ = tx.send(pane_id.clone()); } }
        }
    }
}

pub fn extract_pane_id(val: &Value) -> Option<String> {
    if val.get("type").and_then(Value::as_str) == Some("notice-answer") {
        return val
            .pointer("/answer/pane_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
    }
    val.get("pane_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn is_watch_blocked(val: &Value, msg_type: &str) -> bool {
    WATCH_BLOCKED_WS_TYPES.contains(&msg_type)
        || (msg_type == "role" && val.get("mode").and_then(Value::as_str) != Some("observe"))
}

pub fn is_terminal_auto_reply(val: &Value) -> bool {
    if val.get("automatic").and_then(Value::as_bool) != Some(true) || val.get("stop").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(b) = val.get("text").or_else(|| val.get("data")).and_then(Value::as_str).map(str::as_bytes) else { return false };
    if b.len() < 3 || b[0] != 0x1b { return false; }
    match b[1] {
        b'[' => (0x40..=0x7e).contains(b.last().unwrap()) && b[2..b.len() - 1].iter().all(|&c| (0x20..=0x3f).contains(&c)),
        b']' | b'P' => b.ends_with(&[0x07]) || (b.len() >= 4 && b.ends_with(&[0x1b, b'\\'])),
        _ => false,
    }
}

struct WsFrame { fin: bool, opcode: u8, payload: Vec<u8>, raw: Vec<u8> }

async fn read_ws_frame<R: AsyncRead + Unpin>(r: &mut R, max_payload: usize, strict: bool) -> Result<Option<WsFrame>, Vec<u8>> {
    let mut hdr = [0u8; 2];
    match r.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return if strict { Err(Vec::new()) } else { Ok(None) },
    }
    let mut raw = hdr.to_vec();
    let (fin, opcode) = ((hdr[0] & 0x80) != 0, hdr[0] & 0x0f);
    if hdr[0] & 0x70 != 0 || !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) { return Err(raw); }
    let (masked, len_code) = ((hdr[1] & 0x80) != 0, hdr[1] & 0x7f);
    let payload_len: usize = match len_code {
        0..=125 => len_code as usize,
        126 => {
            let mut ext = [0u8; 2];
            if r.read_exact(&mut ext).await.is_err() { return Err(raw); }
            raw.extend_from_slice(&ext);
            u16::from_be_bytes(ext) as usize
        }
        _ => {
            let mut ext = [0u8; 8];
            if r.read_exact(&mut ext).await.is_err() { return Err(raw); }
            raw.extend_from_slice(&ext);
            let n = u64::from_be_bytes(ext);
            if n > max_payload as u64 { return Err(raw); }
            n as usize
        }
    };
    if payload_len > max_payload || (strict && opcode >= 0x8 && (!fin || payload_len > 125)) { return Err(raw); }
    let mask = if masked {
        let mut m = [0u8; 4];
        if r.read_exact(&mut m).await.is_err() { return Err(raw); }
        raw.extend_from_slice(&m);
        Some(m)
    } else { None };
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        if r.read_exact(&mut payload).await.is_err() { return Err(raw); }
        raw.extend_from_slice(&payload);
    }
    if let Some(m) = mask { for (i, b) in payload.iter_mut().enumerate() { *b ^= m[i & 3]; } }
    Ok(Some(WsFrame { fin, opcode, payload, raw }))
}

pub fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = BytesMut::with_capacity(10 + payload.len());
    out.put_u8(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len <= 125 { out.put_u8(len as u8); }
    else if len <= 65535 { out.put_u8(126); out.put_u16(len as u16); }
    else { out.put_u8(127); out.put_u64(len as u64); }
    out.put_slice(payload);
    out.to_vec()
}

#[cfg(test)]
mod i542_tests {
    use super::*;

    #[test]
    fn get_lock_and_record_waiter_is_atomic_and_delivers_unlock() {
        let gate = WsGate::new(WsGateConfig {
            core_sock: PathBuf::from("/tmp/no-core-i542.sock"),
            heartbeat_timeout: Duration::from_secs(5),
            report_throttle: Duration::from_millis(200),
        });
        let (conn_id, mut rx) = gate.register_conn();
        gate.apply_gate_event(&json!({ "type": "lock", "pane_id": "t1", "epoch": 1, "reason": "mail_delivering" }));

        let lock = gate.get_lock_and_record_waiter(conn_id, "t1", None).expect("expected active lock");
        assert_eq!(lock.epoch, 1);
        assert!(gate.state.lock().unwrap().waiters.get("t1").is_some_and(|s| s.contains(&conn_id)));

        // Already notified for this epoch: must not re-add after removal.
        gate.state.lock().unwrap().waiters.clear();
        assert!(gate.get_lock_and_record_waiter(conn_id, "t1", Some(1)).is_some());
        assert!(!gate.state.lock().unwrap().waiters.contains_key("t1"));

        // Re-register atomically then unlock -> input-ready delivered.
        assert!(gate.get_lock_and_record_waiter(conn_id, "t1", None).is_some());
        gate.apply_gate_event(&json!({ "type": "unlock", "pane_id": "t1" }));
        assert_eq!(rx.try_recv().ok().as_deref(), Some("t1"));

        // Once unlocked, no dangling waiter is recorded.
        assert!(gate.get_lock_and_record_waiter(conn_id, "t1", None).is_none());
        assert!(!gate.state.lock().unwrap().waiters.contains_key("t1"));
    }
}
