use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use ovis_copilot_ops_and_skills::{
    COPILOT_RPC_TIMEOUT_MS, CopilotForeground, Diagnostic, Endpoint, ForegroundClientPool,
    ForegroundProcHost, HasPid, ListenerIdentity, MAX_HEADER_BYTES, MAX_MESSAGE, MAX_POOL_SIZE,
    Owner, ProcFsError, ProcessFamily, RpcConnection, RpcConnector, RpcFrameDecoder,
    collapse_copilot_launcher, has_ui_server_flag, is_valid_session_id, loopback_host,
    parse_cmdline, parse_proc_stat_family, parse_socket_inode, parse_tcp_table, program_args,
    same_owner,
};
use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::process_owner::{BirthReading, ProcessBirth};
use serde_json::{Value, json};

const SID_A: &str = "42eec6eb-dbb8-403b-a959-bad5a446e598";
const SID_B: &str = "bc54b8db-e1b7-4f23-ba10-223ac686a213";

#[derive(Clone, Debug, PartialEq, Eq)]
struct FakeProc {
    pid: Option<u64>,
    name: String,
}

impl HasPid for FakeProc {
    fn pid(&self) -> Option<u64> {
        self.pid
    }
}

struct MockProcHost {
    platform: Platform,
    current_uid: Option<u32>,
    uids: HashMap<u64, Result<u32, ProcFsError>>,
    births: HashMap<u64, BirthReading>,
    files: HashMap<String, Result<String, ProcFsError>>,
    dirs: HashMap<String, Result<Vec<String>, ProcFsError>>,
    links: HashMap<String, Result<String, ProcFsError>>,
    now: Mutex<u64>,
    gen_counter: Mutex<u64>,
}

