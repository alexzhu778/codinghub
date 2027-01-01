//! Regression and integration tests for I-424: reliable Codex session-to-terminal binding.

use super::*;
use crate::codex_binding::{
    classify_rollout_file, decide_codex_binding, decide_codex_binding_with_evidence,
    extract_private_app_server_unix_socket, query_private_app_server_loaded_threads,
    select_terminal_session_label, try_pop_ws_frame, AppServerQueryError, CodexBindingCache,
    CodexBindingEvidence, CodexBindingOutcome, CodexEvidenceSource, CodexCandidate,
    RolloutClassification, TerminalSessionLabel, CODEX_LIVE_SESSION_LABEL,
    LOADED_THREADS_CACHE_TTL, PRIVATE_APP_SERVER_TIMEOUT,
};
use crate::session_hub::{ConversationQuery, SessionHub};
use crate::state::{
    BackendConfig, BlockingPool, HerdrEventStream, HerdrTransport, PtyAttachOpts, PtyStreamHandle,
};
use axum::http::StatusCode;
use futures_core::future::BoxFuture;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

const SID_A: &str = "019d9424-aaaa-7000-8000-000000000001";
const SID_B: &str = "019d9424-bbbb-7000-8000-000000000002";
const SID_HIST: &str = "019d9424-cccc-7000-8000-000000000003";

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rollout_path_for(codex_home: &Path, sid: &str, stamp: &str) -> PathBuf {
    let dir = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("20");
    fs::create_dir_all(&dir).expect("create codex sessions dir");
    dir.join(format!("rollout-2026-12-20T{stamp}-{sid}.jsonl"))
}

fn write_rollout_with_turns(
    codex_home: &Path,
    sid: &str,
    stamp: &str,
    cwd: &str,
    user_text: &str,
    assistant_text: &str,
) -> PathBuf {
    let path = rollout_path_for(codex_home, sid, stamp);
    let lines = [
        json!({
            "timestamp": format!("2026-12-20T{stamp}.000Z"),
            "type": "session_meta",
            "payload": {
                "id": sid,
                "cwd": cwd,
                "originator": "codex_cli_rs",
                "cli_version": "0.118.0",
                "source": "cli",
                "thread_source": "user"
            }
        }),
        json!({
            "timestamp": format!("2026-12-20T{stamp}.100Z"),
            "type": "turn_context",
            "payload": {
                "model": "gpt-6.3-astra",
                "effort": "medium"
            }
        }),
        json!({
            "timestamp": format!("2026-12-20T{stamp}.200Z"),
            "type": "event_msg",
            "payload": {
                "type": "user_message",
                "message": user_text
            }
        }),
        json!({
            "timestamp": format!("2026-12-20T{stamp}.300Z"),
            "type": "event_msg",
            "payload": {
                "type": "agent_message",
                "message": assistant_text
            }
        }),
    ];
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(&line).unwrap());
        body.push('\n');
    }
    fs::write(&path, body).expect("write rollout file");
    path
}

fn write_subagent_rollout(
    codex_home: &Path,
    sid: &str,
    stamp: &str,
    cwd: &str,
    extra_payload: Value,
) -> PathBuf {
    let path = rollout_path_for(codex_home, sid, stamp);
    let mut payload = json!({
        "id": sid,
        "cwd": cwd,
        "source": "cli",
        "thread_source": "user"
    });
    if let (Some(dst), Some(src)) = (payload.as_object_mut(), extra_payload.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let line = json!({
        "timestamp": format!("2026-12-20T{stamp}.000Z"),
        "type": "session_meta",
        "payload": payload
    });
    fs::write(&path, format!("{}\n", serde_json::to_string(&line).unwrap()))
        .expect("write subagent rollout");
    path
}

fn spawn_codex_process(home: &Path, codex_home: &Path, open_rollouts: &[&Path]) -> (ChildGuard, u64) {
    let py_code = r#"
import os, sys, time
fds = [open(p, 'r') for p in sys.argv[1:]]
sys.stdout.write("READY\n")
sys.stdout.flush()
time.sleep(30)
"#;
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
        .arg(py_code)
        .env("HOME", home)
        .env("CODEX_HOME", codex_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for p in open_rollouts {
        cmd.arg(p);
    }
    let mut child = cmd.spawn().expect("spawn mock codex process");
    let pid = u64::from(child.id());
    let mut buf = [0u8; 6];
    let _ = child.stdout.as_mut().unwrap().read_exact(&mut buf);
    (ChildGuard(child), pid)
}

fn make_private_socket(tmp: &Path, label: &str) -> PathBuf {
    let dir = tmp.join(format!("codex-pane-{label}"));
    fs::create_dir_all(&dir).expect("create private socket dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    dir.join("codex.sock")
}

#[derive(Clone)]
enum ThreadReadMock {
    Thread(Value),
    StaleNotLoaded,
    RpcError,
    Hang,
}

#[derive(Clone)]
enum MockAppServerMode {
    Normal(Vec<String>),
    LoadedWithReads {
        loaded: Vec<String>,
        reads: HashMap<String, ThreadReadMock>,
    },
    InitializeError,
    Drip,
}

struct MockAppServer {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    thread_read_calls: Arc<Mutex<Vec<Value>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockAppServer {
    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn thread_read_calls(&self) -> Vec<Value> {
        self.thread_read_calls.lock().unwrap().clone()
    }
}

impl Drop for MockAppServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn ws_encode_server_text_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x81);
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    frame
}

fn ws_read_client_text_frame(stream: &mut std::os::unix::net::UnixStream) -> Option<String> {
    let mut h = [0u8; 2];
    stream.read_exact(&mut h).ok()?;
    let masked = (h[1] & 0x80) != 0;
    let mut len = (h[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    String::from_utf8(payload).ok()
}

fn spawn_mock_private_app_server(sock_path: PathBuf, loaded_threads: Vec<String>) -> MockAppServer {
    spawn_mock_private_app_server_mode(sock_path, MockAppServerMode::Normal(loaded_threads))
}

fn spawn_mock_private_app_server_mode(
    sock_path: PathBuf,
    mode: MockAppServerMode,
) -> MockAppServer {
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent).expect("create mock socket parent");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind mock codex.sock");
    listener
        .set_nonblocking(false)
        .expect("blocking listener");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_bg = Arc::clone(&connections);
    let thread_read_calls = Arc::new(Mutex::new(Vec::new()));
    let thread_read_calls_bg = Arc::clone(&thread_read_calls);
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_bg.load(Ordering::SeqCst) {
                break;
            }
            connections_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = Vec::new();
            let mut b = [0u8; 1];
            while req_buf.len() < 8192 {
                if stream.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                req_buf.push(b[0]);
                if req_buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let req_text = String::from_utf8_lossy(&req_buf);
            let mut ws_key = String::new();
            for line in req_text.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("sec-websocket-key")
                {
                    ws_key = v.trim().to_string();
                }
            }
            if ws_key.is_empty() {
                continue;
            }
            let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: mock-accept\r\n\r\n";
            if stream.write_all(resp.as_bytes()).is_err() {
                continue;
            }
            if matches!(mode, MockAppServerMode::Drip) {
                // Drip a partial WebSocket frame byte-by-byte to exercise total deadlines.
                let bytes = [0x81u8, 0x7e, 0x02, 0x00];
                let mut idx = 0usize;
                while !stop_bg.load(Ordering::SeqCst) {
                    if stream.write_all(&[bytes[idx % bytes.len()]]).is_err() {
                        break;
                    }
                    idx += 1;
                    thread::sleep(Duration::from_millis(30));
                }
                continue;
            }
            for _ in 0..16 {
                let Some(msg) = ws_read_client_text_frame(&mut stream) else {
                    break;
                };
                let Ok(val) = serde_json::from_str::<Value>(&msg) else {
                    continue;
                };
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                let id = val.get("id").cloned();
                if method == "initialize" {
                    if matches!(mode, MockAppServerMode::InitializeError) {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap_or(json!(1)),
                            "error": { "code": -32000, "message": "mock initialize failure" }
                        });
                        let _ = stream.write_all(&ws_encode_server_text_frame(
                            reply.to_string().as_bytes(),
                        ));
                        break;
                    }
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap_or(json!(1)),
                        "result": { "userAgent": "codex-app-server-mock" }
                    });
                    let _ = stream.write_all(&ws_encode_server_text_frame(
                        reply.to_string().as_bytes(),
                    ));
                } else if method == "thread/loaded/list" {
                    let loaded = match &mode {
                        MockAppServerMode::Normal(v) => v.clone(),
                        MockAppServerMode::LoadedWithReads { loaded, .. } => loaded.clone(),
                        MockAppServerMode::InitializeError | MockAppServerMode::Drip => Vec::new(),
                    };
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap_or(json!(2)),
                        "result": { "data": loaded }
                    });
                    let _ = stream.write_all(&ws_encode_server_text_frame(
                        reply.to_string().as_bytes(),
                    ));
                } else if method == "thread/read" {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    thread_read_calls_bg.lock().unwrap().push(params.clone());
                    let thread_id = params
                        .get("threadId")
                        .or_else(|| params.get("thread_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let read = match &mode {
                        MockAppServerMode::LoadedWithReads { reads, .. } => {
                            reads.get(&thread_id).cloned()
                        }
                        _ => None,
                    };
                    match read {
                        Some(ThreadReadMock::Thread(thread)) => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap_or(json!(3)),
                                "result": { "thread": thread }
                            });
                            let _ = stream.write_all(&ws_encode_server_text_frame(
                                reply.to_string().as_bytes(),
                            ));
                        }
                        Some(ThreadReadMock::StaleNotLoaded) => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap_or(json!(3)),
                                "error": {
                                    "code": -32600,
                                    "message": format!("thread not loaded: {thread_id}")
                                }
                            });
                            let _ = stream.write_all(&ws_encode_server_text_frame(
                                reply.to_string().as_bytes(),
                            ));
                        }
                        Some(ThreadReadMock::RpcError) => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap_or(json!(3)),
                                "error": { "code": -32000, "message": "mock thread/read failure" }
                            });
                            let _ = stream.write_all(&ws_encode_server_text_frame(
                                reply.to_string().as_bytes(),
                            ));
                        }
                        Some(ThreadReadMock::Hang) => {}
                        None => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap_or(json!(3)),
                                "error": { "code": -32000, "message": "unknown mock thread" }
                            });
                            let _ = stream.write_all(&ws_encode_server_text_frame(
                                reply.to_string().as_bytes(),
                            ));
                        }
                    }
                }
            }
        }
    });
    MockAppServer {
        sock_path,
        stop,
        connections,
        thread_read_calls,
        handle: Some(handle),
    }
}

