use crate::{is_pid_alive, now_ms, CoreRpcError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, RwLock};

const RECONNECT_BASE_MS: u64 = 200;
const RECONNECT_MAX_MS: u64 = 5_000;
const DEFAULT_RPC_TIMEOUT_MS: u64 = 5_000;

const PLAIN_SHELL_NAMES: &[&str] = &[
    "bash", "zsh", "sh", "fish", "dash", "ash", "ksh", "tcsh", "csh",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizedTerminal {
    pub address: Option<String>,
    pub name: Option<String>,
    pub state: Option<String>,
    pub pid: Option<u32>,
    #[serde(rename = "fgPid")]
    pub fg_pid: Option<u32>,
    pub cwd: Option<String>,
    pub status: Option<Value>,
    #[serde(rename = "statusMs")]
    pub status_ms: Option<i64>,
    #[serde(rename = "createdMs")]
    pub created_ms: Option<i64>,
    pub turn: Option<i64>,
    pub labels: Map<String, Value>,
    pub title: Option<String>,
    pub keep: bool,
    pub argv: Vec<String>,
    #[serde(rename = "fgArgv")]
    pub fg_argv: Vec<String>,
    pub raw: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchAndSubcliProbe {
    #[serde(rename = "watchArmed")]
    pub watch_armed: bool,
    #[serde(rename = "watchIdle")]
    pub watch_idle: bool,
    #[serde(rename = "runningSubclis")]
    pub running_subclis: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HerdrHealthStats {
    pub connected: bool,
    #[serde(rename = "rpcConnected")]
    pub rpc_connected: bool,
    #[serde(rename = "eventsConnected")]
    pub events_connected: bool,
    #[serde(rename = "snapshotReady")]
    pub snapshot_ready: bool,
    pub seq: u64,
    #[serde(rename = "terminalCount")]
    pub terminal_count: usize,
    #[serde(rename = "lastEventMs")]
    pub last_event_ms: i64,
    pub reconnects: u64,
    #[serde(rename = "socketPath")]
    pub socket_path: String,
}

#[derive(Debug, Clone)]
pub struct HerdrEventNotice {
    pub kind: String,
    pub address: Option<String>,
    pub seq: u64,
}

pub fn resolve_herdr_socket_path(env: &HashMap<String, String>) -> PathBuf {
    if let Some(configured) = env
        .get("HC_SOCKET")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(configured);
    }
    let runtime_dir = env
        .get("XDG_RUNTIME_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", crate::current_uid())));
    runtime_dir.join("herdr-core").join("default.sock")
}

fn to_u32_opt(v: Option<&Value>) -> Option<u32> {
    match v? {
        Value::Number(n) => n.as_u64().and_then(|x| u32::try_from(x).ok()),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn to_i64_opt(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn to_argv(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        Some(Value::String(s)) => s.split_whitespace().map(ToString::to_string).collect(),
        _ => Vec::new(),
    }
}

fn normalize_status_value(v: Option<&Value>) -> Option<Value> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(json!({ "state": s })),
        Value::Object(o) => Some(Value::Object(o.clone())),
        other => Some(other.clone()),
    }
}

pub fn is_plain_shell_argv(name_hint: Option<&str>, argv: &[String]) -> bool {
    let sh = name_hint.filter(|s| !s.trim().is_empty()).or_else(|| argv.first().map(String::as_str))
        .and_then(|s| Path::new(s.trim()).file_name().and_then(|n| n.to_str()))
        .map(|s| s.trim_start_matches('-').to_ascii_lowercase()).unwrap_or_default();
    !sh.is_empty() && PLAIN_SHELL_NAMES.contains(&sh.as_str()) && argv.iter().skip(1).filter(|t| !t.is_empty()).all(|t| {
        t.starts_with('-') && !matches!(t.as_str(), "-c" | "-lc" | "-cl" | "--command")
            && (t.starts_with("--") || !(t[1..].chars().all(|c| c.is_ascii_alphabetic()) && t[1..].contains('c')))
    })
}

fn is_interactive_plain_shell_foreground(fg: &Map<String, Value>) -> bool {
    let name = fg.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    name.is_some() && is_plain_shell_argv(name, &to_argv(fg.get("argv")))
}