impl MockProcHost {
    fn linux(uid: u32) -> Self {
        Self {
            platform: Platform::Linux,
            current_uid: Some(uid),
            uids: HashMap::new(),
            births: HashMap::new(),
            files: HashMap::new(),
            dirs: HashMap::new(),
            links: HashMap::new(),
            now: Mutex::new(1000),
            gen_counter: Mutex::new(0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_proc(
        &mut self,
        pid: u64,
        uid: u32,
        birth: &str,
        argv: &[&str],
        ppid: i64,
        pgrp: i64,
        children: &[u64],
    ) {
        self.uids.insert(pid, Ok(uid));
        self.births.insert(
            pid,
            BirthReading::Identified {
                birth: ProcessBirth {
                    platform: "linux".to_string(),
                    value: birth.to_string(),
                },
            },
        );
        let mut cmdline = argv.join("\0");
        cmdline.push('\0');
        self.files
            .insert(format!("/proc/{pid}/cmdline"), Ok(cmdline));
        self.files.insert(
            format!("/proc/{pid}/stat"),
            Ok(format!(
                "{pid} (copilot) S {ppid} {pgrp} 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100"
            )),
        );
        self.dirs
            .insert(format!("/proc/{pid}/task"), Ok(vec![pid.to_string()]));
        let child_text = children
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        self.files
            .insert(format!("/proc/{pid}/task/{pid}/children"), Ok(child_text));
        self.dirs
            .entry(format!("/proc/{pid}/fd"))
            .or_insert_with(|| Ok(vec![]));
        self.files
            .entry(format!("/proc/{pid}/net/tcp"))
            .or_insert_with(|| Ok("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n".to_string()));
        self.files
            .entry(format!("/proc/{pid}/net/tcp6"))
            .or_insert_with(|| Ok("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n".to_string()));
    }

    fn set_listener_and_accepted(
        &mut self,
        pid: u64,
        hex_addr: &str,
        port: u16,
        listen_inode: &str,
        accepted: Option<(u16, &str)>,
        is_v6: bool,
    ) {
        let mut fds = vec!["3".to_string()];
        self.links.insert(
            format!("/proc/{pid}/fd/3"),
            Ok(format!("socket:[{listen_inode}]")),
        );
        let mut table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n".to_string();
        let zero_addr = if is_v6 {
            "00000000000000000000000000000000"
        } else {
            "00000000"
        };
        table.push_str(&format!(
            "   0: {hex_addr}:{port:04X} {zero_addr}:0000 0A 00000000:00000000 00:00000000 00000000 1000 0 {listen_inode}\n"
        ));
        if let Some((client_port, conn_inode)) = accepted {
            fds.push("4".to_string());
            self.links.insert(
                format!("/proc/{pid}/fd/4"),
                Ok(format!("socket:[{conn_inode}]")),
            );
            table.push_str(&format!(
                "   1: {hex_addr}:{port:04X} {hex_addr}:{client_port:04X} 01 00000000:00000000 00:00000000 00000000 1000 0 {conn_inode}\n"
            ));
        }
        self.dirs.insert(format!("/proc/{pid}/fd"), Ok(fds));
        let empty_hdr = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n".to_string();
        let (key, other) = if is_v6 {
            (
                format!("/proc/{pid}/net/tcp6"),
                format!("/proc/{pid}/net/tcp"),
            )
        } else {
            (
                format!("/proc/{pid}/net/tcp"),
                format!("/proc/{pid}/net/tcp6"),
            )
        };
        self.files.insert(key, Ok(table));
        self.files.insert(other, Ok(empty_hdr));
    }

    fn advance_ms(&self, delta: u64) {
        *self.now.lock().unwrap() += delta;
    }
}

impl ForegroundProcHost for MockProcHost {
    fn platform(&self) -> Platform {
        self.platform
    }
    fn current_uid(&self) -> Option<u32> {
        self.current_uid
    }
    fn proc_uid(&self, pid: u64) -> Result<u32, ProcFsError> {
        self.uids
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| Err(ProcFsError::errno("ENOENT", "missing pid")))
    }
    fn read_process_birth(&self, pid: u64) -> BirthReading {
        self.births
            .get(&pid)
            .cloned()
            .unwrap_or(BirthReading::Absent)
    }
    fn read_bounded_file(&self, path: &str, limit: usize) -> Result<String, ProcFsError> {
        match self.files.get(path) {
            Some(Ok(content)) => {
                if content.len() > limit {
                    Err(ProcFsError::TooLarge)
                } else {
                    Ok(content.clone())
                }
            }
            Some(Err(e)) => Err(e.clone()),
            None => Err(ProcFsError::errno("ENOENT", format!("missing {path}"))),
        }
    }
    fn list_dir(&self, path: &str) -> Result<Vec<String>, ProcFsError> {
        self.dirs
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err(ProcFsError::errno("ENOENT", format!("missing dir {path}"))))
    }
    fn read_link(&self, path: &str) -> Result<String, ProcFsError> {
        self.links
            .get(path)
            .cloned()
            .unwrap_or_else(|| Err(ProcFsError::errno("ENOENT", format!("missing link {path}"))))
    }
    fn now_ms(&self) -> u64 {
        *self.now.lock().unwrap()
    }
    fn sleep_ms(&self, ms: u64) {
        *self.now.lock().unwrap() += ms;
    }
    fn new_generation_id(&self) -> String {
        let mut g = self.gen_counter.lock().unwrap();
        *g += 1;
        format!("gen-{}", *g)
    }
}

fn frame_json(val: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(val).unwrap();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut out = header.into_bytes();
    out.extend_from_slice(&body);
    out
}

#[derive(Clone)]
struct ScriptedConnState {
    local_port: Option<u16>,
    destroyed: bool,
    incoming: VecDeque<Result<Option<Vec<u8>>, Diagnostic>>,
    polled: VecDeque<Result<Option<Vec<u8>>, Diagnostic>>,
    written: Vec<Vec<u8>>,
}

struct ScriptedConn {
    state: Arc<Mutex<ScriptedConnState>>,
}

impl RpcConnection for ScriptedConn {
    fn local_port(&self) -> Option<u16> {
        self.state.lock().unwrap().local_port
    }
    fn is_destroyed(&self) -> bool {
        self.state.lock().unwrap().destroyed
    }
    fn write_all(&mut self, data: &[u8]) -> Result<(), Diagnostic> {
        let mut s = self.state.lock().unwrap();
        if s.destroyed {
            return Err(Diagnostic::RpcFailed);
        }
        s.written.push(data.to_vec());
        Ok(())
    }
    fn read_chunk(&mut self, _timeout_ms: u64) -> Result<Option<Vec<u8>>, Diagnostic> {
        let mut s = self.state.lock().unwrap();
        if s.destroyed {
            return Err(Diagnostic::RpcFailed);
        }
        s.incoming.pop_front().unwrap_or(Ok(None))
    }
    fn poll_available(&mut self) -> Result<Option<Vec<u8>>, Diagnostic> {
        let mut s = self.state.lock().unwrap();
        if s.destroyed {
            return Err(Diagnostic::RpcFailed);
        }
        s.polled.pop_front().unwrap_or(Ok(None))
    }
    fn close(&mut self) {
        self.state.lock().unwrap().destroyed = true;
    }
}

struct ScriptedConnector {
    conns: Mutex<VecDeque<Result<Arc<Mutex<ScriptedConnState>>, Diagnostic>>>,
}

impl ScriptedConnector {
    fn new(states: Vec<Result<Arc<Mutex<ScriptedConnState>>, Diagnostic>>) -> Self {
        Self {
            conns: Mutex::new(states.into()),
        }
    }
}

impl RpcConnector for ScriptedConnector {
    fn connect(
        &self,
        _host: &str,
        _port: u16,
        _timeout_ms: u64,
    ) -> Result<Box<dyn RpcConnection>, Diagnostic> {
        let next = self
            .conns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(Diagnostic::RpcFailed))?;
        Ok(Box::new(ScriptedConn { state: next }))
    }
}