struct MockHerdr {
    terminals: Mutex<Value>,
    screen_text: Mutex<String>,
    label_calls: Mutex<Vec<Value>>,
    read_calls: Mutex<usize>,
    read_failures_remaining: Mutex<usize>,
    label_gate_target: Mutex<Option<String>>,
    label_gate_entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    label_gate_release_flag: AtomicBool,
    label_gate_notify: tokio::sync::Notify,
}

impl MockHerdr {
    fn new(terminals: Value, screen_text: &str) -> Arc<Self> {
        Arc::new(Self {
            terminals: Mutex::new(terminals),
            screen_text: Mutex::new(screen_text.to_string()),
            label_calls: Mutex::new(Vec::new()),
            read_calls: Mutex::new(0),
            read_failures_remaining: Mutex::new(0),
            label_gate_target: Mutex::new(None),
            label_gate_entered: Mutex::new(None),
            label_gate_release_flag: AtomicBool::new(false),
            label_gate_notify: tokio::sync::Notify::new(),
        })
    }

    fn label_calls(&self) -> Vec<Value> {
        self.label_calls.lock().unwrap().clone()
    }

    fn read_call_count(&self) -> usize {
        *self.read_calls.lock().unwrap()
    }

    fn fail_next_reads(&self, count: usize) {
        *self.read_failures_remaining.lock().unwrap() = count;
    }

    fn arm_label_gate(&self, sid: &str) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.label_gate_release_flag.store(false, Ordering::SeqCst);
        *self.label_gate_target.lock().unwrap() = Some(sid.to_string());
        *self.label_gate_entered.lock().unwrap() = Some(tx);
        rx
    }

    fn release_label_gate(&self) {
        self.label_gate_release_flag.store(true, Ordering::SeqCst);
        self.label_gate_notify.notify_one();
    }

    fn terminal_label(&self, pane_id: &str, key: &str) -> Option<String> {
        let guard = self.terminals.lock().unwrap();
        guard
            .get("terminals")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|t| {
                    t.get("address").and_then(Value::as_str) == Some(pane_id)
                })
            })
            .and_then(|t| t.get("labels"))
            .and_then(|l| l.get(key))
            .and_then(Value::as_str)
            .map(ToString::to_string)
    }
}

impl HerdrTransport for MockHerdr {
    fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let method = method.to_string();
        Box::pin(async move {
            match method.as_str() {
                "terminal.list" => Ok(self.terminals.lock().unwrap().clone()),
                "terminal.read" => {
                    *self.read_calls.lock().unwrap() += 1;
                    let mut failures = self.read_failures_remaining.lock().unwrap();
                    if *failures > 0 {
                        *failures -= 1;
                        return Err(anyhow::anyhow!("mock terminal.read failure"));
                    }
                    drop(failures);
                    Ok(json!({ "text": self.screen_text.lock().unwrap().clone() }))
                }
                "terminal.label" => {
                    let target_sid = self
                        .label_gate_target
                        .lock()
                        .unwrap()
                        .clone();
                    let param_sid = params
                        .get("labels")
                        .and_then(|l| l.get(CODEX_LIVE_SESSION_LABEL))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if target_sid.is_some() && target_sid == param_sid {
                        if let Some(tx) = self.label_gate_entered.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        while !self.label_gate_release_flag.load(Ordering::SeqCst) {
                            self.label_gate_notify.notified().await;
                        }
                    }
                    self.label_calls.lock().unwrap().push(params.clone());
                    let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                    let mut guard = self.terminals.lock().unwrap();
                    if let Some(arr) = guard.get_mut("terminals").and_then(Value::as_array_mut)
                        && let Some(term) = arr
                            .iter_mut()
                            .find(|t| t.get("address").and_then(Value::as_str) == Some(addr))
                        && let (Some(dst), Some(src)) = (
                            term.get_mut("labels").and_then(Value::as_object_mut),
                            params.get("labels").and_then(Value::as_object),
                        )
                    {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                other => Err(anyhow::anyhow!("unexpected herdr rpc: {other}")),
            }
        })
    }

    fn socket_path(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/tmp/i424-mock-herdr.sock"))
    }

    fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
        Box::pin(async { Err(anyhow::anyhow!("not implemented in mock")) })
    }

    fn attach_pane(
        &self,
        _pane_id: &str,
        _opts: PtyAttachOpts,
    ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
        Box::pin(async { Err(anyhow::anyhow!("not implemented in mock")) })
    }
}

fn make_hub(herdr: Arc<MockHerdr>, base: &Path) -> Arc<SessionHub> {
    let cfg = Arc::new(BackendConfig {
        version: "0.1.0-test".to_string(),
        boot_id: "i424-test".to_string(),
        unix_socket: base.join("ovisd.sock"),
        runtime_dir: base.join("runtime"),
        state_dir: base.join("state"),
        approvals_dir: base.join("approvals"),
        ovis_seed_dir: None,
        herdr_socket: Some(base.join("herdr.sock")),
        herdr_config_path: None,
    });
    let pool = BlockingPool::new(4, Duration::from_secs(5));
    SessionHub::new(cfg, herdr, pool)
}

fn codex_terminal_json(
    pane_id: &str,
    cwd: &str,
    pid: u64,
    argv: &[&str],
    labels: Value,
) -> Value {
    json!({
        "address": pane_id,
        "workspace_id": "ws-1",
        "tab_id": format!("tab-{pane_id}"),
        "focused": true,
        "cwd": cwd,
        "agent": "codex",
        "pid": pid,
        "labels": labels,
        "foreground": {
            "pid": pid,
            "name": "codex",
            "cwd": cwd,
            "argv": argv,
        }
    })
}

fn screen_for(user_text: &str, assistant_text: &str) -> String {
    format!("› {user_text}\n• {assistant_text}\n")
}

fn rollout_body_reply(reply: &Value) -> String {
    reply.to_string()
}

