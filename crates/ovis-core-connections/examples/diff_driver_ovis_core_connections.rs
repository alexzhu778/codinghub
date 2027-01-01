//! NDJSON stdin/stdout differential testing driver for `ovis-core-connections`.
//!
//! Supports 3 sub-drivers selectable via the `target` field on each NDJSON command:
//! - `"connections"` (`ovis_core_connections::connections`)
//! - `"sidebar"` (`ovis_core_connections::sidebar_turns`)
//! - `"acp"` (`ovis_core_connections::acp`)

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use ovis_core_connections::acp::{
    KeeperClient, KeeperClientOptions, KeeperLiveness, KeeperTransport,
};
use ovis_core_connections::clock::ManualClock;
use ovis_core_connections::connections::{
    AdmissionCheck, AttachedPane, ClientId, ClientRole, ConnectionHooks, ConnectionInit,
    ConnectionManager, EndReason, Geometry, SocketTransport, WS_READY_STATE_OPEN, presence_of,
};
use ovis_core_connections::error::{AcpError, ConnectionError};
use ovis_core_connections::sidebar_turns::{
    AgentLookup, SendHandle, SessionSnapshot, SidebarCheckpoint, SidebarDeps, SidebarPane,
    SidebarSend, SidebarTurns, StatusFrame,
};
use serde_json::{Value, json};

struct DriverSocket {
    ready_state: u16,
    buffered: usize,
    queue_on_send: bool,
    refuse_all: bool,
    sent: Vec<Value>,
    closed: Vec<(Option<u16>, Option<String>)>,
}

impl DriverSocket {
    fn new() -> Self {
        Self {
            ready_state: WS_READY_STATE_OPEN,
            buffered: 0,
            queue_on_send: false,
            refuse_all: false,
            sent: Vec::new(),
            closed: Vec::new(),
        }
    }
}

impl SocketTransport for DriverSocket {
    fn ready_state(&self) -> u16 {
        self.ready_state
    }

    fn send(&mut self, data: &str) -> Result<i64, ConnectionError> {
        if self.refuse_all {
            return Ok(0);
        }
        let parsed = serde_json::from_str(data).unwrap_or_else(|_| Value::String(data.to_owned()));
        self.sent.push(parsed);
        if self.queue_on_send {
            self.buffered += data.len();
            Ok(-1)
        } else {
            Ok(data.len() as i64)
        }
    }

    fn buffered_amount(&self) -> usize {
        self.buffered
    }

    fn close(&mut self, code: Option<u16>, reason: Option<&str>) {
        self.closed.push((code, reason.map(str::to_owned)));
    }
}

#[derive(Default)]
struct DriverHooks {
    next_watch_id: u64,
    started_watches: Vec<(u64, ClientId, String, u32, u32)>,
    killed_watches: Vec<u64>,
    events: Vec<String>,
}

impl ConnectionHooks for DriverHooks {
    fn start_watch(
        &mut self,
        client_id: ClientId,
        pane_id: &str,
        geometry: Geometry,
    ) -> Result<u64, ConnectionError> {
        self.next_watch_id += 1;
        let id = self.next_watch_id;
        self.started_watches.push((
            id,
            client_id,
            pane_id.to_owned(),
            geometry.cols,
            geometry.rows,
        ));
        Ok(id)
    }

    fn kill_watch(&mut self, watch_id: u64) {
        self.killed_watches.push(watch_id);
    }

    fn on_pending_close(&mut self, _client_id: ClientId) {
        self.events.push("pending_close".to_owned());
    }

    fn on_detach_claimed(&mut self, _client_id: ClientId) {
        self.events.push("detach_claimed".to_owned());
    }

    fn on_drop_claims(&mut self, _client_id: ClientId) {
        self.events.push("drop_claims".to_owned());
    }

    fn on_relay_close(&mut self, _client_id: ClientId, _code: Option<u16>, _reason: Option<&str>) {
        self.events.push("relay_close".to_owned());
    }

    fn on_unwatch_device(&mut self, _client_id: ClientId) {
        self.events.push("unwatch_device".to_owned());
    }

    fn on_unwatch_gate(&mut self, _client_id: ClientId) {
        self.events.push("unwatch_gate".to_owned());
    }