fn make_conn(port: u16, responses: Vec<Vec<u8>>) -> Arc<Mutex<ScriptedConnState>> {
    Arc::new(Mutex::new(ScriptedConnState {
        local_port: Some(port),
        destroyed: false,
        incoming: responses.into_iter().map(|b| Ok(Some(b))).collect(),
        polled: VecDeque::new(),
        written: Vec::new(),
    }))
}

#[test]
fn collapses_npm_launcher_and_child_in_either_order() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "boot:100",
        &[
            "node",
            "/usr/bin/copilot",
            "--ui-server",
            "--model",
            "gpt-5",
        ],
        1,
        100,
        &[200],
    );
    host.add_proc(
        200,
        1000,
        "boot:200",
        &[
            "/opt/copilot-linux/copilot",
            "--ui-server",
            "--model",
            "gpt-5",
        ],
        100,
        100,
        &[],
    );

    let launcher = FakeProc {
        pid: Some(100),
        name: "copilot".to_string(),
    };
    let child = FakeProc {
        pid: Some(200),
        name: "copilot".to_string(),
    };

    assert_eq!(
        collapse_copilot_launcher(&[launcher.clone(), child.clone()], &host).unwrap(),
        vec![launcher.clone()]
    );
    assert_eq!(
        collapse_copilot_launcher(&[child, launcher.clone()], &host).unwrap(),
        vec![launcher]
    );
}