#[tokio::test]
async fn i424_same_cwd_second_terminal_resolves_via_private_app_server_and_writes_label() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("same-repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let _rollout_a = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "first terminal prompt alpha",
        "first terminal reply alpha with enough distinct details for transcript matching",
    );
    let _rollout_b = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "second terminal prompt beta",
        "second terminal reply beta with enough distinct details for transcript matching",
    );

    let sock_a = make_private_socket(tmp.path(), "a");
    let sock_b = make_private_socket(tmp.path(), "b");
    let _srv_a = spawn_mock_private_app_server(sock_a.clone(), vec![SID_A.to_string()]);
    let _srv_b = spawn_mock_private_app_server(sock_b.clone(), vec![SID_B.to_string()]);

    let (_child_a, pid_a) = spawn_codex_process(&home, &codex_home, &[]);
    let (_child_b, pid_b) = spawn_codex_process(&home, &codex_home, &[]);

    let ep_a = format!("unix://{}", sock_a.display());
    let ep_b = format!("unix://{}", sock_b.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-a",
                &ws_str,
                pid_a,
                &["codex", "--remote", &ep_a],
                json!({ "agent_panel.session_id": SID_A }),
            ),
            codex_terminal_json(
                "pane-b",
                &ws_str,
                pid_b,
                &["codex", "--remote", &ep_b],
                json!({}),
            ),
        ]
    });

    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());

    // Pane B has NO label and shares cwd with Pane A, yet resolves immediately via its private socket.
    let reply = hub
        .conversation_get("pane-b", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    let body_text = rollout_body_reply(&body);
    assert!(
        body_text.contains("second terminal reply beta"),
        "pane-b must render SID_B, got: {body_text}"
    );
    assert!(
        !body_text.contains("first terminal reply alpha"),
        "pane-b must never crosstalk to pane-a"
    );

    // Proven session ID must be written to `herdr.agent_session` (NOT `agent_panel.session_id`).
    let label_calls = herdr.label_calls();
    assert_eq!(label_calls.len(), 1, "expected 1 terminal.label call");
    assert_eq!(label_calls[0]["terminal"], "pane-b");
    assert_eq!(label_calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
    assert!(label_calls[0]["labels"].get("agent_panel.session_id").is_none());
    assert_eq!(herdr.read_call_count(), 0, "unique proof must not call terminal.read");

    // Second request is idempotent: `herdr.agent_session` already matches SID_B -> no redundant write.
    let reply2 = hub
        .conversation_get("pane-b", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply2.status, StatusCode::OK);
    assert_eq!(herdr.label_calls().len(), 1, "must not rewrite unchanged label");
}

#[tokio::test]
async fn i424_manual_new_and_switch_back_to_history_update_label_via_screen() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let history_text = "historical answer explaining four-level paging and TLB shootdown synchronization across multiple CPU cores";
    let new_text = "fresh session answer covering cancellation safety, pinned futures, and avoiding dropped channel messages";
    let _r_old = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "historical question about kernel page tables",
        history_text,
    );
    let _r_new = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-05-00",
        &ws_str,
        "fresh session question about tokio select macros",
        new_text,
    );

    let sock = make_private_socket(tmp.path(), "switch");
    // Private app-server keeps both threads loaded after `/new` or switching back to history.
    let _srv = spawn_mock_private_app_server(
        sock.clone(),
        vec![SID_A.to_string(), SID_B.to_string()],
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());

    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-switch",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({
                    "agent_panel.session_id": SID_A,
                    "herdr.agent_session": SID_A
                }),
            )
        ]
    });

    // 1) After `/new` + first turn, terminal screen shows SID_B's text.
    let screen_new = screen_for(
        "fresh session question about tokio select macros",
        new_text,
    );
    let herdr = MockHerdr::new(terminals, &screen_new);
    let hub = make_hub(Arc::clone(&herdr), tmp.path());

    let reply = hub
        .conversation_get("pane-switch", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("cancellation safety"));
    assert_eq!(herdr.read_call_count(), 1, "must fetch terminal.read once for disambiguation");
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
    // `agent_panel.session_id` must remain untouched for rotation/mail/roster.
    assert!(calls[0]["labels"].get("agent_panel.session_id").is_none());

    // 2) User switches back to historical session SID_A; screen now shows SID_A's text.
    *herdr.screen_text.lock().unwrap() = screen_for(
        "historical question about kernel page tables",
        history_text,
    );
    hub.clear_codex_screen_cache("pane-switch");
    let reply_hist = hub
        .conversation_get("pane-switch", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply_hist.status, StatusCode::OK);
    let body_hist: Value = serde_json::from_slice(&reply_hist.body).unwrap();
    assert_eq!(body_hist["source"], "codex-transcript");
    assert!(body_hist.to_string().contains("four-level paging"));
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["labels"][CODEX_LIVE_SESSION_LABEL], SID_A);

    // 3) User runs `/new` and has not sent a turn yet -> unused Codex start screen -> fail-closed!
    *herdr.screen_text.lock().unwrap() =
        "OpenAI Codex (v0.118.0)\nmodel: gpt-6.3-astra\ndirectory: /tmp/repo\n› Ask Codex to do anything\n".to_string();
    hub.clear_codex_screen_cache("pane-switch");
    let reply_unused = hub
        .conversation_get("pane-switch", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply_unused.status, StatusCode::OK);
    let body_unused: Value = serde_json::from_slice(&reply_unused.body).unwrap();
    assert_eq!(
        body_unused["source"], "scrollback",
        "unused /new start screen must fail closed instead of staying stuck on old session"
    );
    assert_eq!(
        herdr.label_calls().len(),
        2,
        "fail-closed unused start screen must not write any label"
    );
}

#[tokio::test]
async fn i424_conflicting_evidence_fails_closed_without_writing_label() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let rollout_a = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "session alpha prompt",
        "session alpha reply unique alpha details",
    );
    let _rollout_b = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "session beta prompt",
        "session beta reply unique beta details",
    );

    // Process holds open rollout fd for SID_A, while private app-server reports ONLY SID_B.
    let sock = make_private_socket(tmp.path(), "conflict");
    let _srv = spawn_mock_private_app_server(sock.clone(), vec![SID_B.to_string()]);
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&rollout_a]);
    let ep = format!("unix://{}", sock.display());

    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-conflict",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });

    // Screen does not match either session -> MUST fail closed and NEVER write a label.
    let herdr = MockHerdr::new(terminals, "unrelated terminal output\n");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());

    let reply = hub
        .conversation_get("pane-conflict", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body["source"], "scrollback",
        "conflicting live evidence must fail closed to scrollback"
    );
    assert!(
        herdr.label_calls().is_empty(),
        "conflicting live evidence must never write terminal.label"
    );
}

#[tokio::test]
async fn i424_legacy_agent_panel_label_remains_compatible_and_ws_remote_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();

    let _rollout_hist = write_rollout_with_turns(
        &codex_home,
        SID_HIST,
        "09-00-00",
        &ws_str,
        "legacy labeled prompt",
        "legacy labeled reply",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);

    // `ws://` shared remote must be ignored by private app-server extractor.
    assert_eq!(
        extract_private_app_server_unix_socket(&[
            "codex".to_string(),
            "--remote".to_string(),
            "ws://127.0.0.1:9999".to_string(),
        ]),
        None
    );
    assert_eq!(
        extract_private_app_server_unix_socket(&[
            "codex".to_string(),
            "--remote=unix:///tmp/codex-pane-abc/codex.sock".to_string(),
        ]),
        Some(PathBuf::from("/tmp/codex-pane-abc/codex.sock"))
    );
    assert_eq!(
        extract_private_app_server_unix_socket(&[
            "codex".to_string(),
            "--remote".to_string(),
            "unix://relative/codex.sock".to_string(),
        ]),
        None
    );

    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-legacy",
                &ws_str,
                pid,
                &["codex", "--remote", "ws://127.0.0.1:9999"],
                json!({ "agent_panel.session_id": SID_HIST }),
            )
        ]
    });

    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());

    let reply = hub
        .conversation_get("pane-legacy", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("legacy labeled reply"));
    assert!(
        herdr.label_calls().is_empty(),
        "legacy label fallback without new live proof must not mutate labels"
    );
}

#[test]
fn i424_decide_codex_binding_agreement_and_conflict_matrix() {
    let tmp = tempfile::tempdir().unwrap();
    let ch = tmp.path().join(".codex");
    let p_a = write_rollout_with_turns(&ch, SID_A, "10-00-00", "/tmp/ws", "u-a", "a-a");
    let p_b = write_rollout_with_turns(&ch, SID_B, "10-01-00", "/tmp/ws", "u-b", "a-b");

    let c_a = CodexCandidate {
        session_id: SID_A.to_string(),
        rollout_path: p_a,
        codex_home: ch.clone(),
    };
    let c_b = CodexCandidate {
        session_id: SID_B.to_string(),
        rollout_path: p_b,
        codex_home: ch,
    };

    // Agreement between open fd and private app-server -> Proven.
    match decide_codex_binding(
        std::slice::from_ref(&c_a),
        std::slice::from_ref(&c_a),
        None,
    ) {
        CodexBindingOutcome::Proven(p) => {
            assert_eq!(p.session_id, SID_A);
            assert_eq!(p.source, CodexEvidenceSource::PrivateAppServerUniqueThread);
        }
        other => panic!("expected Proven, got {other:?}"),
    }

    // Conflict without screen -> Ambiguous(needs_screen = true).
    assert_eq!(
        decide_codex_binding(
            std::slice::from_ref(&c_a),
            std::slice::from_ref(&c_b),
            None
        ),
        CodexBindingOutcome::Ambiguous {
            reason: "conflicting_live_evidence",
            needs_screen: true,
        }
    );

    // Unresolved live evidence must fail closed instead of downgrading to remaining candidate.
    let unresolved = CodexBindingEvidence {
        open_candidates: vec![c_a.clone()],
        app_server_candidates: vec![],
        unresolved_open: 0,
        unresolved_app_server: 1,
    };
    assert_eq!(
        decide_codex_binding_with_evidence(&unresolved, Some("anything")),
        CodexBindingOutcome::Ambiguous {
            reason: "unresolved_live_evidence",
            needs_screen: false,
        }
    );
}