    fn on_unwatch_lock(&mut self, _client_id: ClientId) {
        self.events.push("unwatch_lock".to_owned());
    }
}

struct DriverSidebarDeps {
    now: i64,
    epoch: String,
    agents: HashMap<String, AgentLookup>,
    revisions: HashMap<String, u64>,
    published: Vec<StatusFrame>,
}

impl DriverSidebarDeps {
    fn new() -> Self {
        Self {
            now: 1_000,
            epoch: "e1".to_owned(),
            agents: HashMap::new(),
            revisions: HashMap::new(),
            published: Vec::new(),
        }
    }
}

impl SidebarDeps for DriverSidebarDeps {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn epoch(&self) -> String {
        self.epoch.clone()
    }

    fn agent(&self, pane: &str) -> AgentLookup {
        self.agents
            .get(pane)
            .cloned()
            .unwrap_or(AgentLookup::Undefined)
    }

    fn revision(&self, pane: &str) -> Option<u64> {
        self.revisions.get(pane).copied()
    }

    fn publish(&mut self, frame: StatusFrame) {
        self.published.push(frame);
    }
}

#[derive(Default)]
struct DriverAcpTransport {
    next_conn: u64,
    writes: Vec<Value>,
}

impl KeeperTransport for DriverAcpTransport {
    fn connect(&mut self, _socket_path: &str) -> Result<u64, AcpError> {
        self.next_conn += 1;
        Ok(self.next_conn)
    }

    fn write_line(&mut self, _conn_id: u64, line: &str) -> Result<(), AcpError> {
        let val = serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.to_owned()));
        self.writes.push(val);
        Ok(())
    }

    fn end(&mut self, _conn_id: u64) {}
    fn destroy(&mut self, _conn_id: u64) {}
}

struct DriverLiveness(bool);
impl KeeperLiveness for DriverLiveness {
    fn is_keeper_running(&self, _root: &str) -> bool {
        self.0
    }
}

struct State {
    clock: ManualClock,
    conn_mgr: ConnectionManager<DriverSocket, DriverHooks>,
    conn_ids: HashMap<String, ClientId>,
    sidebar: SidebarTurns,
    sidebar_deps: DriverSidebarDeps,
    sidebar_handles: HashMap<String, SendHandle>,
    sidebar_checkpoints: HashMap<String, SidebarCheckpoint>,
    acp: Option<KeeperClient<DriverAcpTransport, DriverLiveness>>,
    acp_conn_id: u64,
}

impl State {
    fn new() -> Self {
        Self {
            clock: ManualClock::new(1_000),
            conn_mgr: ConnectionManager::new(DriverHooks::default()),
            conn_ids: HashMap::new(),
            sidebar: SidebarTurns::new(),
            sidebar_deps: DriverSidebarDeps::new(),
            sidebar_handles: HashMap::new(),
            sidebar_checkpoints: HashMap::new(),
            acp: None,
            acp_conn_id: 0,
        }
    }

    fn handle(&mut self, cmd: &Value) -> Value {
        let target = cmd["target"].as_str().unwrap_or("");
        let op = cmd["op"].as_str().unwrap_or("");
        match target {
            "connections" => self.handle_connections(op, cmd),
            "sidebar" => self.handle_sidebar(op, cmd),
            "acp" => self.handle_acp(op, cmd),
            _ => json!({ "error": format!("unknown target: {target}") }),
        }
    }