#[test]
fn rejects_non_matching_two_process_sets() {
    let launcher = FakeProc {
        pid: Some(100),
        name: "copilot".to_string(),
    };
    let child = FakeProc {
        pid: Some(200),
        name: "copilot".to_string(),
    };

    // 1. Different UID
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "b:1",
        &["node", "launcher.js", "--ui-server"],
        1,
        100,
        &[200],
    );
    host.add_proc(200, 1001, "b:2", &["copilot", "--ui-server"], 100, 100, &[]);
    assert_eq!(
        collapse_copilot_launcher(&[launcher.clone(), child.clone()], &host)
            .unwrap()
            .len(),
        2
    );

    // 2. Different PGID
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "b:1",
        &["node", "launcher.js", "--ui-server"],
        1,
        100,
        &[200],
    );
    host.add_proc(200, 1000, "b:2", &["copilot", "--ui-server"], 100, 200, &[]);
    assert_eq!(
        collapse_copilot_launcher(&[launcher.clone(), child.clone()], &host)
            .unwrap()
            .len(),
        2
    );

    // 3. Appended child args
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "b:1",
        &["node", "launcher.js", "--ui-server"],
        1,
        100,
        &[200],
    );
    host.add_proc(
        200,
        1000,
        "b:2",
        &["copilot", "--ui-server", "--extra"],
        100,
        100,
        &[],
    );
    assert_eq!(
        collapse_copilot_launcher(&[launcher.clone(), child.clone()], &host)
            .unwrap()
            .len(),
        2
    );

    // 4. Extra sibling child
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "b:1",
        &["node", "launcher.js", "--ui-server"],
        1,
        100,
        &[200, 201],
    );
    host.add_proc(200, 1000, "b:2", &["copilot", "--ui-server"], 100, 100, &[]);
    assert_eq!(
        collapse_copilot_launcher(&[launcher.clone(), child.clone()], &host)
            .unwrap()
            .len(),
        2
    );

    // 5. Auto-update handoff (parent --resume, child --session-id)
    let mut host = MockProcHost::linux(1000);
    host.add_proc(
        100,
        1000,
        "b:1",
        &["node", "launcher.js", "--resume=abc", "--model", "gpt-5"],
        1,
        100,
        &[200],
    );
    host.add_proc(
        200,
        1000,
        "b:2",
        &["copilot", "--session-id", "abc", "--model", "gpt-5"],
        100,
        100,
        &[],
    );
    assert_eq!(
        collapse_copilot_launcher(&[launcher, child], &host)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn rejects_non_launcher_parent_and_three_process_sets() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(100, 1000, "b:1", &["sh", "run.sh", "60"], 1, 100, &[200]);
    host.add_proc(200, 1000, "b:2", &["sleep", "60"], 100, 100, &[]);
    let p1 = FakeProc {
        pid: Some(100),
        name: "sh".to_string(),
    };
    let p2 = FakeProc {
        pid: Some(200),
        name: "sleep".to_string(),
    };
    let p3 = FakeProc {
        pid: Some(300),
        name: "extra".to_string(),
    };

    // Non-node/bun parent never collapses
    assert_eq!(
        collapse_copilot_launcher(&[p1.clone(), p2.clone()], &host)
            .unwrap()
            .len(),
        2
    );
    // 3-process sets never collapse
    assert_eq!(
        collapse_copilot_launcher(&[p1.clone(), p2, p3], &host)
            .unwrap()
            .len(),
        3
    );
    // Duplicate PID never collapses
    assert_eq!(
        collapse_copilot_launcher(&[p1.clone(), p1], &host)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn reads_foreground_session_and_activity_processing_flag() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(500, 1000, "b:500", &["copilot", "--ui-server"], 1, 500, &[]);
    host.set_listener_and_accepted(500, "0100007F", 4321, "9001", Some((55555, "9002")), false);

    // Foreground read (protocolVersion 3)
    let fg_conn = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 3, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"sessionId": SID_A}})),
        ],
    );
    // Activity read (protocolVersion 4)
    let act_conn = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 4, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"processing": true}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 4, "result": {"sessionId": SID_A}})),
        ],
    );

    let connector = ScriptedConnector::new(vec![Ok(fg_conn.clone()), Ok(act_conn)]);
    let mut pool = ForegroundClientPool::new();

    let fg = pool
        .read_copilot_foreground(500, false, &host, &connector)
        .unwrap();
    assert_eq!(
        fg,
        CopilotForeground::Selected {
            session_id: SID_A.to_string(),
            binding: "gen-1:0".to_string(),
            processing: None,
        }
    );
    assert!(pool.copilot_selection_unchanged(500, SID_A, "gen-1:0"));
    assert!(!pool.copilot_selection_unchanged(500, SID_B, "gen-1:0"));

    // Activity pool is separate from foreground pool
    let act = pool
        .read_copilot_foreground(500, true, &host, &connector)
        .unwrap();
    assert_eq!(
        act,
        CopilotForeground::Selected {
            session_id: SID_A.to_string(),
            binding: "gen-2:0".to_string(),
            processing: Some(true),
        }
    );
    assert_eq!(pool.pool_len(false), 1);
    assert_eq!(pool.pool_len(true), 1);
}