#[tokio::test]
async fn i424_h1_conflicting_labels_fail_closed_and_single_labels_remain_compatible() {
    let term_conflict = json!({
        "labels": {
            "herdr.agent_session": SID_A,
            "agent_panel.session_id": SID_B
        }
    });
    assert_eq!(
        select_terminal_session_label(term_conflict.get("labels").and_then(Value::as_object)),
        TerminalSessionLabel::Conflict
    );
    assert!(extract_agent_session(&term_conflict, Some("codex")).is_none());

    let term_single_herdr = json!({
        "labels": { "herdr.agent_session": SID_A }
    });
    assert_eq!(
        extract_agent_session(&term_single_herdr, Some("codex"))
            .map(|s| s.value)
            .as_deref(),
        Some(SID_A)
    );
    let term_single_legacy = json!({
        "labels": { "agent_panel.session_id": SID_B }
    });
    assert_eq!(
        extract_agent_session(&term_single_legacy, Some("codex"))
            .map(|s| s.value)
            .as_deref(),
        Some(SID_B)
    );
    let term_same = json!({
        "labels": {
            "herdr.agent_session": SID_A,
            "agent_panel.session_id": SID_A
        }
    });
    assert_eq!(
        extract_agent_session(&term_same, Some("codex"))
            .map(|s| s.value)
            .as_deref(),
        Some(SID_A)
    );

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "conflict old prompt",
        "conflict old reply with sufficient unique alpha content words",
    );
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "conflict new prompt",
        "conflict new reply with sufficient unique beta content words",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-conflict-labels",
                &ws_str,
                pid,
                &["codex"],
                json!({
                    "herdr.agent_session": SID_A,
                    "agent_panel.session_id": SID_B
                }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-conflict-labels", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_h1_live_proof_overrides_conflicting_labels_and_updates_label() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "old prompt",
        "old alpha reply with enough words for transcript binding checks",
    );
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "new prompt",
        "new beta reply with enough words for transcript binding checks",
    );
    let _rc = write_rollout_with_turns(
        &codex_home,
        SID_HIST,
        "10-02-00",
        &ws_str,
        "live prompt",
        "live gamma reply with enough words for transcript binding checks",
    );
    let sock = make_private_socket(tmp.path(), "h1live");
    let _srv = spawn_mock_private_app_server(sock.clone(), vec![SID_HIST.to_string()]);
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-h1-live",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({
                    "herdr.agent_session": SID_A,
                    "agent_panel.session_id": SID_B
                }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-h1-live", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("live gamma reply"));
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_HIST);
}

#[tokio::test]
async fn i424_h2_unresolved_loaded_thread_fails_closed_and_hides_old_session() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "old prompt",
        "old alpha reply with detailed words that must never be displayed",
    );
    let sock = make_private_socket(tmp.path(), "h2");
    // Loaded list has old A plus new B whose rollout file does not exist yet.
    let _srv = spawn_mock_private_app_server(
        sock.clone(),
        vec![SID_A.to_string(), SID_B.to_string()],
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-h2",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({
                    "agent_panel.session_id": SID_A,
                    "herdr.agent_session": SID_A
                }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, &screen_for(
        "old prompt",
        "old alpha reply with detailed words that must never be displayed",
    ));
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-h2", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert!(!body.to_string().contains("old alpha reply"));
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_h2_unresolved_open_fd_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "prompt",
        "alpha reply with enough content text for matching",
    );
    // Hold an open fd on a malformed rollout with no valid session_meta header.
    let malformed = rollout_path_for(&codex_home, SID_B, "10-02-00");
    fs::write(&malformed, "{\"type\":\"event_msg\"}\n").unwrap();
    let sock = make_private_socket(tmp.path(), "h2fd");
    let _srv = spawn_mock_private_app_server(sock.clone(), vec![SID_A.to_string()]);
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&malformed]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-h2fd",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({ "agent_panel.session_id": SID_A }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-h2fd", &ConversationQuery::default(), None)
        .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_h3_legacy_single_fd_conflict_fails_closed_without_screen_and_resolves_with_screen() {
    // Subcase 1: single live fd B vs old label A, screen empty -> fail-closed, no label write.
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let _ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "old prompt",
            "old alpha reply with enough words to be recognizable across transcripts",
        );
        let rb = write_rollout_with_turns(
            &codex_home,
            SID_B,
            "10-01-00",
            &ws_str,
            "new prompt",
            "new beta reply with enough words to be recognizable across transcripts and uniquely matched on the visible screen",
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&rb]);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    "pane-h3-empty",
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(terminals, "");
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get("pane-h3-empty", &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "scrollback");
        assert!(!body.to_string().contains("old alpha reply"));
        assert!(herdr.label_calls().is_empty());
    }

    // Subcase 2: same conflict with screen matching live B -> Proven B + label write.
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let _ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "old prompt",
            "old alpha reply with enough words to be recognizable across transcripts",
        );
        let rb = write_rollout_with_turns(
            &codex_home,
            SID_B,
            "10-01-00",
            &ws_str,
            "new prompt",
            "new beta reply with enough words to be recognizable across transcripts and uniquely matched on the visible screen",
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&rb]);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    "pane-h3-screen",
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(
            terminals,
            &screen_for(
                "new prompt",
                "new beta reply with enough words to be recognizable across transcripts and uniquely matched on the visible screen",
            ),
        );
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get("pane-h3-screen", &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "codex-transcript");
        assert!(body.to_string().contains("new beta reply"));
        let calls = herdr.label_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
    }

    // Subcase 3: unique live fd equals the old label sid -> legacy resolution stays compatible.
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "old prompt",
            "old alpha reply with enough words to be recognizable across transcripts",
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&ra]);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    "pane-h3-equal",
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(terminals, "");
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get("pane-h3-equal", &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "codex-transcript");
        assert!(body.to_string().contains("old alpha reply"));
        assert!(herdr.label_calls().is_empty());
    }
}

#[tokio::test]
async fn i424_h3_legacy_multi_fd_screen_unmatched_or_unused_fails_closed() {
    for (screen, pane_id) in [
        ("unrelated terminal output\n", "pane-h3-multi-unmatched"),
        (
            "OpenAI Codex (v0.118.0)\nmodel: gpt-6.3-astra\ndirectory: /tmp/repo\n› Ask Codex to do anything\n",
            "pane-h3-multi-unused",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "prompt alpha",
            "alpha reply with enough content words for matching logic",
        );
        let rb = write_rollout_with_turns(
            &codex_home,
            SID_B,
            "10-01-00",
            &ws_str,
            "prompt beta",
            "beta reply with enough content words for matching logic",
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&ra, &rb]);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    pane_id,
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(terminals, screen);
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get(pane_id, &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "scrollback", "case {pane_id}");
        assert!(herdr.label_calls().is_empty(), "case {pane_id}");
    }

    // Screen uniquely matching one live fd proves that session and writes the live label.
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "prompt alpha",
            "alpha reply with enough content words for matching logic and unique screen binding",
        );
        let rb = write_rollout_with_turns(
            &codex_home,
            SID_B,
            "10-01-00",
            &ws_str,
            "prompt beta",
            "beta reply with enough content words for matching logic and unique screen binding",
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&ra, &rb]);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    "pane-h3-multi-match",
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(
            terminals,
            &screen_for(
                "prompt beta",
                "beta reply with enough content words for matching logic and unique screen binding",
            ),
        );
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get("pane-h3-multi-match", &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "codex-transcript");
        assert!(body.to_string().contains("beta reply"));
        let calls = herdr.label_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
    }
}