pub fn normalize_terminal(raw: &Value) -> NormalizedTerminal {
    let obj = raw.as_object();
    let fg = obj.and_then(|o| o.get("foreground")).and_then(|v| v.as_object());
    let str_field = |key: &str| -> Option<String> {
        obj.and_then(|o| o.get(key))
            .and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
    };
    let labels = obj
        .and_then(|o| o.get("labels"))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    NormalizedTerminal {
        address: str_field("address"),
        name: str_field("name"),
        state: str_field("state"),
        pid: to_u32_opt(obj.and_then(|o| o.get("pid"))),
        fg_pid: to_u32_opt(
            obj.and_then(|o| o.get("fgPid"))
                .or_else(|| fg.and_then(|f| f.get("pid"))),
        ),
        cwd: str_field("cwd"),
        status: normalize_status_value(obj.and_then(|o| o.get("status"))),
        status_ms: to_i64_opt(
            obj.and_then(|o| o.get("statusMs"))
                .or_else(|| obj.and_then(|o| o.get("status_ms"))),
        ),
        created_ms: to_i64_opt(obj.and_then(|o| o.get("created_ms").or_else(|| o.get("createdMs")))),
        turn: to_i64_opt(obj.and_then(|o| o.get("turn"))),
        labels,
        title: str_field("title"),
        keep: obj
            .and_then(|o| o.get("keep"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        argv: to_argv(obj.and_then(|o| o.get("argv"))),
        fg_argv: to_argv(
            obj.and_then(|o| o.get("fgArgv"))
                .or_else(|| fg.and_then(|f| f.get("argv"))),
        ),
        raw: raw.clone(),
    }
}

pub fn status_state_of(terminal: &NormalizedTerminal) -> Option<String> {
    match terminal.status.as_ref()? {
        Value::String(s) => Some(s.trim().to_ascii_lowercase()),
        Value::Object(map) => map
            .get("state")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase()),
        _ => None,
    }
}

/// Unified 7-state effective state vocabulary (`offline`, `working`, `done`, `idle`,
/// `blocked`, `error`, `unknown`). Retires legacy `idle_watching` / `waiting_subcli`
/// per parity-table B5 & locked Track B interface (`hc.list`/`hc.get` also emit `watchArmed: bool`).
pub fn compute_effective_state(
    terminal: &NormalizedTerminal,
    watch_armed: bool,
    watch_idle: bool,
    running_subclis: u32,
    watch_idle_correction: bool,
) -> &'static str {
    if terminal.state.as_deref() != Some("live") {
        return "offline";
    }
    let raw = status_state_of(terminal);
    match raw.as_deref() {
        Some("blocked" | "waiting_approval" | "waiting_input" | "needs_input") => "blocked",
        Some("error" | "failed" | "crashed") => "error",
        Some("idle" | "ready") => {
            if running_subclis > 0 {
                "working"
            } else {
                "idle"
            }
        }
        Some("done" | "completed") => {
            if running_subclis > 0 {
                "working"
            } else {
                "done"
            }
        }
        Some("working" | "running" | "busy" | "active") => {
            if running_subclis > 0 {
                return "working";
            }
            if watch_idle_correction && watch_armed && watch_idle {
                return "idle";
            }
            "working"
        }
        _ => "unknown",
    }
}

/// Async-safe read-only probe of a member's mail watcher & running subcli jobs.
/// Fixes parity-table B1 (`watchIdle` strictly requires `idle == true`, never `idle != false`)
/// and verifies runner PID liveness + `seat` field matching.
pub fn probe_project_watch_and_subcli(
    project_root: &Path,
    member_name: &str,
    proc_root: &Path,
) -> WatchAndSubcliProbe {
    let member = member_name.trim();
    if member.is_empty() {
        return WatchAndSubcliProbe::default();
    }

    let watch_report = crate::seat_state::inspectors::read_watch_self_report(
        Some(project_root),
        member,
        &HashMap::new(),
        proc_root,
        &crate::seat_state::proc_scan::ProcSnapshot::default(),
        now_ms(),
    );
    let watch_armed = watch_report.watch_armed;
    let watch_idle = watch_report.watch_self_idle == Some(true);

    let mut running_subclis = 0u32;
    let jobs_dir = project_root.join("work").join("subcli").join("jobs");
    if let Ok(entries) = std::fs::read_dir(&jobs_dir) {
        let target_lower = member.to_ascii_lowercase();
        for ent in entries.flatten() {
            if !ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let meta_path = ent.path().join("meta.json");
            let Ok(text) = std::fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(Value::Object(meta)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let is_running = meta
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().eq_ignore_ascii_case("running"))
                .unwrap_or(false);
            if !is_running {
                continue;
            }
            if let Some(runner_pid) = to_u32_opt(meta.get("pid").or_else(|| meta.get("runnerPid")))
                && !is_pid_alive(runner_pid, proc_root)
            {
                continue;
            }
            let belongs = ["parent", "parentName", "owner", "parentRole", "seat"]
                .iter()
                .any(|k| {
                    meta.get(*k)
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().eq_ignore_ascii_case(&target_lower))
                        .unwrap_or(false)
                });
            if belongs {
                running_subclis += 1;
            }
        }
    }

    WatchAndSubcliProbe {
        watch_armed,
        watch_idle,
        running_subclis,
    }
}