#[test]
fn invalidates_selection_on_lifecycle_notification_or_disconnect() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(500, 1000, "b:500", &["copilot", "--ui-server"], 1, 500, &[]);
    host.set_listener_and_accepted(500, "0100007F", 4321, "9001", Some((55555, "9002")), false);

    let conn = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 3, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"sessionId": SID_A}})),
        ],
    );
    let connector = ScriptedConnector::new(vec![Ok(conn.clone())]);
    let mut pool = ForegroundClientPool::new();

    let fg = pool
        .read_copilot_foreground(500, false, &host, &connector)
        .unwrap();
    assert!(matches!(fg, CopilotForeground::Selected { .. }));

    // session.updated does NOT bump revision
    conn.lock()
        .unwrap()
        .polled
        .push_back(Ok(Some(frame_json(&json!({
            "jsonrpc": "2.0",
            "method": "session.lifecycle",
            "params": {"type": "session.updated", "sessionId": SID_A}
        })))));
    assert!(pool.copilot_selection_unchanged(500, SID_A, "gen-1:0"));

    // session.deleted DOES bump revision and invalidates old binding
    conn.lock()
        .unwrap()
        .polled
        .push_back(Ok(Some(frame_json(&json!({
            "jsonrpc": "2.0",
            "method": "session.lifecycle",
            "params": {"type": "session.deleted", "sessionId": SID_A}
        })))));
    assert!(!pool.copilot_selection_unchanged(500, SID_A, "gen-1:0"));
}

#[test]
fn boundary_non_linux_returns_unsupported_platform() {
    let mut host = MockProcHost::linux(1000);
    host.platform = Platform::Darwin;
    let connector = ScriptedConnector::new(vec![]);
    let mut pool = ForegroundClientPool::new();
    assert_eq!(
        pool.read_copilot_foreground(500, false, &host, &connector)
            .unwrap(),
        CopilotForeground::Unavailable {
            diagnostic: Diagnostic::UnsupportedPlatform,
        }
    );
}

#[test]
fn boundary_not_opted_in_and_double_dash_delimiter() {
    let mut host = MockProcHost::linux(1000);
    // --ui-server appears AFTER `--`, so it is NOT opted in
    host.add_proc(
        500,
        1000,
        "b:500",
        &["copilot", "--", "--ui-server"],
        1,
        500,
        &[],
    );
    let connector = ScriptedConnector::new(vec![]);
    let mut pool = ForegroundClientPool::new();
    assert_eq!(
        pool.read_copilot_foreground(500, false, &host, &connector)
            .unwrap(),
        CopilotForeground::Unavailable {
            diagnostic: Diagnostic::NotOptedIn,
        }
    );
    assert!(!has_ui_server_flag(&[
        "copilot".into(),
        "--".into(),
        "--ui-server".into()
    ]));
    assert!(has_ui_server_flag(&[
        "copilot".into(),
        "--ui-server".into(),
        "--".into()
    ]));
}

#[test]
fn boundary_loopback_ipv4_ipv6_and_non_loopback_rejected() {
    assert_eq!(loopback_host("0100007F"), Some("127.0.0.1"));
    assert_eq!(
        loopback_host("00000000000000000000000001000000"),
        Some("::1")
    );
    assert_eq!(loopback_host("00000000"), None);

    // Non-loopback listener is rejected as EndpointUnproved
    let mut host = MockProcHost::linux(1000);
    host.add_proc(500, 1000, "b:500", &["copilot", "--ui-server"], 1, 500, &[]);
    host.set_listener_and_accepted(500, "00000000", 4321, "9001", None, false);
    let connector = ScriptedConnector::new(vec![]);
    let mut pool = ForegroundClientPool::new();
    assert_eq!(
        pool.read_copilot_foreground(500, false, &host, &connector)
            .unwrap(),
        CopilotForeground::Unavailable {
            diagnostic: Diagnostic::EndpointUnproved,
        }
    );

    // IPv6 loopback ::1 is accepted
    host.set_listener_and_accepted(
        500,
        "00000000000000000000000001000000",
        4321,
        "9001",
        Some((55555, "9002")),
        true,
    );
    let conn = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 3, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"sessionId": SID_A}})),
        ],
    );
    let connector = ScriptedConnector::new(vec![Ok(conn)]);
    let res = pool
        .read_copilot_foreground(500, false, &host, &connector)
        .unwrap();
    assert!(matches!(res, CopilotForeground::Selected { .. }));
}