#[tokio::test]
async fn i424_h4_private_socket_failures_empty_and_no_live_evidence_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "old prompt",
        "old alpha reply with enough words that should never be shown",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);

    let sock_missing = make_private_socket(tmp.path(), "h4missing");
    let sock_rpc = make_private_socket(tmp.path(), "h4rpc");
    let _srv_rpc =
        spawn_mock_private_app_server_mode(sock_rpc.clone(), MockAppServerMode::InitializeError);
    let sock_empty = make_private_socket(tmp.path(), "h4empty");
    let _srv_empty = spawn_mock_private_app_server(sock_empty.clone(), Vec::new());

    let ep_missing = format!("unix://{}", sock_missing.display());
    let ep_rpc = format!("unix://{}", sock_rpc.display());
    let ep_empty = format!("unix://{}", sock_empty.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-h4-missing",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_missing],
                json!({ "agent_panel.session_id": SID_A }),
            ),
            codex_terminal_json(
                "pane-h4-rpc",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_rpc],
                json!({ "agent_panel.session_id": SID_A }),
            ),
            codex_terminal_json(
                "pane-h4-empty",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_empty],
                json!({ "agent_panel.session_id": SID_A }),
            ),
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    for pane in ["pane-h4-missing", "pane-h4-rpc", "pane-h4-empty"] {
        let reply = hub
            .conversation_get(pane, &ConversationQuery::default(), None)
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{pane}");
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "scrollback", "{pane} must fail closed");
        assert!(
            !body.to_string().contains("old alpha reply"),
            "{pane} must not display stale label session"
        );
    }
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_m1_unique_proof_cache_reduces_socket_and_dir_scans() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "cached prompt",
        "cached alpha reply with enough content words for matching",
    );
    let sock = make_private_socket(tmp.path(), "m1unique");
    let srv = spawn_mock_private_app_server(sock.clone(), vec![SID_A.to_string()]);
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m1-unique",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    for _ in 0..4 {
        let reply = hub
            .conversation_get("pane-m1-unique", &ConversationQuery::default(), None)
            .await;
        assert_eq!(reply.status, StatusCode::OK);
    }
    assert_eq!(srv.connections(), 1, "repeated polls must reuse cached socket query");
    assert_eq!(herdr.read_call_count(), 0, "unique proof must not read screen");
    assert_eq!(herdr.label_calls().len(), 1, "label write idempotent");
    let stats = hub.codex_binding_cache().stats();
    assert_eq!(stats.loaded_queries, 1, "{stats:?}");
    assert!(stats.loaded_cache_hits >= 2, "{stats:?}");
    assert_eq!(stats.dir_scans, 1, "{stats:?}");

    // After TTL expiry, a fresh socket query is performed (no background polling task).
    thread::sleep(LOADED_THREADS_CACHE_TTL + Duration::from_millis(60));
    let _ = hub
        .conversation_get("pane-m1-unique", &ConversationQuery::default(), None)
        .await;
    assert_eq!(srv.connections(), 2);
}

#[tokio::test]
async fn i424_m1_screen_cache_avoids_repeated_reads_and_double_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "alpha prompt",
        "alpha reply with enough unique content words for screen matching and reliable disambiguation verification",
    );
    let text_b = "beta reply with enough unique content words for screen matching and reliable disambiguation verification";
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "beta prompt",
        text_b,
    );
    let sock = make_private_socket(tmp.path(), "m1screen");
    let srv = spawn_mock_private_app_server(
        sock.clone(),
        vec![SID_A.to_string(), SID_B.to_string()],
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m1-screen",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, &screen_for("beta prompt", text_b));
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    for _ in 0..3 {
        let reply = hub
            .conversation_get("pane-m1-screen", &ConversationQuery::default(), None)
            .await;
        assert_eq!(reply.status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "codex-transcript");
        assert!(body.to_string().contains("beta reply"));
    }
    assert_eq!(herdr.read_call_count(), 1, "screen cache must avoid repeated terminal.read");
    assert_eq!(srv.connections(), 1, "loaded-thread cache must avoid reconnecting");
    assert_eq!(herdr.label_calls().len(), 1);
    let stats = hub.codex_binding_cache().stats();
    assert_eq!(stats.loaded_queries, 1, "{stats:?}");
    assert_eq!(stats.dir_scans, 1, "{stats:?}");
}

#[test]
fn i424_m1_rollout_index_refreshes_once_on_new_thread_miss() {
    let tmp = tempfile::tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let sessions = codex_home.join("sessions");
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        "/tmp/ws",
        "prompt a",
        "reply a",
    );
    let cache = CodexBindingCache::new();
    assert!(cache.find_rollout_for_session(&sessions, SID_A).is_some());
    assert_eq!(cache.stats().dir_scans, 1);
    assert!(cache.find_rollout_for_session(&sessions, SID_A).is_some());
    assert_eq!(cache.stats().dir_scans, 1);
    assert!(cache.stats().index_hits >= 1);

    // New rollout lands after index build: an id miss triggers exactly one rescan.
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        "/tmp/ws",
        "prompt b",
        "reply b",
    );
    assert!(cache.find_rollout_for_session(&sessions, SID_B).is_some());
    assert_eq!(cache.stats().dir_scans, 2);
}

#[test]
fn i424_m2_private_socket_query_has_total_deadline_and_bounds_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("drip.sock");
    let srv = spawn_mock_private_app_server_mode(sock.clone(), MockAppServerMode::Drip);
    let started = Instant::now();
    let result = query_private_app_server_loaded_threads(&sock, PRIVATE_APP_SERVER_TIMEOUT);
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(AppServerQueryError::Timeout)),
        "expected total-deadline timeout, got {result:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1200),
        "total timeout must not accumulate per-read timeouts, elapsed={elapsed:?}"
    );
    drop(srv);

    // Oversized frame length (> MAX_WS_FRAME_BYTES) and offset overflow must be rejected.
    let mut huge = vec![0x81u8, 0xff];
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    assert!(try_pop_ws_frame(&mut huge.clone()).is_err());
    let mut len_overflow = vec![0x81u8, 0xff];
    len_overflow.extend_from_slice(&(u64::MAX - 8).to_be_bytes());
    assert!(try_pop_ws_frame(&mut len_overflow).is_err());
}

#[tokio::test]
async fn i424_m3_subagent_threads_filtered_from_string_loaded_list() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let parent_text = "parent reply with enough unique content words for binding";
    let _parent = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "parent prompt",
        parent_text,
    );
    let _sub = write_subagent_rollout(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        json!({ "thread_source": "subagent" }),
    );
    let _child = write_subagent_rollout(
        &codex_home,
        SID_HIST,
        "10-02-00",
        &ws_str,
        json!({ "parent_thread_id": SID_A }),
    );
    let sock = make_private_socket(tmp.path(), "m3");
    let _srv = spawn_mock_private_app_server(
        sock.clone(),
        vec![
            SID_A.to_string(),
            SID_B.to_string(),
            SID_HIST.to_string(),
        ],
    );
    let (_proc, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m3",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-m3", &ConversationQuery::default(), None)
        .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("parent reply"));
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_A);

    // Only non-interactive subagent loaded -> NoLiveEvidence -> fail closed, never bind it.
    let sock_only_sub = make_private_socket(tmp.path(), "m3sub");
    let _srv_sub = spawn_mock_private_app_server(
        sock_only_sub.clone(),
        vec![SID_B.to_string()],
    );
    let ep_sub = format!("unix://{}", sock_only_sub.display());
    let terminals_sub = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m3-sub",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_sub],
                json!({ "agent_panel.session_id": SID_A }),
            )
        ]
    });
    let herdr_sub = MockHerdr::new(terminals_sub, "");
    let hub_sub = make_hub(Arc::clone(&herdr_sub), tmp.path());
    let reply_sub = hub_sub
        .conversation_get("pane-m3-sub", &ConversationQuery::default(), None)
        .await;
    let body_sub: Value = serde_json::from_slice(&reply_sub.body).unwrap();
    assert_eq!(body_sub["source"], "scrollback");
    assert!(!body_sub.to_string().contains("parent reply"));
    assert!(herdr_sub.label_calls().is_empty());
}

