//! Bridge from `codinghub-ovisd` `HerdrTransport::call` to `ovis_herdr_adapter_core::answers::AdapterAnswers`
//! (which uses `ovis_herdr_layout::layout_ops` and strictly invokes ONLY real `hc-api.generated.ts` methods:
//! `hello`, `doc.get`, `doc.set`, `terminal.list`, `terminal.get`, `terminal.label`, `terminal.kill`,
//! `terminal.rm`, `terminal.run`, `terminal.read`, `terminal.keys`, `terminal.send`, `machine.exec`, `server.status`).

use crate::routes::{api_error, blocking_error_response};
use crate::state::{AppState, HerdrTransport};
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::Response;
use indexmap::IndexMap;
use ovis_herdr_adapter_core::answers::AdapterCore;
use ovis_herdr_adapter_core::protocol::{Reply, Request};
use ovis_herdr_adapter_core::traits::{
    AdapterDeps, AdapterHcClient, AdapterHelloInfo, AdapterOptions, Clock, DefaultIdGenerator,
    FsProbe, MachineExecResult, NoopProcessProbe, TerminalReadResult, WatchedPaint,
};
use ovis_herdr_core_proto::{
    encode_credit_payload, encode_frame, HcError, FRAME_CLOSE, FRAME_CREDIT, FRAME_DATA,
};
use ovis_herdr_env::env_traits::{current_env, SystemCommandRunner};
use ovis_herdr_env::worktrees::{git_dir_identity, real_path};
use ovis_herdr_layout::layout_ops::{DocValue, RunTerminalParams};
use ovis_herdr_layout::types::HcTerminal;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct RealClock;
impl Clock for RealClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

struct RealFsProbe;
impl FsProbe for RealFsProbe {
    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }

    fn home_dir(&self) -> String {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    }

    fn real_path(&self, path: &str) -> String {
        real_path(path)
    }

    fn git_dir_identity(&self, git_dir: &str) -> Option<String> {
        git_dir_identity(Path::new(git_dir))
    }
}

struct SyncHerdrBridge {
    herdr: Arc<dyn HerdrTransport>,
    rt: tokio::runtime::Handle,
}

impl SyncHerdrBridge {
    fn rpc(&self, method: &str, params: Value) -> Result<Value, HcError> {
        let herdr = self.herdr.clone();
        let m = method.to_string();
        self.rt
            .block_on(async move { herdr.call(&m, params).await })
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("not_found") || msg.contains("not found") {
                    HcError::reply("not_found", msg)
                } else if msg.contains("conflict") || msg.contains("version") {
                    HcError::reply("conflict", msg)
                } else {
                    HcError::reply("rpc_error", msg)
                }
            })
    }
}

impl AdapterHcClient for SyncHerdrBridge {
    fn hello(&self) -> Result<AdapterHelloInfo, HcError> {
        let val = self.rpc("hello", json!({}))?;
        serde_json::from_value(val)
            .map_err(|e| HcError::reply("invalid_reply", format!("hello decode: {e}")))
    }

    fn doc_get(&self, name: &str) -> Result<DocValue, HcError> {
        let val = self.rpc("doc.get", json!({ "name": name }))?;
        let version = val.get("version").and_then(Value::as_u64).unwrap_or(0);
        let value = val.get("value").cloned().filter(|v| !v.is_null());
        Ok(DocValue { value, version })
    }

    fn doc_set(&self, name: &str, value: &Value, version: u64) -> Result<(), HcError> {
        self.rpc(
            "doc.set",
            json!({ "name": name, "value": value, "version": version }),
        )?;
        Ok(())
    }

    fn terminal_list(&self, all: bool) -> Result<Vec<HcTerminal>, HcError> {
        let val = self.rpc("terminal.list", json!({ "all": all }))?;
        let arr = val
            .get("terminals")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(arr)
            .map_err(|e| HcError::reply("invalid_reply", format!("terminal.list decode: {e}")))
    }

    fn terminal_get(&self, terminal: &str) -> Result<HcTerminal, HcError> {
        let val = self.rpc("terminal.get", json!({ "terminal": terminal }))?;
        if val.is_null() {
            return Err(HcError::reply("not_found", format!("terminal {terminal} not found")));
        }
        serde_json::from_value(val)
            .map_err(|e| HcError::reply("invalid_reply", format!("terminal.get decode: {e}")))
    }