#[derive(Default)]
struct HerdrStore {
    raw: HashMap<String, Value>,
    normalized: HashMap<String, NormalizedTerminal>,
    cached_all: Option<Arc<Vec<NormalizedTerminal>>>,
    cached_live: Option<Arc<Vec<NormalizedTerminal>>>,
}

fn is_terminal_exited_state(term: &NormalizedTerminal) -> bool {
    matches!(
        term.state
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "exited" | "dead" | "offline" | "closed" | "finished"
    )
}

impl HerdrStore {
    fn rebuild_caches(&mut self) {
        let mut all: Vec<NormalizedTerminal> = self.normalized.values().cloned().collect();
        all.sort_by(|a, b| a.address.cmp(&b.address));
        let live: Vec<NormalizedTerminal> = all
            .iter()
            .filter(|t| !is_terminal_exited_state(t))
            .cloned()
            .collect();
        self.cached_all = Some(Arc::new(all));
        self.cached_live = Some(Arc::new(live));
    }
}

pub struct HerdrAdapter {
    socket_path: PathBuf,
    terminals: Arc<RwLock<HerdrStore>>,
    events_connected: Arc<AtomicBool>,
    rpc_connected: Arc<AtomicBool>,
    snapshot_ready: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    last_event_ms: Arc<AtomicI64>,
    reconnects: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    event_tx: broadcast::Sender<HerdrEventNotice>,
}