#[test]
fn boundary_rpc_protocol_version_and_activity_rejection_keeps_client() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(500, 1000, "b:500", &["copilot", "--ui-server"], 1, 500, &[]);
    host.set_listener_and_accepted(500, "0100007F", 4321, "9001", Some((55555, "9002")), false);

    // Unsupported protocol version 5
    let bad_proto = make_conn(
        55555,
        vec![frame_json(
            &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 5, "ok": true}}),
        )],
    );
    // Activity rpc_rejected keeps client alive for next read
    let act_conn = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 4, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 3, "error": {"code": -32601, "message": "not found"}}),
            ),
            // Second read on the SAME kept-open client
            frame_json(&json!({"jsonrpc": "2.0", "id": 4, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 5, "result": {"processing": false}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 6, "result": {"sessionId": SID_A}})),
        ],
    );
    let connector = ScriptedConnector::new(vec![Ok(bad_proto), Ok(act_conn)]);
    let mut pool = ForegroundClientPool::new();

    assert_eq!(
        pool.read_copilot_foreground(500, false, &host, &connector)
            .unwrap(),
        CopilotForeground::Unavailable {
            diagnostic: Diagnostic::UnsupportedProtocol,
        }
    );
    assert_eq!(pool.pool_len(false), 0);

    // First activity read gets rpc_rejected, client stays pooled
    assert_eq!(
        pool.read_copilot_foreground(500, true, &host, &connector)
            .unwrap(),
        CopilotForeground::Unavailable {
            diagnostic: Diagnostic::RpcRejected,
        }
    );
    assert_eq!(pool.pool_len(true), 1);

    // Second activity read reuses the same connection and succeeds
    assert_eq!(
        pool.read_copilot_foreground(500, true, &host, &connector)
            .unwrap(),
        CopilotForeground::Selected {
            session_id: SID_A.to_string(),
            binding: "gen-2:0".to_string(),
            processing: Some(false),
        }
    );
}

#[test]
fn boundary_rpc_frame_decoder_limits_and_fragmentation() {
    // 1-byte fragmentation
    let mut dec = RpcFrameDecoder::new();
    let frame = frame_json(&json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}));
    let mut out = None;
    for b in &frame {
        out = dec.feed(&[*b], Some(7)).unwrap();
    }
    assert_eq!(out, Some(json!({"ok": true})));
    assert!(dec.is_empty());

    // Header > 8192 without boundary
    let mut dec = RpcFrameDecoder::new();
    let big_hdr = vec![b'A'; MAX_HEADER_BYTES + 1];
    assert_eq!(dec.feed(&big_hdr, Some(1)), Err(Diagnostic::MalformedRpc));

    // Content-Length > MAX_MESSAGE
    let mut dec = RpcFrameDecoder::new();
    let too_big = format!("Content-Length: {}\r\n\r\n{{}}", MAX_MESSAGE + 1);
    assert_eq!(
        dec.feed(too_big.as_bytes(), Some(1)),
        Err(Diagnostic::MalformedRpc)
    );

    // Duplicate Content-Length header
    let mut dec = RpcFrameDecoder::new();
    let dup = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
    assert_eq!(dec.feed(dup, Some(1)), Err(Diagnostic::MalformedRpc));

    // Response with "method" key is malformed
    let mut dec = RpcFrameDecoder::new();
    let bad_resp = frame_json(&json!({"jsonrpc": "2.0", "id": 1, "method": "oops", "result": {}}));
    assert_eq!(dec.feed(&bad_resp, Some(1)), Err(Diagnostic::MalformedRpc));

    // Invalid UUID in session.lifecycle
    let mut dec = RpcFrameDecoder::new();
    let bad_notif = frame_json(&json!({
        "jsonrpc": "2.0",
        "method": "session.lifecycle",
        "params": {"type": "session.deleted", "sessionId": "not-a-uuid"}
    }));
    assert_eq!(dec.feed(&bad_notif, None), Err(Diagnostic::MalformedRpc));
}