    fn terminal_label(
        &self,
        terminal: &str,
        labels: &IndexMap<String, String>,
    ) -> Result<(), HcError> {
        self.rpc(
            "terminal.label",
            json!({ "terminal": terminal, "labels": labels }),
        )?;
        Ok(())
    }

    fn terminal_kill(&self, terminal: &str) -> Result<(), HcError> {
        self.rpc("terminal.kill", json!({ "terminal": terminal }))?;
        Ok(())
    }

    fn terminal_rm(&self, terminal: &str) -> Result<(), HcError> {
        self.rpc("terminal.rm", json!({ "terminal": terminal }))?;
        Ok(())
    }

    fn terminal_run(&self, params: &RunTerminalParams) -> Result<String, HcError> {
        let mut body = Map::new();
        body.insert("keep".to_string(), Value::Bool(params.keep));
        if !params.labels.is_empty() {
            body.insert(
                "labels".to_string(),
                serde_json::to_value(&params.labels).unwrap_or_else(|_| json!({})),
            );
        }
        if let Some(ref cwd) = params.cwd {
            body.insert("cwd".to_string(), Value::String(cwd.clone()));
        }
        if let Some(ref env) = params.env {
            body.insert(
                "env".to_string(),
                serde_json::to_value(env).unwrap_or_else(|_| json!({})),
            );
        }
        let val = self.rpc("terminal.run", Value::Object(body))?;
        val.get("address")
            .or_else(|| val.get("terminal"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| HcError::reply("invalid_reply", "terminal.run missing address"))
    }

    fn terminal_read(&self, terminal: &str, lines: u64) -> Result<TerminalReadResult, HcError> {
        let val = self.rpc(
            "terminal.read",
            json!({ "terminal": terminal, "lines": lines }),
        )?;
        Ok(TerminalReadResult {
            text: val
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            complete: val.get("complete").and_then(Value::as_bool).unwrap_or(true),
        })
    }

    fn terminal_keys(&self, terminal: &str, keys: &[String]) -> Result<(), HcError> {
        self.rpc(
            "terminal.keys",
            json!({ "terminal": terminal, "keys": keys }),
        )?;
        Ok(())
    }

    fn terminal_send(
        &self,
        terminal: &str,
        text: &str,
        force: bool,
        _draft_hold_ms: u64,
    ) -> Result<(), HcError> {
        self.rpc(
            "terminal.send",
            json!({ "terminal": terminal, "text": text, "force": force }),
        )?;
        Ok(())
    }

    fn terminal_attach_write(
        &self,
        terminal: &str,
        _cols: u32,
        _rows: u32,
        bytes: &str,
        automatic: bool,
    ) -> Result<(), HcError> {
        let herdr = self.herdr.clone();
        let pane = terminal.to_string();
        let data = Bytes::copy_from_slice(bytes.as_bytes());
        self.rt
            .block_on(async move { herdr.write_pane_raw(&pane, data, automatic).await })
            .map_err(|e| HcError::reply("rpc_error", e.to_string()))
    }

    fn terminal_attach_paint(
        &self,
        terminal: &str,
        cols: u32,
        rows: u32,
        history: u32,
        timeout_ms: u64,
    ) -> Result<WatchedPaint, HcError> {
        let Some(socket_path) = self.herdr.socket_path() else {
            return Ok(WatchedPaint { paint: None, rows });
        };
        let pane = terminal.to_string();
        let watched = self.rt.block_on(fetch_paint_observe(
            &socket_path,
            &pane,
            cols,
            rows,
            history,
            timeout_ms,
        ));
        Ok(watched)
    }

    fn machine_exec(
        &self,
        argv: &[String],
        env: &IndexMap<String, String>,
        timeout_secs: u64,
    ) -> Result<MachineExecResult, HcError> {
        let val = self.rpc(
            "machine.exec",
            json!({ "argv": argv, "env": env, "timeout": timeout_secs }),
        )?;
        serde_json::from_value(val)
            .map_err(|e| HcError::reply("invalid_reply", format!("machine.exec decode: {e}")))
    }

    fn server_status(&self) -> Result<Value, HcError> {
        self.rpc("server.status", json!({}))
    }
}

fn contains_paint_end(bytes: &[u8]) -> bool {
    const END_H: &[u8] = b"\x1b[?9001h";
    const END_L: &[u8] = b"\x1b[?9001l";
    bytes.windows(END_H.len()).any(|w| w == END_H || w == END_L)
}

async fn fetch_paint_observe(
    socket_path: &Path,
    terminal: &str,
    cols: u32,
    rows: u32,
    history: u32,
    timeout_ms: u64,
) -> WatchedPaint {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let params = json!({
        "terminal": terminal,
        "cols": cols.max(1),
        "rows": rows.max(1),
        "history": history,
        "observe": true,
        "resize_notifications": false,
    });

    let crate::herdr_stream::OpenedFramedStream {
        channel,
        mut read_half,
        mut write_half,
        mut frame_reader,
        early_data,
        early_closed,
        initial_size,
        ..
    } = match tokio::time::timeout_at(
        deadline,
        crate::herdr_stream::connect_and_open_stream(socket_path, "terminal.attach", params),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        _ => return WatchedPaint { paint: None, rows },
    };

    let out_rows = initial_size.map(|(_, r)| u32::from(r)).unwrap_or(rows);
    let mut collected = Vec::<u8>::new();
    let mut found_end = false;
    let mut got_close = early_closed;

    for chunk in early_data {
        collected.extend_from_slice(&chunk);
        if contains_paint_end(&collected) {
            found_end = true;
            break;
        }
    }

    if !found_end && !got_close {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = match tokio::time::timeout_at(deadline, read_half.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            let fed = frame_reader.feed(&buf[..n]);
            let mut batch_credit: u32 = 0;
            for frame in fed.frames {
                if frame.channel != channel {
                    continue;
                }
                match frame.kind {
                    FRAME_DATA => {
                        batch_credit = batch_credit
                            .saturating_add(u32::try_from(frame.payload.len()).unwrap_or(0));
                        collected.extend_from_slice(&frame.payload);
                    }
                    FRAME_CLOSE => {
                        got_close = true;
                    }
                    _ => {}
                }
            }
            if batch_credit > 0 {
                let credit = encode_frame(
                    channel,
                    FRAME_CREDIT,
                    &encode_credit_payload(batch_credit),
                );
                let _ = write_half.write_all(&credit).await;
                let _ = write_half.flush().await;
            }
            if contains_paint_end(&collected) {
                found_end = true;
                break;
            }
            if got_close || fed.invalid.is_some() {
                break;
            }
        }
    }

    if !got_close {
        let close = encode_frame(channel, FRAME_CLOSE, &[]);
        let _ = write_half.write_all(&close).await;
        let _ = write_half.flush().await;
    }
    let _ = write_half.shutdown().await;

    if found_end {
        WatchedPaint {
            paint: Some(String::from_utf8_lossy(&collected).into_owned()),
            rows: out_rows,
        }
    } else {
        WatchedPaint { paint: None, rows }
    }
}

fn status_for_adapter_code(code: &str) -> StatusCode {
    match code {
        "unsupported"
        | "pane_not_found"
        | "tab_not_found"
        | "workspace_not_found"
        | "split_not_found"
        | "worktree_not_found"
        | "not_found" => StatusCode::NOT_FOUND,
        "invalid_params" | "invalid_layout" | "invalid_ratio" | "missing_pane_id" => {
            StatusCode::BAD_REQUEST
        }
        "conflict"
        | "layout_not_saved"
        | "pane_not_moved"
        | "workspace_group_close_required"
        | "not_a_repository"
        | "not_linked_worktree"
        | "worktree_dirty"
        | "dirty_worktree_requires_force"
        | "worktree_in_use"
        | "worktree_target_changed"
        | "worktree_other_core" => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Dispatch an adapter method (`workspace.*`, `tab.*`, `pane.*`, `layout.*`, `worktree.list`)
/// through `ovis_herdr_adapter_core::answers::AdapterAnswers`, backed by `BlockingPool`.
pub async fn call_adapter(
    state: &AppState,
    method: &str,
    params: Map<String, Value>,
) -> Result<Value, Response> {
    let herdr = state.herdr.clone();
    let rt = tokio::runtime::Handle::current();
    let method_owned = method.to_string();

    match state
        .blocking
        .run(move || {
            let bridge = SyncHerdrBridge { herdr, rt };
            let opts = AdapterOptions {
                other_machine: false,
                base_git_env: current_env(),
                ..AdapterOptions::default()
            };
            let mut answers = AdapterCore::new(opts);
            let clock = RealClock;
            let fs = RealFsProbe;
            let processes = NoopProcessProbe;
            let git_runner = SystemCommandRunner::new();
            let id_gen = DefaultIdGenerator;
            let deps = AdapterDeps {
                clock: &clock,
                fs: &fs,
                processes: &processes,
                git_runner: &git_runner,
                acp: None,
                opencode: None,
                id_gen: &id_gen,
            };
            let req = Request {
                id: "1".to_string(),
                method: method_owned,
                params,
            };
            answers.answer(&bridge, &deps, &req)
        })
        .await
    {
        Ok(Reply::Result { result }) => Ok(result),
        Ok(Reply::Error { error }) => {
            let status = status_for_adapter_code(&error.code);
            Err(api_error(status, &error.code, error.message))
        }
        Err(err) => Err(blocking_error_response(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{BoxFuture, HerdrEventStream, PtyAttachOpts, PtyStreamHandle};
    use ovis_herdr_adapter_core::protocol::painted_screen;
    use ovis_herdr_adapter_core::PAINT_CLEAR;
    use ovis_herdr_core_proto::{
        encode_frame, encode_frame_str, FrameReader, FRAME_AUTOMATIC_INPUT, FRAME_CLOSE,
        FRAME_DATA, FRAME_RESIZE, HC_GENERATION,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    #[derive(Debug, Default)]
    struct MockServerState {
        cols: u16,
        rows: u16,
        attach_params: Vec<Value>,
        received_input_bytes: Vec<u8>,
        received_resizes: Vec<(u16, u16)>,
        close_frames: usize,
        active_conns: usize,
        max_conns: usize,
    }

    struct MockSocketTransport {
        sock: PathBuf,
    }

    impl HerdrTransport for MockSocketTransport {
        fn call(&self, _method: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            Box::pin(async { anyhow::bail!("unexpected rpc") })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            Some(self.sock.clone())
        }

        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            Box::pin(async { anyhow::bail!("unused") })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { anyhow::bail!("unused") })
        }
    }

    fn test_tempdir() -> tempfile::TempDir {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/h1-test-tmp");
        std::fs::create_dir_all(&base).expect("create target temp base");
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        tempfile::Builder::new()
            .prefix("paint-")
            .tempdir_in(base)
            .expect("tempdir in target")
    }

    async fn spawn_mock_herdr_server(
        sock_path: PathBuf,
        state: Arc<Mutex<MockServerState>>,
        paint_payload: Option<Vec<u8>>,
        delay_ms: u64,
        disconnect_on_takeover: bool,
        viewer_alive: Arc<AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&sock_path).expect("bind mock herdr socket");
        let next_ch = Arc::new(AtomicUsize::new(1));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let st = Arc::clone(&state);
                let payload = paint_payload.clone();
                let next_ch = Arc::clone(&next_ch);
                let viewer_alive = Arc::clone(&viewer_alive);
                {
                    let mut g = st.lock().unwrap();
                    g.active_conns += 1;
                    if g.active_conns > g.max_conns {
                        g.max_conns = g.active_conns;
                    }
                }
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        st.lock().unwrap().active_conns -= 1;
                        return;
                    }
                    let hello_reply = format!(
                        "{}\n",
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "version": "0.1.23",
                                "generation": HC_GENERATION,
                                "methods": ["hello", "terminal.attach"],
                                "features": [],
                                "framed": true,
                                "core": { "id": "fake-core", "name": "sandbox" },
                            }
                        })
                    );
                    if write_half.write_all(hello_reply.as_bytes()).await.is_err() {
                        st.lock().unwrap().active_conns -= 1;
                        return;
                    }
                    let _ = write_half.flush().await;

                    let leftover = reader.buffer().to_vec();
                    let mut read_half = reader.into_inner();
                    let mut frame_reader = FrameReader::new();
                    let mut pending = leftover;
                    let mut buf = [0u8; 4096];
                    let mut my_ch: Option<u32> = None;

                    loop {
                        let chunk = if !pending.is_empty() {
                            std::mem::take(&mut pending)
                        } else {
                            match read_half.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf[..n].to_vec(),
                            }
                        };
                        let fed = frame_reader.feed(&chunk);
                        for frame in fed.frames {
                            if frame.channel == 0 && frame.kind == FRAME_DATA {
                                let msg: Value = match serde_json::from_slice(&frame.payload) {
                                    Ok(v) => v,
                                    Err(_) => continue,
                                };
                                if msg.get("method").and_then(Value::as_str)
                                    == Some("terminal.attach")
                                {
                                    let params = msg.get("params").cloned().unwrap_or(json!({}));
                                    let is_takeover = params
                                        .get("takeover")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let is_observe = params
                                        .get("observe")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    let (cols, rows) = {
                                        let mut g = st.lock().unwrap();
                                        g.attach_params.push(params.clone());
                                        if !is_observe {
                                            if let Some(c) = params
                                                .get("cols")
                                                .and_then(Value::as_u64)
                                                .and_then(|v| u16::try_from(v).ok())
                                            {
                                                g.cols = c;
                                            }
                                            if let Some(r) = params
                                                .get("rows")
                                                .and_then(Value::as_u64)
                                                .and_then(|v| u16::try_from(v).ok())
                                            {
                                                g.rows = r;
                                            }
                                        }
                                        if is_takeover && disconnect_on_takeover {
                                            viewer_alive.store(0, Ordering::SeqCst);
                                        }
                                        (g.cols, g.rows)
                                    };
                                    let ch = next_ch.fetch_add(1, Ordering::SeqCst) as u32;
                                    my_ch = Some(ch);
                                    let id = msg.get("id").cloned().unwrap_or(json!(2));
                                    let reply = json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "channel": ch,
                                            "cols": cols,
                                            "rows": rows,
                                        }
                                    })
                                    .to_string();
                                    let _ = write_half
                                        .write_all(&encode_frame_str(0, FRAME_DATA, &reply))
                                        .await;
                                    let _ = write_half.flush().await;
                                    if delay_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                    }
                                    if let Some(ref p) = payload {
                                        // Split across 2 chunks to test chunk-boundary handling
                                        let mid = p.len() / 2;
                                        let _ = write_half
                                            .write_all(&encode_frame(ch, FRAME_DATA, &p[..mid]))
                                            .await;
                                        let _ = write_half.flush().await;
                                        let _ = write_half
                                            .write_all(&encode_frame(ch, FRAME_DATA, &p[mid..]))
                                            .await;
                                        let _ = write_half.flush().await;
                                    }
                                }
                            } else if Some(frame.channel) == my_ch {
                                match frame.kind {
                                    FRAME_DATA | FRAME_AUTOMATIC_INPUT => {
                                        st.lock()
                                            .unwrap()
                                            .received_input_bytes
                                            .extend_from_slice(&frame.payload);
                                    }
                                    FRAME_RESIZE => {
                                        if frame.payload.len() >= 4 {
                                            let c = u16::from_le_bytes([
                                                frame.payload[0],
                                                frame.payload[1],
                                            ]);
                                            let r = u16::from_le_bytes([
                                                frame.payload[2],
                                                frame.payload[3],
                                            ]);
                                            st.lock().unwrap().received_resizes.push((c, r));
                                        }
                                    }
                                    FRAME_CLOSE => {
                                        st.lock().unwrap().close_frames += 1;
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    st.lock().unwrap().active_conns -= 1;
                });
            }
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_attach_paint_observes_preserves_dim_and_size_and_viewer() {
        let dir = test_tempdir();
        let sock = dir.path().join("herdr.sock");
        let state = Arc::new(Mutex::new(MockServerState {
            cols: 120,
            rows: 36,
            ..Default::default()
        }));
        let viewer_alive = Arc::new(AtomicUsize::new(1));
        let sample = format!("{PAINT_CLEAR}❯ \x1b[2mAsk anything...\x1b[0m\x1b[?9001h");
        let _srv = spawn_mock_herdr_server(
            sock.clone(),
            Arc::clone(&state),
            Some(sample.as_bytes().to_vec()),
            0,
            true,
            Arc::clone(&viewer_alive),
        )
        .await;

        let rt = tokio::runtime::Handle::current();
        let bridge_herdr: Arc<dyn HerdrTransport> = Arc::new(MockSocketTransport { sock });
        let t0 = Instant::now();
        let watched = tokio::task::spawn_blocking(move || {
            let bridge = SyncHerdrBridge {
                herdr: bridge_herdr,
                rt,
            };
            bridge.terminal_attach_paint("t-i500", 120, 36, 36, 1000)
        })
        .await
        .expect("join")
        .expect("terminal_attach_paint ok");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[I-500 bench] single terminal_attach_paint latency = {elapsed_ms:.2} ms");
        assert!(elapsed_ms < 1500.0, "must fit 1.5s reread budget");

        let paint = watched.paint.expect("must return Some(paint)");
        assert_eq!(watched.rows, 36);
        assert!(
            paint.contains("\x1b[2m"),
            "SGR dim sequence must be preserved: {paint:?}"
        );
        let screen = painted_screen(&paint, watched.rows as usize).expect("painted_screen");
        assert!(
            screen.contains("\x1b[2m"),
            "painted_screen must keep SGR dim: {screen:?}"
        );

        // Give server task a brief moment to record FRAME_CLOSE & decrement active_conns
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = state.lock().unwrap();
        assert_eq!(st.attach_params.len(), 1);
        assert_eq!(
            st.attach_params[0].get("observe").and_then(Value::as_bool),
            Some(true),
            "must send observe: true"
        );
        assert!(
            st.attach_params[0].get("takeover").is_none()
                || st.attach_params[0].get("takeover").and_then(Value::as_bool) == Some(false),
            "must NOT takeover existing viewer"
        );
        assert_eq!(st.cols, 120, "cols must not change");
        assert_eq!(st.rows, 36, "rows must not change");
        assert!(st.received_resizes.is_empty(), "must not send FRAME_RESIZE");
        assert!(
            st.received_input_bytes.is_empty(),
            "must not write input bytes"
        );
        assert_eq!(viewer_alive.load(Ordering::SeqCst), 1, "existing viewer must stay alive");
        assert_eq!(st.close_frames, 1, "must send graceful FRAME_CLOSE");
        assert_eq!(st.active_conns, 0, "must not leak connection");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminal_attach_paint_timeout_returns_none_and_closes_cleanly() {
        let dir = test_tempdir();
        let sock = dir.path().join("herdr-timeout.sock");
        let state = Arc::new(Mutex::new(MockServerState {
            cols: 80,
            rows: 24,
            ..Default::default()
        }));
        let viewer_alive = Arc::new(AtomicUsize::new(1));
        // Never send PAINT_END
        let _srv = spawn_mock_herdr_server(
            sock.clone(),
            Arc::clone(&state),
            Some(b"\x1b[H\x1b[2Jpartial without marker".to_vec()),
            0,
            true,
            Arc::clone(&viewer_alive),
        )
        .await;

        let rt = tokio::runtime::Handle::current();
        let bridge_herdr: Arc<dyn HerdrTransport> = Arc::new(MockSocketTransport { sock });
        let watched = tokio::task::spawn_blocking(move || {
            let bridge = SyncHerdrBridge {
                herdr: bridge_herdr,
                rt,
            };
            bridge.terminal_attach_paint("t-timeout", 80, 24, 0, 120)
        })
        .await
        .expect("join")
        .expect("timeout must not return Err");

        assert_eq!(watched.paint, None, "timeout must fall back to paint: None");
        assert_eq!(watched.rows, 24);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = state.lock().unwrap();
        assert_eq!(st.close_frames, 1, "timeout must still send FRAME_CLOSE");
        assert_eq!(st.active_conns, 0, "timeout must not leak connection");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn terminal_attach_paint_concurrent_reads_all_succeed() {
        let dir = test_tempdir();
        let sock = dir.path().join("herdr-concurrent.sock");
        let state = Arc::new(Mutex::new(MockServerState {
            cols: 100,
            rows: 30,
            ..Default::default()
        }));
        let viewer_alive = Arc::new(AtomicUsize::new(1));
        let sample = format!("{PAINT_CLEAR}hello \x1b[2mdim\x1b[0m\x1b[?9001l");
        let _srv = spawn_mock_herdr_server(
            sock.clone(),
            Arc::clone(&state),
            Some(sample.as_bytes().to_vec()),
            10,
            true,
            Arc::clone(&viewer_alive),
        )
        .await;

        let mut handles = Vec::new();
        for _ in 0..4 {
            let sock_c = sock.clone();
            let rt = tokio::runtime::Handle::current();
            handles.push(tokio::task::spawn_blocking(move || {
                let bridge = SyncHerdrBridge {
                    herdr: Arc::new(MockSocketTransport { sock: sock_c }),
                    rt,
                };
                bridge.terminal_attach_paint("t-conc", 100, 30, 30, 1000)
            }));
        }
        for h in handles {
            let w = h.await.expect("join").expect("ok");
            let p = w.paint.expect("concurrent read must return Some(paint)");
            assert!(p.contains("\x1b[2mdim\x1b[0m"));
            assert_eq!(w.rows, 30);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let st = state.lock().unwrap();
        assert_eq!(st.attach_params.len(), 4);
        assert_eq!(st.close_frames, 4);
        assert_eq!(st.active_conns, 0);
        assert_eq!(viewer_alive.load(Ordering::SeqCst), 1);
    }
}