#[tokio::test]
async fn i424_m4_concurrent_label_writes_are_serialized_and_latest_wins() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let text_a = "alpha reply with enough unique content words for screen matching and reliable disambiguation verification";
    let text_b = "beta reply with enough unique content words for screen matching and reliable disambiguation verification";
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "alpha prompt",
        text_a,
    );
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "beta prompt",
        text_b,
    );
    let sock = make_private_socket(tmp.path(), "m4");
    let _srv = spawn_mock_private_app_server(
        sock.clone(),
        vec![SID_A.to_string(), SID_B.to_string()],
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m4",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, &screen_for("alpha prompt", text_a));
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let entered = herdr.arm_label_gate(SID_A);

    let hub_first = Arc::clone(&hub);
    let first_task = tokio::spawn(async move {
        hub_first
            .conversation_get("pane-m4", &ConversationQuery::default(), None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("first request reaches gated label write")
        .expect("gate sender");

    *herdr.screen_text.lock().unwrap() = screen_for("beta prompt", text_b);
    hub.clear_codex_screen_cache("pane-m4");
    let hub_second = Arc::clone(&hub);
    let second_task = tokio::spawn(async move {
        hub_second
            .conversation_get("pane-m4", &ConversationQuery::default(), None)
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    herdr.release_label_gate();

    let (first_reply, second_reply) = tokio::time::timeout(
        Duration::from_secs(5),
        async { tokio::join!(first_task, second_task) },
    )
    .await
    .expect("both requests finish");
    let first_reply = first_reply.expect("first join");
    let second_reply = second_reply.expect("second join");
    assert_eq!(first_reply.status, StatusCode::OK);
    assert_eq!(second_reply.status, StatusCode::OK);
    let second_body: Value = serde_json::from_slice(&second_reply.body).unwrap();
    assert!(second_body.to_string().contains("beta reply"));
    assert_eq!(
        herdr
            .terminal_label("pane-m4", CODEX_LIVE_SESSION_LABEL)
            .as_deref(),
        Some(SID_B),
        "stale A proof must never overwrite newer B label"
    );
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 2, "expected A then B label writes");
    assert_eq!(calls[1]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
}

#[tokio::test]
async fn i424_m5_shared_unix_socket_rejected_and_cwd_mismatch_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    let other_ws = tmp.path().join("other-repo");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&other_ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let other_ws_str = other_ws.to_string_lossy().into_owned();
    let _rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &other_ws_str,
        "mismatch prompt",
        "mismatch reply with enough content words for binding",
    );
    let shared_sock = tmp.path().join("shared.sock");
    let shared_srv = spawn_mock_private_app_server(shared_sock.clone(), vec![SID_B.to_string()]);
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep_shared = format!("unix://{}", shared_sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m5-shared",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_shared],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-m5-shared", &ConversationQuery::default(), None)
        .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert_eq!(
        shared_srv.connections(),
        0,
        "shared arbitrary unix socket must never be queried as private pane evidence"
    );
    assert!(herdr.label_calls().is_empty());

    // Conventional private socket whose loaded thread rollout cwd mismatches pane cwd -> fail closed.
    let private_sock = make_private_socket(tmp.path(), "m5cwd");
    let _private_srv =
        spawn_mock_private_app_server(private_sock.clone(), vec![SID_B.to_string()]);
    let ep_private = format!("unix://{}", private_sock.display());
    let terminals_private = json!({
        "terminals": [
            codex_terminal_json(
                "pane-m5-cwd",
                &ws_str,
                pid,
                &["codex", "--remote", &ep_private],
                json!({}),
            )
        ]
    });
    let herdr_private = MockHerdr::new(terminals_private, "");
    let hub_private = make_hub(Arc::clone(&herdr_private), tmp.path());
    let reply_private = hub_private
        .conversation_get("pane-m5-cwd", &ConversationQuery::default(), None)
        .await;
    let body_private: Value = serde_json::from_slice(&reply_private.body).unwrap();
    assert_eq!(body_private["source"], "scrollback");
    assert!(!body_private.to_string().contains("mismatch reply"));
    assert!(herdr_private.label_calls().is_empty());

    // Direct classification check for cwd mismatch / interactive.
    let rollout = rollout_path_for(&codex_home, SID_B, "10-01-00");
    assert_eq!(
        classify_rollout_file(Some(SID_B), &rollout, &codex_home, Some(&ws_str)),
        RolloutClassification::Unresolved
    );
    assert!(matches!(
        classify_rollout_file(Some(SID_B), &rollout, &codex_home, Some(&other_ws_str)),
        RolloutClassification::Interactive(_)
    ));
}

#[tokio::test]
async fn i424_l1_terminal_read_failure_retries_on_scrollback_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "prompt a",
        "reply a with enough content words for matching",
    );
    let rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "prompt b",
        "reply b with enough content words for matching",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&ra, &rb]);
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-l1",
                &ws_str,
                pid,
                &["codex"],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "visible fallback terminal text");
    herdr.fail_next_reads(1);
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-l1", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert_eq!(herdr.read_call_count(), 2, "failed read must be retried for scrollback");
    assert!(
        body.get("transcript_bytes")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0),
        "scrollback retry must surface non-empty screen text: {body}"
    );
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_terminal_read_failure_does_not_block_legacy_conflict_fail_closed() {
    // H3 + L1: legacy single-fd conflict with failed terminal.read must not fall back to old sid.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "old prompt",
        "old alpha reply with enough words to recognize",
    );
    let rb = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "new prompt",
        "new beta reply with enough words to recognize",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&rb]);
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-h3-readfail",
                &ws_str,
                pid,
                &["codex"],
                json!({ "agent_panel.session_id": SID_A }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "some screen text");
    herdr.fail_next_reads(1);
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-h3-readfail", &ConversationQuery::default(), None)
        .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "scrollback");
    assert!(!body.to_string().contains("old alpha reply"));
    assert!(herdr.label_calls().is_empty());
}

const REAL_CODEX_START_SCREEN: &str = "\n  >_ OpenAI Codex (v0.179.0)\n     ~/tmp/codinghub-test/i424-real\n  permissions: YOLO mode\n\n\n\n\n\n\n\n\n\n\n\n› Ask Codex to do anything\n\n  GPT-6-Luna low · /home/user/tmp/codinghub-test/i424-real\n  ← for agents · ? for shortcuts\n";

const REAL_SHORT_SCREEN_B2: &str = "\n  >_ OpenAI Codex (v0.179.0)\n     ~/tmp/codinghub-test/i424-real\n  permissions: YOLO mode\n\n\n› i424 real test B2: reply with exactly I424-B2-GAMMA-5K and nothing else.\n\n\n• I424-B2-GAMMA-5K\n\n  Worked for 1s • 11:20 PM\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n› Ask Codex to do anything\n\n  GPT-6-Luna low · /home/user/tmp/codinghub-test/i424-real · i424 real test B2: reply with exactly I424-B2-GAMMA-5K and…\n  ← for agents · ? for shortcuts\n";

const REAL_SHORT_SCREEN_OLD_B: &str = "\n  >_ OpenAI Codex (v0.179.0)\n     ~/tmp/codinghub-test/i424-real\n  permissions: YOLO mode\n\n\n› i424 real test B: reply with exactly I424-B-BETA-9X and nothing else.\n\n\n• I424-B-BETA-9X\n\n  Worked for 1s • 11:16 PM\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n› Ask Codex to do anything\n\n  GPT-6-Luna low · /home/user/tmp/codinghub-test/i424-real · Reply with I424-B-BETA-9X\n  ← for agents · ? for shortcuts\n";

fn short_reply_candidates() -> (tempfile::TempDir, CodexCandidate, CodexCandidate) {
    let tmp = tempfile::tempdir().unwrap();
    let codex_home = tmp.path().join(".codex");
    let old_path = write_rollout_with_turns(
        &codex_home,
        SID_HIST,
        "10-00-00",
        "/tmp/codinghub-test/i424-real",
        "i424 real test B: reply with exactly I424-B-BETA-9X and nothing else.",
        "I424-B-BETA-9X",
    );
    let new_path = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        "/tmp/codinghub-test/i424-real",
        "i424 real test B2: reply with exactly I424-B2-GAMMA-5K and nothing else.",
        "I424-B2-GAMMA-5K",
    );
    let old = CodexCandidate {
        session_id: SID_HIST.to_string(),
        rollout_path: old_path,
        codex_home: codex_home.clone(),
    };
    let new = CodexCandidate {
        session_id: SID_B.to_string(),
        rollout_path: new_path,
        codex_home,
    };
    (tmp, old, new)
}