#[test]
fn boundary_proc_parsers_and_owner_identity() {
    assert!(is_valid_session_id(SID_A));
    assert!(is_valid_session_id(&SID_A.to_uppercase()));
    assert!(!is_valid_session_id("short"));
    assert!(!is_valid_session_id("42eec6eb-dbb8-403b-a959-bad5a446e59g"));

    assert_eq!(
        parse_cmdline("node\0app.js\0--ui-server\0"),
        vec!["node", "app.js", "--ui-server"]
    );
    assert_eq!(parse_cmdline(""), Vec::<String>::new());

    assert_eq!(
        program_args(&["node".into(), "-e".into(), "x".into()]),
        None
    );
    assert_eq!(
        program_args(&["bun".into(), "launcher.js".into(), "--ui-server".into()]),
        Some(["--ui-server".to_string()].as_slice())
    );
    assert_eq!(
        program_args(&["/usr/bin/copilot".into(), "--ui-server".into()]),
        Some(["--ui-server".to_string()].as_slice())
    );

    // Comm containing ") "
    let stat = "123 (my ) weird) S 42 42 1 0";
    assert_eq!(
        parse_proc_stat_family(stat),
        Some(ProcessFamily {
            parent: 42,
            group: 42
        })
    );
    assert_eq!(parse_proc_stat_family("malformed"), None);

    assert_eq!(parse_socket_inode("socket:[12345]"), Some("12345"));
    assert_eq!(parse_socket_inode("pipe:[12345]"), None);
    assert_eq!(parse_socket_inode("socket:[abc]"), None);

    let bad_table = "hdr\n0: bad:port 00000000:0000 0A 0 0 0 0 0 0 0\n";
    assert_eq!(
        parse_tcp_table(bad_table),
        Err(Diagnostic::EndpointUnproved)
    );

    let o1 = Owner {
        pid: 1,
        birth: "b:1".into(),
        listener: ListenerIdentity {
            pid: 1,
            birth: "b:1".into(),
        },
        endpoint: Endpoint {
            host: "127.0.0.1".into(),
            address: "0100007F".into(),
            port: 80,
            inode: "9".into(),
        },
    };
    let mut o2 = o1.clone();
    assert!(same_owner(&o1, &o2));
    o2.endpoint.port = 81;
    assert!(!same_owner(&o1, &o2));
    assert_eq!(COPILOT_RPC_TIMEOUT_MS, 2000);
}

#[test]
fn boundary_pool_eviction_idle_timeout_and_max_pool_size() {
    let mut host = MockProcHost::linux(1000);
    host.add_proc(500, 1000, "b:500", &["copilot", "--ui-server"], 1, 500, &[]);
    host.set_listener_and_accepted(500, "0100007F", 4321, "9001", Some((55555, "9002")), false);

    let c1 = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 3, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_A}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"sessionId": SID_A}})),
        ],
    );
    let c2 = make_conn(
        55555,
        vec![
            frame_json(
                &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 3, "ok": true}}),
            ),
            frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID_B}})),
            frame_json(&json!({"jsonrpc": "2.0", "id": 3, "result": {"sessionId": SID_B}})),
        ],
    );
    let connector = ScriptedConnector::new(vec![Ok(c1.clone()), Ok(c2)]);
    let mut pool = ForegroundClientPool::new();

    let first = pool
        .read_copilot_foreground(500, false, &host, &connector)
        .unwrap();
    assert!(matches!(first, CopilotForeground::Selected { .. }));
    assert!(!c1.lock().unwrap().destroyed);

    // Advance past 30s idle timeout -> old connection is evicted and closed, new one opened
    host.advance_ms(30_001);
    let second = pool
        .read_copilot_foreground(500, false, &host, &connector)
        .unwrap();
    assert!(c1.lock().unwrap().destroyed);
    assert_eq!(
        second,
        CopilotForeground::Selected {
            session_id: SID_B.to_string(),
            binding: "gen-2:0".to_string(),
            processing: None,
        }
    );

    pool.forget_copilot_foreground();
    assert_eq!(pool.pool_len(false), 0);
    assert_eq!(MAX_POOL_SIZE, 128);
}