impl HerdrAdapter {
    pub fn new(socket_path: PathBuf) -> Arc<Self> {
        let (event_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            socket_path,
            terminals: Arc::new(RwLock::new(HerdrStore::default())),
            events_connected: Arc::new(AtomicBool::new(false)),
            rpc_connected: Arc::new(AtomicBool::new(false)),
            snapshot_ready: Arc::new(AtomicBool::new(false)),
            seq: Arc::new(AtomicU64::new(0)),
            last_event_ms: Arc::new(AtomicI64::new(0)),
            reconnects: Arc::new(AtomicU64::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            event_tx,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<HerdrEventNotice> {
        self.event_tx.subscribe()
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn is_snapshot_ready(&self) -> bool {
        self.snapshot_ready.load(Ordering::Acquire)
    }

    pub async fn stats(&self) -> HerdrHealthStats {
        let rpc_c = self.rpc_connected.load(Ordering::Acquire);
        let ev_c = self.events_connected.load(Ordering::Acquire);
        let count = self.terminals.read().await.raw.len();
        HerdrHealthStats {
            connected: rpc_c || ev_c,
            rpc_connected: rpc_c,
            events_connected: ev_c,
            snapshot_ready: self.snapshot_ready.load(Ordering::Acquire),
            seq: self.seq.load(Ordering::Acquire),
            terminal_count: count,
            last_event_ms: self.last_event_ms.load(Ordering::Acquire),
            reconnects: self.reconnects.load(Ordering::Acquire),
            socket_path: self.socket_path.to_string_lossy().into_owned(),
        }
    }

    pub async fn list_snapshot_arc(&self) -> Arc<Vec<NormalizedTerminal>> {
        let cached = {
            let guard = self.terminals.read().await;
            guard.cached_all.clone()
        };
        if let Some(arc) = cached {
            return arc;
        }
        let mut guard = self.terminals.write().await;
        if guard.cached_all.is_none() {
            guard.rebuild_caches();
        }
        guard.cached_all.clone().unwrap_or_default()
    }

    pub async fn list_snapshot(&self) -> Vec<NormalizedTerminal> {
        self.list_snapshot_arc().await.as_ref().clone()
    }

    /// Return only non-exited (`live` / active) terminals from the pre-normalized cache.
    pub async fn list_live_snapshot_arc(&self) -> Arc<Vec<NormalizedTerminal>> {
        let cached = {
            let guard = self.terminals.read().await;
            guard.cached_live.clone()
        };
        if let Some(arc) = cached {
            return arc;
        }
        let mut guard = self.terminals.write().await;
        if guard.cached_live.is_none() {
            guard.rebuild_caches();
        }
        guard.cached_live.clone().unwrap_or_default()
    }

    pub async fn list_live_snapshot(&self) -> Vec<NormalizedTerminal> {
        self.list_live_snapshot_arc().await.as_ref().clone()
    }

    pub async fn get_snapshot(&self, id_or_name: &str) -> Option<NormalizedTerminal> {
        let wanted = id_or_name.trim();
        if wanted.is_empty() || wanted == "—" {
            return None;
        }
        if let Some(norm) = self.terminals.read().await.normalized.get(wanted)
            && norm.state.as_deref() == Some("live")
        {
            return Some(norm.clone());
        }
        find_terminal_by_id(&self.list_snapshot_arc().await, wanted).cloned()
    }

    /// Perform a bounded one-shot JSON-RPC call directly to `herdr-core` (for fresh fallback).
    pub async fn rpc_call(
        &self,
        method: &str,
        params: Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value, CoreRpcError> {
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_RPC_TIMEOUT_MS));
        let fut = async {
            let stream = UnixStream::connect(&self.socket_path).await.map_err(|e| {
                self.rpc_connected.store(false, Ordering::Release);
                CoreRpcError::core_unavailable(format!(
                    "连接 herdr-core 失败 ({}): {e}",
                    self.socket_path.display()
                ))
            })?;
            self.rpc_connected.store(true, Ordering::Release);
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();

            let hello_req = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {}});
            writer
                .write_all(format!("{hello_req}\n").as_bytes())
                .await
                .map_err(|e| CoreRpcError::core_unavailable(format!("写入 herdr hello 失败: {e}")))?;

            // Wait for id=1 hello reply
            loop {
                let Some(line) = lines
                    .next_line()
                    .await
                    .map_err(|e| CoreRpcError::core_unavailable(format!("读取 herdr hello 失败: {e}")))?
                else {
                    return Err(CoreRpcError::core_unavailable("herdr-core 连接提前关闭"));
                };
                if let Ok(val) = serde_json::from_str::<Value>(&line)
                    && val.get("id").and_then(|v| v.as_u64()) == Some(1)
                {
                    break;
                }
            }

            let req = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
            writer
                .write_all(format!("{req}\n").as_bytes())
                .await
                .map_err(|e| CoreRpcError::core_unavailable(format!("写入 herdr RPC 失败: {e}")))?;

            loop {
                let Some(line) = lines
                    .next_line()
                    .await
                    .map_err(|e| CoreRpcError::core_unavailable(format!("读取 herdr RPC 失败: {e}")))?
                else {
                    return Err(CoreRpcError::core_unavailable("herdr-core 连接关闭"));
                };
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if val.get("id").and_then(|v| v.as_u64()) != Some(2) {
                    continue;
                }
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("herdr-core RPC error");
                    let lower = msg.to_ascii_lowercase();
                    let is_not_found = err
                        .get("data")
                        .and_then(|d| d.get("kind"))
                        .and_then(|v| v.as_str())
                        == Some("not_found")
                        || lower.contains("not found")
                        || lower.contains("not_found")
                        || lower.contains("no terminal")
                        || msg.contains("不存在")
                        || msg.contains("未找到");
                    return Err(if is_not_found {
                        CoreRpcError::not_found(msg)
                    } else {
                        CoreRpcError::core_unavailable(msg)
                    });
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| CoreRpcError::core_unavailable(format!("herdr-core {method} 超时")))?
    }

    /// Start background event subscription loop with `200ms..5s` exponential backoff.
    pub fn spawn_background(self: &Arc<Self>) {
        let adapter = Arc::clone(self);
        tokio::spawn(async move {
            let mut attempt: u32 = 0;
            while !adapter.stopped.load(Ordering::Acquire) {
                match adapter.run_event_session().await {
                    Ok(()) => {
                        attempt = 0;
                    }
                    Err(_) => {
                        attempt = attempt.saturating_add(1);
                    }
                }
                adapter.events_connected.store(false, Ordering::Release);
                adapter.rpc_connected.store(false, Ordering::Release);
                adapter.snapshot_ready.store(false, Ordering::Release);
                if adapter.stopped.load(Ordering::Acquire) {
                    break;
                }
                adapter.reconnects.fetch_add(1, Ordering::Relaxed);
                let shift = attempt.min(10);
                let delay = (RECONNECT_BASE_MS.saturating_mul(1u64 << shift)).min(RECONNECT_MAX_MS);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        });
    }

    async fn run_event_session(&self) -> Result<(), String> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| e.to_string())?;
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {}});
        writer
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        // Wait for hello
        while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
            if let Ok(val) = serde_json::from_str::<Value>(&line)
                && val.get("id").and_then(|v| v.as_u64()) == Some(1)
            {
                break;
            }
        }
        self.rpc_connected.store(true, Ordering::Release);

        let sub = json!({"jsonrpc": "2.0", "id": 2, "method": "events.subscribe", "params": {}});
        writer
            .write_all(format!("{sub}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        while !self.stopped.load(Ordering::Acquire) {
            let line_opt = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
                .await
                .map_err(|_| "event read idle timeout".to_string())?
                .map_err(|e| e.to_string())?;
            let Some(line) = line_opt else {
                return Err("herdr event stream EOF".to_string());
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if msg.get("id").and_then(|v| v.as_u64()) == Some(2) {
                if let Some(res) = msg.get("result") {
                    self.apply_snapshot(res).await;
                    self.events_connected.store(true, Ordering::Release);
                    let _ = self.event_tx.send(HerdrEventNotice {
                        kind: "snapshot".to_string(),
                        address: None,
                        seq: self.seq.load(Ordering::Acquire),
                    });
                }
                continue;
            }
            if let Some(method) = msg.get("method").and_then(|v| v.as_str()) {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                match method {
                    "heartbeat" => {
                        self.last_event_ms.store(now_ms(), Ordering::Release);
                    }
                    "missed" => {
                        self.apply_snapshot(&params).await;
                        let _ = self.event_tx.send(HerdrEventNotice {
                            kind: "missed".to_string(),
                            address: None,
                            seq: self.seq.load(Ordering::Acquire),
                        });
                    }
                    "event" => {
                        self.last_event_ms.store(now_ms(), Ordering::Release);
                        let addr = self.apply_event(&params).await;
                        let kind = params
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("event")
                            .to_string();
                        let _ = self.event_tx.send(HerdrEventNotice {
                            kind,
                            address: addr,
                            seq: self.seq.load(Ordering::Acquire),
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub async fn apply_snapshot(&self, result: &Value) {
        let list = result
            .as_array()
            .or_else(|| result.get("terminals").and_then(|v| v.as_array()));
        let mut store = HerdrStore::default();
        if let Some(arr) = list {
            for raw in arr {
                if let Some(addr) = raw
                    .get("address")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let norm = normalize_terminal(raw);
                    store.raw.insert(addr.to_string(), raw.clone());
                    store.normalized.insert(addr.to_string(), norm);
                }
            }
        }
        store.rebuild_caches();
        let snap_seq = result
            .get("seq")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        *self.terminals.write().await = store;
        self.seq.store(snap_seq, Ordering::Release);
        self.last_event_ms.store(now_ms(), Ordering::Release);
        self.snapshot_ready.store(true, Ordering::Release);
    }

    pub async fn apply_event(&self, params: &Value) -> Option<String> {
        let cur_seq = self.seq.load(Ordering::Acquire);
        if let Some(ev_seq) = params.get("seq").and_then(|v| v.as_u64()) {
            if ev_seq <= cur_seq {
                return None;
            }
            self.seq.store(ev_seq, Ordering::Release);
        } else {
            self.seq.fetch_add(1, Ordering::AcqRel);
        }

        let ev_type = params.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let data = params.get("data").and_then(|v| v.as_object());

        let mut record: Option<&Map<String, Value>> = None;
        let mut address: Option<String> = None;

        if let Some(t_obj) = params.get("terminal").and_then(|v| v.as_object()) {
            record = Some(t_obj);
            address = t_obj
                .get("address")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
        } else if let Some(t_str) = params.get("terminal").and_then(|v| v.as_str())
            && !t_str.is_empty()
        {
            address = Some(t_str.to_string());
        }

        if let Some(rec) = data.and_then(|d| d.get("record")).and_then(|v| v.as_object()) {
            record = Some(rec);
            if address.is_none() {
                address = rec
                    .get("address")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
            }
        }
        if record.is_none()
            && matches!(ev_type, "created" | "restarted")
            && data.and_then(|d| d.get("address")).is_some()
        {
            record = data;
        }
        if address.is_none() {
            address = data
                .and_then(|d| d.get("address"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .or_else(|| {
                    data.and_then(|d| d.get("terminal"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .or_else(|| {
                    data.and_then(|d| d.get("terminal"))
                        .and_then(|v| v.get("address"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                });
        }
        let addr = address?;

        let mut store = self.terminals.write().await;
        if ev_type == "removed" {
            store.raw.remove(&addr);
            store.normalized.remove(&addr);
            store.cached_all = None;
            store.cached_live = None;
            return Some(addr);
        }

        let mut next = store
            .raw
            .get(&addr)
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        next.entry("address".to_string())
            .or_insert_with(|| Value::String(addr.clone()));

        if let Some(rec) = record {
            for (k, v) in rec {
                next.insert(k.clone(), v.clone());
            }
        }

        match ev_type {
            "created" | "restarted" => {
                if record.is_none() {
                    next.insert("state".to_string(), Value::String("live".to_string()));
                    if let Some(d) = data {
                        if let Some(pid) = d.get("pid") {
                            next.insert("pid".to_string(), pid.clone());
                        }
                        copy_lifecycle_fields(&mut next, d);
                    }
                }
            }
            "finished" | "lost" | "exited" => {
                if ev_type == "finished" {
                    next.insert("state".to_string(), Value::String("finished".to_string()));
                } else if ev_type == "exited" {
                    let st = data
                        .and_then(|d| d.get("state"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("exited");
                    next.insert("state".to_string(), Value::String(st.to_string()));
                } else if !next.contains_key("state") {
                    next.insert("state".to_string(), Value::String("live".to_string()));
                }
                if let Some(d) = data {
                    copy_lifecycle_fields(&mut next, d);
                }
            }
            "status" => {
                if let Some(d) = data {
                    if let Some(st) = d.get("status") {
                        next.insert("status".to_string(), st.clone());
                    }
                    if let Some(recs) = d.get("records") {
                        next.insert("records".to_string(), recs.clone());
                    }
                    if let Some(rep) = d.get("reported") {
                        next.insert("reported".to_string(), rep.clone());
                    }
                    if let Some(ms) = d.get("status_ms").or_else(|| d.get("statusMs")) {
                        next.insert("status_ms".to_string(), ms.clone());
                        next.insert("statusMs".to_string(), ms.clone());
                    }
                    if let Some(app) = d
                        .get("status")
                        .and_then(|s| s.get("app"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                    {
                        next.insert("agent".to_string(), Value::String(app.to_string()));
                    }
                }
            }
            "turn" => {
                if let Some(d) = data {
                    if let Some(t) = d.get("turn") {
                        next.insert("turn".to_string(), t.clone());
                    }
                    if let Some(st) = d.get("state").and_then(|v| v.as_str()) {
                        let mut status_obj = next
                            .get("status")
                            .and_then(|v| v.as_object())
                            .cloned()
                            .unwrap_or_default();
                        status_obj.insert("state".to_string(), Value::String(st.to_string()));
                        next.insert("status".to_string(), Value::Object(status_obj));
                    }
                }
            }
            "title" => {
                if let Some(t) = data.and_then(|d| d.get("title")) {
                    next.insert("title".to_string(), t.clone());
                }
            }
            "labels" => {
                if let Some(l) = data.and_then(|d| d.get("labels")) {
                    if l.is_object() {
                        next.insert("labels".to_string(), l.clone());
                    } else if l.is_null() {
                        next.insert("labels".to_string(), Value::Object(Map::new()));
                    }
                }
            }
            "foreground" => {
                let fg_obj = data.and_then(|d| {
                    d.get("foreground")
                        .and_then(|v| v.as_object())
                        .or_else(|| {
                            if d.contains_key("pid")
                                || d.contains_key("argv")
                                || d.contains_key("name")
                            {
                                Some(d)
                            } else {
                                None
                            }
                        })
                });
                next.remove("fgPid");
                next.remove("fgArgv");
                if let Some(fg) = fg_obj {
                    next.insert("foreground".to_string(), Value::Object(fg.clone()));
                    if is_interactive_plain_shell_foreground(fg) {
                        if let Some(name) = fg.get("name").and_then(|v| v.as_str()) {
                            next.insert("agent".to_string(), Value::String(name.trim().to_string()));
                        }
                        next.insert("status".to_string(), Value::Null);
                    }
                } else {
                    next.insert("foreground".to_string(), Value::Null);
                }
            }
            "keep" => {
                if let Some(k) = data
                    .and_then(|d| d.get("keep"))
                    .and_then(|v| v.as_bool())
                    .or_else(|| params.get("data").and_then(|v| v.as_bool()))
                {
                    next.insert("keep".to_string(), Value::Bool(k));
                }
            }
            _ => {}
        }

        let val = Value::Object(next);
        let norm = normalize_terminal(&val);
        store.raw.insert(addr.clone(), val);
        store.normalized.insert(addr.clone(), norm);
        store.cached_all = None;
        store.cached_live = None;
        Some(addr)
    }

    /// Helper for tests: inject synthetic terminal list directly without a live herdr socket.
    pub async fn set_snapshot_for_test(&self, terminals: Vec<Value>) {
        self.apply_snapshot(&json!({ "terminals": terminals, "seq": 1 }))
            .await;
    }

    pub fn collect_live_addresses(terminals: &[NormalizedTerminal]) -> HashSet<String> {
        terminals
            .iter()
            .filter(|t| t.state.as_deref() == Some("live"))
            .filter_map(|t| t.address.clone())
            .collect()
    }
}

/// All normalized identifiers (address + name, excluding empty/`—`) for a terminal
/// (`C1486 §1`, ported 1:1 from legacy `core/l2/resolver.mjs::terminalNames`).
pub fn terminal_names(term: &NormalizedTerminal) -> Vec<String> {
    let mut names = Vec::with_capacity(2);
    for raw in [term.address.as_deref(), term.name.as_deref()] {
        if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty() && *s != "—")
            && !names.iter().any(|existing: &String| existing == s)
        {
            names.push(s.to_string());
        }
    }
    names
}

/// Find a terminal by address or name (`core/l2/resolver.mjs::findTerminalById`).
/// Prefers `live` terminals over dead/exited records sharing the same name (`S2-104`).
pub fn find_terminal_by_id<'a>(
    terminals: &'a [NormalizedTerminal],
    id: &str,
) -> Option<&'a NormalizedTerminal> {
    let wanted = id.trim();
    if wanted.is_empty() || wanted == "—" {
        return None;
    }
    let is_live = |t: &&NormalizedTerminal| t.state.as_deref() == Some("live");
    let addr_eq = |t: &&NormalizedTerminal| t.address.as_deref().map(str::trim) == Some(wanted);
    let name_eq = |t: &&NormalizedTerminal| t.name.as_deref().map(str::trim) == Some(wanted);
    terminals
        .iter()
        .find(|t| is_live(t) && addr_eq(t))
        .or_else(|| terminals.iter().find(|t| is_live(t) && name_eq(t)))
        .or_else(|| terminals.iter().find(addr_eq))
        .or_else(|| terminals.iter().find(name_eq))
}

/// Canonicalize a terminal address or name to its live `address` when present
/// (falls back to trimmed input when not found in `terminals`).
pub fn canonical_terminal_id(terminals: &[NormalizedTerminal], id: &str) -> String {
    let wanted = id.trim();
    if wanted.is_empty() || wanted == "—" {
        return String::new();
    }
    if let Some(t) = find_terminal_by_id(terminals, wanted)
        && let Some(addr) = t.address.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "—")
    {
        return addr.to_string();
    }
    wanted.to_string()
}

/// Match the first non-human roster member whose `hc_term` matches any normalized
/// name/address in `names` (`core/l2/resolver.mjs::findMemberByNames`).
pub fn find_member_by_names<'a>(
    members: &'a [crate::registry::RosterMember],
    names: &[String],
) -> Option<&'a crate::registry::RosterMember> {
    if members.is_empty() || names.is_empty() {
        return None;
    }
    members.iter().find(|m| {
        !m.role.eq_ignore_ascii_case("human")
            && m.hc_term
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "—")
                .is_some_and(|ht| names.iter().any(|n| n == ht))
    })
}

fn copy_lifecycle_fields(target: &mut Map<String, Value>, data: &Map<String, Value>) {
    for key in [
        "reason",
        "signal",
        "finished_ms",
        "finishedMs",
        "exit_code",
        "exitCode",
    ] {
        if let Some(val) = data.get(key) {
            target.insert(key.to_string(), val.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_state_uses_unified_seven_state_vocabulary() {
        let term = normalize_terminal(&json!({
            "address": "t1",
            "state": "live",
            "status": { "state": "idle", "app": "claude" }
        }));
        assert_eq!(compute_effective_state(&term, true, true, 0, false), "idle");
        assert_eq!(
            compute_effective_state(&term, false, false, 2, false),
            "working"
        );

        let agy_term = normalize_terminal(&json!({
            "address": "t2",
            "state": "live",
            "status": { "state": "working", "app": "antigravity" }
        }));
        assert_eq!(
            compute_effective_state(&agy_term, true, true, 0, true),
            "idle"
        );
        assert_eq!(
            compute_effective_state(&agy_term, true, false, 0, true),
            "working"
        );
    }

    #[test]
    fn effective_state_covers_blocked_error_offline_unknown_done_and_string_status() {
        // Offline / non-live terminal states
        for dead in ["exited", "finished", "dead", "closed"] {
            let t = normalize_terminal(&json!({
                "address": "t-off",
                "state": dead,
                "status": "idle"
            }));
            assert_eq!(compute_effective_state(&t, true, true, 1, true), "offline");
        }

        // String-form status values
        let t_blocked = normalize_terminal(&json!({
            "address": "t-blk",
            "state": "live",
            "status": "blocked"
        }));
        assert_eq!(compute_effective_state(&t_blocked, false, false, 0, false), "blocked");

        let t_error = normalize_terminal(&json!({
            "address": "t-err",
            "state": "live",
            "status": "error"
        }));
        assert_eq!(compute_effective_state(&t_error, false, false, 0, false), "error");

        let t_done = normalize_terminal(&json!({
            "address": "t-done",
            "state": "live",
            "status": "done"
        }));
        assert_eq!(compute_effective_state(&t_done, false, false, 0, false), "done");
        assert_eq!(compute_effective_state(&t_done, false, false, 1, false), "working");

        let t_unknown = normalize_terminal(&json!({
            "address": "t-unk",
            "state": "live",
            "status": "mystery_state"
        }));
        assert_eq!(compute_effective_state(&t_unknown, false, false, 0, false), "unknown");

        let t_null = normalize_terminal(&json!({
            "address": "t-null",
            "state": "live",
            "status": null
        }));
        assert_eq!(compute_effective_state(&t_null, false, false, 0, false), "unknown");
    }

    #[test]
    fn resolve_herdr_socket_defaults_to_xdg_runtime_herdr_core() {
        let mut env = HashMap::new();
        env.insert("XDG_RUNTIME_DIR".to_string(), "/run/user/1234".to_string());
        assert_eq!(
            resolve_herdr_socket_path(&env),
            PathBuf::from("/run/user/1234/herdr-core/default.sock")
        );

        let empty_env = HashMap::new();
        let expected_fallback = PathBuf::from(format!(
            "/run/user/{}/herdr-core/default.sock",
            crate::current_uid()
        ));
        assert_eq!(resolve_herdr_socket_path(&empty_env), expected_fallback);

        env.insert("HC_SOCKET".to_string(), "/custom/herdr.sock".to_string());
        assert_eq!(
            resolve_herdr_socket_path(&env),
            PathBuf::from("/custom/herdr.sock")
        );
    }
}