#[test]
fn i424_f3_short_reply_screen_disambiguation_is_strictly_unique() {
    use crate::codex_binding::disambiguate_candidates_with_screen;
    let (_tmp, old, new) = short_reply_candidates();
    let candidates = vec![old.clone(), new.clone()];

    // `/new` after a short reply: only the new answer token is visible on screen.
    let matched = disambiguate_candidates_with_screen(REAL_SHORT_SCREEN_B2, &candidates)
        .expect("short reply screen must uniquely match new candidate");
    assert_eq!(matched.session_id, SID_B);

    // `/resume` back to history: only the old answer token is visible on screen.
    let matched = disambiguate_candidates_with_screen(REAL_SHORT_SCREEN_OLD_B, &candidates)
        .expect("resume screen must uniquely match old candidate");
    assert_eq!(matched.session_id, SID_HIST);

    // Wrapped/split token across terminal lines still matches.
    let wrapped = REAL_SHORT_SCREEN_B2.replace("I424-B2-GAMMA-5K", "I424-B2-\nGAMMA-5K");
    let matched = disambiguate_candidates_with_screen(&wrapped, &candidates)
        .expect("wrapped short token must still match");
    assert_eq!(matched.session_id, SID_B);

    // Both candidate tokens on screen -> ambiguous, never guess.
    let both = format!("{REAL_SHORT_SCREEN_B2}\n{REAL_SHORT_SCREEN_OLD_B}");
    assert!(disambiguate_candidates_with_screen(&both, &candidates).is_none());

    // Unrelated / empty / unused start screen -> None.
    assert!(disambiguate_candidates_with_screen("unrelated terminal output\n", &candidates).is_none());
    assert!(disambiguate_candidates_with_screen("", &candidates).is_none());
    assert!(disambiguate_candidates_with_screen(REAL_CODEX_START_SCREEN, &candidates).is_none());
    assert!(codex_start_screen_unused(REAL_CODEX_START_SCREEN));

    // Common template words shared by both candidates must never select a candidate.
    let tmp = tempfile::tempdir().unwrap();
    let ch = tmp.path().join(".codex");
    let shared_a = write_rollout_with_turns(
        &ch,
        SID_A,
        "10-00-00",
        "/tmp/ws",
        "please answer",
        "conversation response",
    );
    let shared_b = write_rollout_with_turns(
        &ch,
        SID_B,
        "10-01-00",
        "/tmp/ws",
        "please answer",
        "conversation response",
    );
    let shared_candidates = vec![
        CodexCandidate {
            session_id: SID_A.to_string(),
            rollout_path: shared_a,
            codex_home: ch.clone(),
        },
        CodexCandidate {
            session_id: SID_B.to_string(),
            rollout_path: shared_b,
            codex_home: ch,
        },
    ];
    assert!(
        disambiguate_candidates_with_screen(
            "› please answer\n\n• conversation response\n",
            &shared_candidates
        )
        .is_none(),
        "common template words must not disambiguate candidates"
    );

    // Distinctive token shared verbatim by both candidates is not candidate-specific.
    let tmp2 = tempfile::tempdir().unwrap();
    let ch2 = tmp2.path().join(".codex");
    let same_a = write_rollout_with_turns(
        &ch2,
        SID_A,
        "10-00-00",
        "/tmp/ws",
        "prompt",
        "SHARED-CODE-12345",
    );
    let same_b = write_rollout_with_turns(
        &ch2,
        SID_B,
        "10-01-00",
        "/tmp/ws",
        "prompt",
        "SHARED-CODE-12345",
    );
    let same_candidates = vec![
        CodexCandidate {
            session_id: SID_A.to_string(),
            rollout_path: same_a,
            codex_home: ch2.clone(),
        },
        CodexCandidate {
            session_id: SID_B.to_string(),
            rollout_path: same_b,
            codex_home: ch2,
        },
    ];
    assert!(
        disambiguate_candidates_with_screen("• SHARED-CODE-12345\n", &same_candidates).is_none()
    );
}

#[test]
fn i424_f3_single_candidate_short_reply_screen_match() {
    use crate::codex_binding::screen_matches_single_candidate;
    let (_tmp, old, new) = short_reply_candidates();
    assert!(screen_matches_single_candidate(REAL_SHORT_SCREEN_B2, &new));
    assert!(!screen_matches_single_candidate(REAL_SHORT_SCREEN_OLD_B, &new));
    assert!(!screen_matches_single_candidate(REAL_SHORT_SCREEN_B2, &old));
    assert!(screen_matches_single_candidate(REAL_SHORT_SCREEN_OLD_B, &old));
    assert!(!screen_matches_single_candidate(REAL_CODEX_START_SCREEN, &new));
    assert!(!screen_matches_single_candidate("", &new));
    assert!(!screen_matches_single_candidate("ok\n", &new));
}

#[test]
fn i424_f1_conventional_private_socket_symlink_validation() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let euid = unsafe { libc::geteuid() };
    let pane_dir = tmp.path().join("codex-pane-f1");
    let daemon_dir = tmp.path().join("codex-daemon-f1");
    fs::create_dir_all(&pane_dir).unwrap();
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::set_permissions(&pane_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&daemon_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock = pane_dir.join("codex.sock");

    // Valid symlink -> same-user socket (mode 0600) in a 0700 same-user directory.
    let target = daemon_dir.join("hash1");
    let _listener = UnixListener::bind(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&target, &sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Trusted
    );
    // Foreign owner (simulated via expected uid) is rejected.
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid.wrapping_add(1)),
        ConventionalSocketTrust::Rejected
    );

    // Group/other-writable target socket is rejected.
    fs::set_permissions(&target, fs::Permissions::from_mode(0o660)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

    // Group/other-writable target parent directory is rejected.
    fs::set_permissions(&daemon_dir, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );
    fs::set_permissions(&daemon_dir, fs::Permissions::from_mode(0o702)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );
    fs::set_permissions(&daemon_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Second-level symlink (target itself is a symlink) is rejected.
    let link2 = daemon_dir.join("hash-link");
    symlink(&target, &link2).unwrap();
    fs::remove_file(&sock).unwrap();
    symlink(&link2, &sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );

    // Relative symlink resolves against the socket parent directory.
    fs::remove_file(&sock).unwrap();
    symlink("../codex-daemon-f1/hash1", &sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Trusted
    );

    // Dangling symlink is rejected.
    fs::remove_file(&sock).unwrap();
    symlink(daemon_dir.join("missing"), &sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );

    // Symlink target that is not a socket is rejected.
    fs::remove_file(&sock).unwrap();
    let plain = daemon_dir.join("not-a-socket");
    fs::write(&plain, b"x").unwrap();
    symlink(&plain, &sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );

    // Plain socket (non-symlink) remains accepted when permissions are safe.
    fs::remove_file(&sock).unwrap();
    let _plain_listener = UnixListener::bind(&sock).unwrap();
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Trusted
    );
    // Plain sockets created under a 0002 umask (mode 0775) remain accepted because the
    // enclosing pane directory is owner-only.
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o775)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Trusted
    );
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&pane_dir, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Rejected
    );
    fs::set_permissions(&pane_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // Disappeared socket in a valid pane directory stays a configured private socket.
    fs::remove_file(&sock).unwrap();
    assert_eq!(
        evaluate_conventional_private_codex_socket(&sock, euid),
        ConventionalSocketTrust::Missing
    );
}

#[tokio::test]
async fn i424_f2_loaded_ephemeral_and_stale_ids_are_ignored_with_rollout_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "f2 prompt",
        "f2 alpha reply with enough content words for binding checks",
    );
    let ephemeral_id = "019d9424-eeee-7000-8000-00000000000e";
    let stale_id = "019d9424-ffff-7000-8000-00000000000f";
    let sock = make_private_socket(tmp.path(), "f2mix");
    let mut reads = HashMap::new();
    reads.insert(
        ephemeral_id.to_string(),
        ThreadReadMock::Thread(json!({
            "id": ephemeral_id,
            "ephemeral": true,
            "threadSource": "thread_title",
            "source": "vscode",
            "path": null,
            "cwd": ws_str,
            "parentThreadId": null,
            "agentRole": null,
            "name": null,
            "preview": ""
        })),
    );
    reads.insert(stale_id.to_string(), ThreadReadMock::StaleNotLoaded);
    let srv = spawn_mock_private_app_server_mode(
        sock.clone(),
        MockAppServerMode::LoadedWithReads {
            loaded: vec![
                SID_A.to_string(),
                ephemeral_id.to_string(),
                stale_id.to_string(),
            ],
            reads,
        },
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
    let ep = format!("unix://{}", sock.display());
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-f2-mix",
                &ws_str,
                pid,
                &["codex", "--remote", &ep],
                json!({}),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, "");
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-f2-mix", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("f2 alpha reply"));
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_A);
    let read_calls = srv.thread_read_calls();
    assert_eq!(read_calls.len(), 2, "only unresolved ids use thread/read");
    for call in &read_calls {
        assert!(call.get("threadId").and_then(Value::as_str).is_some(), "{call}");
        assert_eq!(call.get("includeTurns").and_then(Value::as_bool), Some(false));
    }

    // Repeated poll reuses cached classification and does not repeat thread/read.
    let _ = hub
        .conversation_get("pane-f2-mix", &ConversationQuery::default(), None)
        .await;
    assert_eq!(srv.connections(), 1);
    assert_eq!(srv.thread_read_calls().len(), 2);
    assert_eq!(herdr.label_calls().len(), 1);
}