    fn handle_connections(&mut self, op: &str, cmd: &Value) -> Value {
        match op {
            "reset" => {
                self.clock.set(cmd["now"].as_i64().unwrap_or(1_000));
                self.conn_mgr = ConnectionManager::new(DriverHooks::default());
                self.conn_ids.clear();
                json!({ "ok": true })
            }
            "register" => {
                let key = cmd["key"].as_str().unwrap_or("c1").to_owned();
                let init = ConnectionInit {
                    device_id: cmd["deviceId"].as_str().map(str::to_owned),
                    read_only: cmd["readOnly"].as_bool().unwrap_or(false),
                    open: cmd["open"].as_bool().unwrap_or(false),
                    has_relay: cmd["hasRelay"].as_bool().unwrap_or(false),
                    has_machine_events: cmd["hasMachineEvents"].as_bool().unwrap_or(false),
                    ..Default::default()
                };
                let mut sock = DriverSocket::new();
                sock.queue_on_send = cmd["queueOnSend"].as_bool().unwrap_or(false);
                sock.refuse_all = cmd["refuseAll"].as_bool().unwrap_or(false);
                let id = self.conn_mgr.register(init, sock);
                self.conn_ids.insert(key, id);
                let info = self.conn_mgr.connection_of(id).ok();
                json!({
                    "mode": info.map(|i| i.mode),
                    "roles": info.map(|i| i.roles),
                    "closing": info.map(|i| i.closing),
                })
            }
            "admit" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let check = AdmissionCheck {
                    gate_closed: cmd["gateClosed"].as_bool().unwrap_or(false),
                    device_revoked: cmd["deviceRevoked"].as_bool().unwrap_or(false),
                    can_drive: cmd["canDrive"].as_bool().unwrap_or(true),
                    lock_refused: cmd["lockRefused"].as_bool().unwrap_or(false),
                };
                let ok = self.conn_mgr.admit(id, check, &self.clock).unwrap_or(false);
                json!({
                    "admitted": ok,
                    "mayType": self.conn_mgr.may_type(id).unwrap_or(false),
                    "closedCount": self.conn_mgr.transport(id).map_or(0, |t| t.closed.len()),
                })
            }
            "set_role" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let role = if cmd["role"].as_str() == Some("observe") {
                    ClientRole::Observe
                } else {
                    ClientRole::Interact
                };
                let _ = self.conn_mgr.set_role(id, role);
                let info = self.conn_mgr.connection_of(id).ok();
                json!({
                    "mode": info.map(|i| i.mode),
                    "roles": info.map(|i| i.roles),
                    "mayType": self.conn_mgr.may_type(id).unwrap_or(false),
                })
            }
            "set_chat" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let pane = cmd["pane"].as_str().unwrap_or("p1");
                let interest = cmd["interest"].as_bool().unwrap_or(false);
                let visible_cards = cmd["visibleCards"].as_bool().unwrap_or(false);
                if let Some(&id) = self.conn_ids.get(key)
                    && let Ok(data) = self.conn_mgr.data_mut(id)
                {
                    if interest {
                        data.conversation_interests.insert(pane.to_owned());
                    } else {
                        data.conversation_interests.shift_remove(pane);
                    }
                    data.attached.insert(
                        pane.to_owned(),
                        AttachedPane {
                            keep_size: false,
                            visible_cards,
                            receipt_resume_id: None,
                        },
                    );
                }
                json!({ "chatConnected": self.conn_mgr.chat_connected(pane) })
            }
            "authorize" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                match self.conn_mgr.authorize_socket(id) {
                    Ok(()) => json!({ "ok": true, "code": null }),
                    Err(e) => json!({ "ok": false, "code": e.code() }),
                }
            }
            "send" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let msg = &cmd["message"];
                let res = self.conn_mgr.send(id, msg, &self.clock).unwrap_or(0);
                let backlog = self.conn_mgr.backlog(id).unwrap_or(0);
                let closed = self.conn_mgr.transport(id).map_or(0, |t| t.closed.len());
                json!({ "result": res, "backlog": backlog, "closedCount": closed })
            }
            "drain_buffer" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let bytes = cmd["bytes"].as_u64().unwrap_or(0) as usize;
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                if let Ok(sock) = self.conn_mgr.transport_mut(id) {
                    sock.buffered = sock.buffered.saturating_sub(bytes);
                }
                let backlog = self.conn_mgr.backlog(id).unwrap_or(0);
                json!({ "backlog": backlog })
            }
            "machine_events" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let enabled = cmd["enabled"].as_bool().unwrap_or(false);
                let compact = cmd["compact"].as_bool().unwrap_or(false);
                let notify = cmd["notify"].as_bool().unwrap_or(false);
                let _ = self
                    .conn_mgr
                    .set_machine_events(id, enabled, compact, notify);
                json!({ "active": self.conn_mgr.machine_events_active(id).unwrap_or(false) })
            }
            "push_machine_event" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                if let Some(refuse) = cmd["refuseAll"].as_bool()
                    && let Ok(sock) = self.conn_mgr.transport_mut(id)
                {
                    sock.refuse_all = refuse;
                }
                let before = self.conn_mgr.transport(id).map_or(0, |t| t.sent.len());
                let _ = self
                    .conn_mgr
                    .push_machine_event(id, &cmd["event"], &self.clock);
                let new_sent: Vec<Value> = self
                    .conn_mgr
                    .transport(id)
                    .map(|t| t.sent[before..].to_vec())
                    .unwrap_or_default();
                json!({
                    "active": self.conn_mgr.machine_events_active(id).unwrap_or(false),
                    "sent": new_sent,
                })
            }
            "drain_machine_events" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                if let Some(refuse) = cmd["refuseAll"].as_bool()
                    && let Ok(sock) = self.conn_mgr.transport_mut(id)
                {
                    sock.refuse_all = refuse;
                }
                let before = self.conn_mgr.transport(id).map_or(0, |t| t.sent.len());
                let _ = self.conn_mgr.drain_machine_events(id, &self.clock);
                let new_sent: Vec<Value> = self
                    .conn_mgr
                    .transport(id)
                    .map(|t| t.sent[before..].to_vec())
                    .unwrap_or_default();
                json!({ "sent": new_sent })
            }
            "watch" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let pane = cmd["pane"].as_str().unwrap_or("p1");
                let cols = cmd["cols"].as_u64().unwrap_or(80) as u32;
                let rows = cmd["rows"].as_u64().unwrap_or(24) as u32;
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let before_sent = self.conn_mgr.transport(id).map_or(0, |t| t.sent.len());
                let _ = self
                    .conn_mgr
                    .watch_pane(id, pane, Geometry { cols, rows }, &self.clock);
                let new_sent: Vec<Value> = self
                    .conn_mgr
                    .transport(id)
                    .map(|t| t.sent[before_sent..].to_vec())
                    .unwrap_or_default();
                json!({
                    "startedCount": self.conn_mgr.hooks().started_watches.len(),
                    "killedCount": self.conn_mgr.hooks().killed_watches.len(),
                    "sent": new_sent,
                })
            }
            "unwatch" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let pane = cmd["pane"].as_str().unwrap_or("p1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let _ = self.conn_mgr.unwatch_pane(id, pane);
                json!({ "killedCount": self.conn_mgr.hooks().killed_watches.len() })
            }
            "watch_exit" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let index = cmd["index"].as_u64().unwrap_or(0) as usize;
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let before_sent = self.conn_mgr.transport(id).map_or(0, |t| t.sent.len());
                if let Some((wid, owner_id, pane_id, _, _)) =
                    self.conn_mgr.hooks().started_watches.get(index).cloned()
                {
                    let _ = self
                        .conn_mgr
                        .on_watch_exited(owner_id, &pane_id, wid, &self.clock);
                }
                let new_sent: Vec<Value> = self
                    .conn_mgr
                    .transport(id)
                    .map(|t| t.sent[before_sent..].to_vec())
                    .unwrap_or_default();
                json!({
                    "startedCount": self.conn_mgr.hooks().started_watches.len(),
                    "sent": new_sent,
                })
            }
            "end" => {
                let key = cmd["key"].as_str().unwrap_or("c1");
                let Some(&id) = self.conn_ids.get(key) else {
                    return json!({ "error": "missing" });
                };
                let reason = match cmd["reason"].as_str().unwrap_or("closed") {
                    "stalled" => EndReason::Stalled,
                    "revoked" => EndReason::Revoked,
                    "gated" => EndReason::Gated,
                    _ => EndReason::Closed,
                };
                let _ = self.conn_mgr.end(id, reason);
                json!({
                    "hasClient": self.conn_mgr.has_client(id),
                    "isPresent": self.conn_mgr.is_present(id),
                    "mayType": self.conn_mgr.may_type(id).unwrap_or(false),
                    "closedCount": self.conn_mgr.transport(id).map_or(0, |t| t.closed.len()),
                })
            }
            "presence_of" => {
                let raw = cmd["raw"].as_str().unwrap_or("");
                json!({ "presence": presence_of(raw) })
            }
            _ => json!({ "error": format!("unknown connections op: {op}") }),
        }
    }

    fn handle_sidebar(&mut self, op: &str, cmd: &Value) -> Value {
        match op {
            "reset" => {
                self.sidebar = SidebarTurns::new();
                self.sidebar_deps = DriverSidebarDeps::new();
                self.sidebar_deps.now = cmd["now"].as_i64().unwrap_or(1_000);
                self.sidebar_deps.epoch = cmd["epoch"].as_str().unwrap_or("e1").to_owned();
                self.sidebar_handles.clear();
                self.sidebar_checkpoints.clear();
                json!({ "ok": true })
            }
            "set_env" => {
                if let Some(now) = cmd["now"].as_i64() {
                    self.sidebar_deps.now = now;
                }
                if let Some(ep) = cmd["epoch"].as_str() {
                    self.sidebar_deps.epoch = ep.to_owned();
                }
                if let Some(pane) = cmd["pane"].as_str() {
                    if let Some(ag) = cmd.get("agent") {
                        let lookup = if ag.is_null() {
                            AgentLookup::Null
                        } else if ag.as_str() == Some("__undefined__") {
                            AgentLookup::Undefined
                        } else if let Some(s) = ag.as_str() {
                            AgentLookup::Named(s.to_owned())
                        } else {
                            AgentLookup::Undefined
                        };
                        self.sidebar_deps.agents.insert(pane.to_owned(), lookup);
                    }
                    if let Some(rev) = cmd["revision"].as_u64() {
                        self.sidebar_deps.revisions.insert(pane.to_owned(), rev);
                    }
                }
                json!({ "ok": true })
            }
            "sending" => {
                let handle_key = cmd["handle"].as_str().unwrap_or("h1").to_owned();
                let before_pub = self.sidebar_deps.published.len();
                let send = SidebarSend {
                    pane: cmd["pane"].as_str().unwrap_or("p1").to_owned(),
                    id: cmd["id"].as_str().unwrap_or("s1").to_owned(),
                    agent: cmd["agent"].as_str().unwrap_or("claude").to_owned(),
                    at: cmd["at"].as_i64().unwrap_or(self.sidebar_deps.now),
                    base: cmd["base"].as_u64(),
                };
                if let Some(h) = self.sidebar.sending(&mut self.sidebar_deps, send) {
                    self.sidebar_handles.insert(handle_key, h);
                }
                let published = self.sidebar_deps.published[before_pub..].to_vec();
                json!({ "published": published })
            }
            "confirm" => {
                let handle_key = cmd["handle"].as_str().unwrap_or("h1");
                let before_pub = self.sidebar_deps.published.len();
                if let Some(h) = self.sidebar_handles.get(handle_key).cloned() {
                    self.sidebar.confirm(&mut self.sidebar_deps, &h);
                }
                let published = self.sidebar_deps.published[before_pub..].to_vec();
                json!({ "published": published })
            }
            "frame" => {
                let mut frame = StatusFrame::pane_status(
                    cmd["pane_id"].as_str().unwrap_or("p1"),
                    cmd["agent_status"].as_str().unwrap_or("idle"),
                );
                frame.finish_epoch = cmd["finish_epoch"].as_str().map(str::to_owned);
                let out = self.sidebar.frame(&self.sidebar_deps, frame);
                json!({ "frame": out })
            }
            "apply" => {
                let panes: Vec<SidebarPane> = cmd["panes"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| serde_json::from_value(v.clone()).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                let snap = SessionSnapshot {
                    finish_epoch: cmd["finish_epoch"].as_str().map(str::to_owned),
                    panes,
                };
                let out = self.sidebar.apply(&self.sidebar_deps, snap);
                json!({ "snapshot": out })
            }
            "checkpoint" => {
                let key = cmd["key"].as_str().unwrap_or("cp1").to_owned();
                let cp = self.sidebar.checkpoint();
                self.sidebar_checkpoints.insert(key, cp);
                json!({ "ok": true })
            }
            "observe" => {
                let pane = cmd["pane_id"].as_str().unwrap_or("p1");
                let status = cmd["agent_status"].as_str();
                let rev = cmd["revision"].as_u64();
                let before = cmd["checkpoint"]
                    .as_str()
                    .and_then(|k| self.sidebar_checkpoints.get(k))
                    .cloned();
                let before_pub = self.sidebar_deps.published.len();
                self.sidebar
                    .observe(&mut self.sidebar_deps, pane, status, rev, before.as_ref());
                let published = self.sidebar_deps.published[before_pub..].to_vec();
                json!({ "published": published })
            }
            "ended" => {
                let pane = cmd["pane"].as_str().unwrap_or("p1");
                let id = cmd["id"].as_str().unwrap_or("s1");
                let before_pub = self.sidebar_deps.published.len();
                self.sidebar.ended(&mut self.sidebar_deps, pane, id);
                let published = self.sidebar_deps.published[before_pub..].to_vec();
                json!({ "published": published })
            }
            "vacated" => {
                let pane = cmd["pane"].as_str().unwrap_or("p1");
                self.sidebar.vacated(pane);
                json!({ "ok": true })
            }
            "clear" => {
                self.sidebar.clear();
                json!({ "ok": true })
            }
            _ => json!({ "error": format!("unknown sidebar op: {op}") }),
        }
    }

    fn handle_acp(&mut self, op: &str, cmd: &Value) -> Value {
        match op {
            "reset" => {
                self.clock.set(cmd["now"].as_i64().unwrap_or(1_000));
                let harness = cmd["questionHarness"].as_str().map(str::to_owned);
                let client = KeeperClient::new(
                    "",
                    KeeperClientOptions {
                        question_harness: harness,
                    },
                    DriverAcpTransport::default(),
                    DriverLiveness(true),
                );
                match client {
                    Ok(c) => {
                        self.acp_conn_id = c.active_conn().unwrap_or(0);
                        self.acp = Some(c);
                        json!({ "ok": true })
                    }
                    Err(e) => json!({ "error": e.to_string() }),
                }
            }
            "data" => {
                let chunk = cmd["chunk"].as_str().unwrap_or("");
                if let Some(client) = self.acp.as_mut() {
                    client.on_data(self.acp_conn_id, chunk, &self.clock);
                }
                self.acp_snapshot()
            }
            "answer" => {
                let id = cmd["id"].as_str().unwrap_or("");
                let option_id = cmd["optionId"].as_str().unwrap_or("");
                let immediate = if let Some(client) = self.acp.as_mut() {
                    let h = client.start_answer(id, option_id, &self.clock);
                    client.poll_answer(h)
                } else {
                    None
                };
                let mut snap = self.acp_snapshot();
                snap["immediateOutcome"] = json!(immediate);
                snap
            }
            "close" => {
                if let Some(client) = self.acp.as_mut() {
                    client.close();
                }
                self.acp_snapshot()
            }
            "snapshot" => self.acp_snapshot(),
            _ => json!({ "error": format!("unknown acp op: {op}") }),
        }
    }

    fn acp_snapshot(&mut self) -> Value {
        let Some(client) = self.acp.as_mut() else {
            return json!({ "error": "no acp client" });
        };
        let status = client.status(&self.clock);
        let deltas = client.drain_deltas();
        let pending: Vec<Value> = client
            .pending()
            .into_iter()
            .map(|a| {
                json!({
                    "keeperId": a.keeper_id,
                    "seq": a.seq,
                    "sessionId": a.session_id,
                    "toolCall": a.tool_call,
                    "options": a.options,
                })
            })
            .collect();
        json!({
            "connected": client.connected(),
            "terminalReady": client.terminal_ready(),
            "status": status,
            "session": client.session,
            "model": client.model,
            "sessionMode": client.session_mode,
            "allowAll": client.allow_all,
            "initialPermissions": client.initial_permissions(),
            "turn": client.turn,
            "agentGone": client.agent_gone,
            "malformedRows": client.malformed_rows,
            "pending": pending,
            "deltas": deltas,
        })
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut state = State::new();

    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&raw) {
            Ok(cmd) => state.handle(&cmd),
            Err(e) => json!({ "error": format!("invalid json: {e}") }),
        };
        if let Ok(s) = serde_json::to_string(&resp) {
            let _ = writeln!(out, "{s}");
            let _ = out.flush();
        }
    }
}