#[tokio::test]
async fn i424_f2_only_ephemeral_or_stale_and_unknown_errors_fail_closed() {
    // All loaded ids are ephemeral/stale -> NoLiveEvidence -> fail-closed, never reuse old label.
    {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let _ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "old prompt",
            "old reply that must never be displayed after new session",
        );
        let ephemeral_id = "019d9424-eeee-7000-8000-00000000001e";
        let stale_id = "019d9424-ffff-7000-8000-00000000001f";
        let sock = make_private_socket(tmp.path(), "f2only");
        let mut reads = HashMap::new();
        reads.insert(
            ephemeral_id.to_string(),
            ThreadReadMock::Thread(json!({
                "id": ephemeral_id,
                "ephemeral": true,
                "threadSource": "thread_title",
                "source": "vscode"
            })),
        );
        reads.insert(stale_id.to_string(), ThreadReadMock::StaleNotLoaded);
        let _srv = spawn_mock_private_app_server_mode(
            sock.clone(),
            MockAppServerMode::LoadedWithReads {
                loaded: vec![ephemeral_id.to_string(), stale_id.to_string()],
                reads,
            },
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
        let ep = format!("unix://{}", sock.display());
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    "pane-f2-only",
                    &ws_str,
                    pid,
                    &["codex", "--remote", &ep],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(terminals, "");
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let reply = hub
            .conversation_get("pane-f2-only", &ConversationQuery::default(), None)
            .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "scrollback");
        assert!(!body.to_string().contains("old reply"));
        assert!(herdr.label_calls().is_empty());
    }

    // Interactive thread metadata without rollout, other RPC error, and thread/read timeout
    // must all fail closed (never bind / never show old session).
    for case in ["interactive_missing_rollout", "rpc_error", "timeout"] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let missing_id = "019d9424-dddd-7000-8000-00000000002d";
        let sock = make_private_socket(tmp.path(), &format!("f2-{case}"));
        let mut reads = HashMap::new();
        reads.insert(
            missing_id.to_string(),
            match case {
                "interactive_missing_rollout" => ThreadReadMock::Thread(json!({
                    "id": missing_id,
                    "ephemeral": false,
                    "threadSource": "user",
                    "source": "vscode",
                    "path": null,
                    "cwd": ws_str
                })),
                "rpc_error" => ThreadReadMock::RpcError,
                _ => ThreadReadMock::Hang,
            },
        );
        let _srv = spawn_mock_private_app_server_mode(
            sock.clone(),
            MockAppServerMode::LoadedWithReads {
                loaded: vec![missing_id.to_string()],
                reads,
            },
        );
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &[]);
        let ep = format!("unix://{}", sock.display());
        let pane_id = format!("pane-f2-{case}");
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    &pane_id,
                    &ws_str,
                    pid,
                    &["codex", "--remote", &ep],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let herdr = MockHerdr::new(terminals, "");
        let hub = make_hub(Arc::clone(&herdr), tmp.path());
        let started = Instant::now();
        let reply = hub
            .conversation_get(&pane_id, &ConversationQuery::default(), None)
            .await;
        let elapsed = started.elapsed();
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["source"], "scrollback", "case {case}");
        assert!(herdr.label_calls().is_empty(), "case {case}");
        if case == "timeout" {
            assert!(
                elapsed < Duration::from_millis(1500),
                "thread/read timeout must stay bounded, elapsed={elapsed:?}"
            );
        }
    }
}

#[test]
fn i424_f2_thread_read_metadata_classification() {
    use crate::codex_binding::classify_thread_read_metadata;
    let eph = json!({
        "id": "x",
        "ephemeral": true,
        "threadSource": "thread_title",
        "source": "vscode"
    });
    assert_eq!(classify_thread_read_metadata(&eph), ThreadReadKind::NonInteractive);
    let title_only = json!({ "id": "x", "threadSource": "thread_title" });
    assert_eq!(classify_thread_read_metadata(&title_only), ThreadReadKind::NonInteractive);
    let subagent = json!({ "id": "x", "threadSource": "subagent", "source": "cli" });
    assert_eq!(classify_thread_read_metadata(&subagent), ThreadReadKind::NonInteractive);
    let parent = json!({ "id": "x", "threadSource": "user", "source": "cli", "parentThreadId": "p" });
    assert_eq!(classify_thread_read_metadata(&parent), ThreadReadKind::NonInteractive);
    let role = json!({ "id": "x", "threadSource": "user", "source": "cli", "agentRole": "worker" });
    assert_eq!(classify_thread_read_metadata(&role), ThreadReadKind::NonInteractive);
    let bad_source = json!({ "id": "x", "threadSource": "user", "source": "exec" });
    assert_eq!(classify_thread_read_metadata(&bad_source), ThreadReadKind::NonInteractive);
    let user = json!({
        "id": "x",
        "ephemeral": false,
        "threadSource": "user",
        "source": "vscode",
        "path": "/p"
    });
    assert_eq!(classify_thread_read_metadata(&user), ThreadReadKind::Interactive);
    // Missing metadata is conservatively interactive so callers fail closed without rollout.
    assert_eq!(classify_thread_read_metadata(&json!({ "id": "x" })), ThreadReadKind::Interactive);
}

#[tokio::test]
async fn i424_f4_legacy_labeled_single_fd_unused_start_screen_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let ra = write_rollout_with_turns(
        &codex_home,
        SID_A,
        "10-00-00",
        &ws_str,
        "old prompt",
        "old alpha reply that must never be returned after /new start screen",
    );
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&ra]);
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-f4-start",
                &ws_str,
                pid,
                &["codex"],
                json!({ "agent_panel.session_id": SID_A }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, REAL_CODEX_START_SCREEN);
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-f4-start", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body["source"], "scrollback",
        "unused /new start screen must fail closed instead of returning old sid"
    );
    assert!(!body.to_string().contains("old alpha reply"));
    assert!(herdr.label_calls().is_empty());
}

#[tokio::test]
async fn i424_f4_legacy_labeled_screen_none_requests_screen_and_never_returns_old() {
    use ovis_conv_dispatcher::ConversationPage;
    for (pane_id, hold_fd) in [("pane-f4-none-fd", true), ("pane-f4-none-sid", false)] {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        let ws = tmp.path().join("repo");
        fs::create_dir_all(&ws).unwrap();
        let ws_str = ws.to_string_lossy().into_owned();
        let ra = write_rollout_with_turns(
            &codex_home,
            SID_A,
            "10-00-00",
            &ws_str,
            "old prompt",
            "old alpha reply that must never be returned without screen",
        );
        let held: Vec<&Path> = if hold_fd { vec![ra.as_path()] } else { Vec::new() };
        let (_child, pid) = spawn_codex_process(&home, &codex_home, &held);
        let terminals = json!({
            "terminals": [
                codex_terminal_json(
                    pane_id,
                    &ws_str,
                    pid,
                    &["codex"],
                    json!({ "agent_panel.session_id": SID_A }),
                )
            ]
        });
        let page = ConversationPage::default();
        let dispatched = dispatch_pane_conversation_with_binding(
            String::new(),
            &terminals,
            pane_id,
            &page,
            None,
        );
        assert!(
            dispatched.binding.needs_screen_disambiguation,
            "case {pane_id}: screen-less labeled branch must request screen"
        );
        assert!(
            dispatched.binding.proven_codex_session.is_none(),
            "case {pane_id}: must not prove old session without screen"
        );
        assert!(
            dispatched.result.is_err(),
            "case {pane_id}: must fail closed until screen is read"
        );
    }
}

#[tokio::test]
async fn i424_f4_legacy_short_reply_screen_matches_new_candidate_via_f3() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().into_owned();
    let _old = write_rollout_with_turns(
        &codex_home,
        SID_HIST,
        "10-00-00",
        &ws_str,
        "i424 real test B: reply with exactly I424-B-BETA-9X and nothing else.",
        "I424-B-BETA-9X",
    );
    let new_rollout = write_rollout_with_turns(
        &codex_home,
        SID_B,
        "10-01-00",
        &ws_str,
        "i424 real test B2: reply with exactly I424-B2-GAMMA-5K and nothing else.",
        "I424-B2-GAMMA-5K",
    );
    // Unique open fd holds the new session; old label still points at SID_HIST.
    let (_child, pid) = spawn_codex_process(&home, &codex_home, &[&new_rollout]);
    let terminals = json!({
        "terminals": [
            codex_terminal_json(
                "pane-f4-short",
                &ws_str,
                pid,
                &["codex"],
                json!({ "agent_panel.session_id": SID_HIST }),
            )
        ]
    });
    let herdr = MockHerdr::new(terminals, REAL_SHORT_SCREEN_B2);
    let hub = make_hub(Arc::clone(&herdr), tmp.path());
    let reply = hub
        .conversation_get("pane-f4-short", &ConversationQuery::default(), None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["source"], "codex-transcript");
    assert!(body.to_string().contains("I424-B2-GAMMA-5K"));
    assert!(!body.to_string().contains("I424-B-BETA-9X"));
    let calls = herdr.label_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["labels"][CODEX_LIVE_SESSION_LABEL], SID_B);
}
