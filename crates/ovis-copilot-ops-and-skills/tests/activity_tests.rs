use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use ovis_copilot_ops_and_skills::{
    CopilotActivity, CopilotRoster, CopilotSessionSnapshot, CopilotSnapshotPane, Diagnostic,
    ForegroundClientPool, ForegroundProcHost, MAX_CONCURRENT_ACTIVITY_READS, OpsError,
    PaneProcessProvider, ProcFsError, RosterPane, RpcConnection, RpcConnector,
    resolve_copilot_ui_pid, sample_pane_processing,
};
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::process_owner::{BirthReading, ProcessBirth};
use serde_json::{Map, Value, json};

const SID: &str = "42eec6eb-dbb8-403b-a959-bad5a446e598";

struct MockRoster {
    panes: Vec<RosterPane>,
    lifetimes: HashMap<String, u64>,
    herdr: Option<String>,
}

impl MockRoster {
    fn new(herdr: Option<&str>, panes: Vec<RosterPane>) -> Self {
        let lifetimes = panes.iter().map(|p| (p.pane_id.clone(), 1)).collect();
        Self {
            panes,
            lifetimes,
            herdr: herdr.map(str::to_string),
        }
    }
}

impl CopilotRoster for MockRoster {
    fn all(&self) -> Vec<RosterPane> {
        self.panes.clone()
    }
    fn pane(&self, id: &str) -> Option<RosterPane> {
        self.panes.iter().find(|p| p.pane_id == id).cloned()
    }
    fn lifetime(&self, id: &str) -> Option<u64> {
        self.lifetimes.get(id).copied()
    }
    fn herdr_lifetime(&self) -> Option<String> {
        self.herdr.clone()
    }
}

struct MockProcessProvider {
    sequence: Mutex<HashMap<String, VecDeque<Option<PaneProcessInfo>>>>,
}

impl MockProcessProvider {
    fn single(pane_id: &str, procs: Vec<PaneProcessInfoProcess>) -> Self {
        let mut map = HashMap::new();
        let info = PaneProcessInfo {
            foreground_process_group_id: None,
            foreground_processes: procs,
            pane_id: pane_id.to_string(),
            shell_pid: None,
            tty: None,
        };
        map.insert(
            pane_id.to_string(),
            VecDeque::from([Some(info.clone()), Some(info)]),
        );
        Self {
            sequence: Mutex::new(map),
        }
    }
}

impl PaneProcessProvider for MockProcessProvider {
    fn pane_process_info(&self, pane_id: &str) -> Result<Option<PaneProcessInfo>, OpsError> {
        let mut seq = self.sequence.lock().unwrap();
        Ok(seq
            .get_mut(pane_id)
            .and_then(|q| {
                if q.len() > 1 {
                    q.pop_front()
                } else {
                    q.front().cloned()
                }
            })
            .flatten())
    }
}

struct SimpleProcHost {
    files: HashMap<String, String>,
    dirs: HashMap<String, Vec<String>>,
    links: HashMap<String, String>,
    births: HashMap<u64, String>,
    uids: HashMap<u64, u32>,
}

impl SimpleProcHost {
    fn new_launcher_pair(launcher_pid: u64, child_pid: u64, port: u16, client_port: u16) -> Self {
        let mut files = HashMap::new();
        let mut dirs = HashMap::new();
        let mut links = HashMap::new();
        let mut births = HashMap::new();
        let mut uids = HashMap::new();

        uids.insert(launcher_pid, 1000);
        uids.insert(child_pid, 1000);
        births.insert(launcher_pid, format!("boot:{launcher_pid}"));
        births.insert(child_pid, format!("boot:{child_pid}"));

        files.insert(
            format!("/proc/{launcher_pid}/cmdline"),
            "node\0/usr/bin/copilot\0--ui-server\0".to_string(),
        );
        files.insert(
            format!("/proc/{child_pid}/cmdline"),
            "/opt/copilot/copilot\0--ui-server\0".to_string(),
        );
        files.insert(
            format!("/proc/{launcher_pid}/stat"),
            format!("{launcher_pid} (node) S 1 {launcher_pid} 1"),
        );
        files.insert(
            format!("/proc/{child_pid}/stat"),
            format!("{child_pid} (copilot) S {launcher_pid} {launcher_pid} 1"),
        );
        dirs.insert(
            format!("/proc/{launcher_pid}/task"),
            vec![launcher_pid.to_string()],
        );
        files.insert(
            format!("/proc/{launcher_pid}/task/{launcher_pid}/children"),
            child_pid.to_string(),
        );
        dirs.insert(format!("/proc/{launcher_pid}/fd"), vec![]);
        let empty_tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n".to_string();
        files.insert(format!("/proc/{launcher_pid}/net/tcp"), empty_tcp.clone());
        files.insert(format!("/proc/{launcher_pid}/net/tcp6"), empty_tcp.clone());

        dirs.insert(
            format!("/proc/{child_pid}/fd"),
            vec!["3".into(), "4".into()],
        );
        links.insert(format!("/proc/{child_pid}/fd/3"), "socket:[7001]".into());
        links.insert(format!("/proc/{child_pid}/fd/4"), "socket:[7002]".into());
        files.insert(
            format!("/proc/{child_pid}/net/tcp"),
            format!(
                "{empty_tcp}   0: 0100007F:{port:04X} 00000000:0000 0A 0:0 0:0 0 1000 0 7001\n   1: 0100007F:{port:04X} 0100007F:{client_port:04X} 01 0:0 0:0 0 1000 0 7002\n"
            ),
        );
        files.insert(format!("/proc/{child_pid}/net/tcp6"), empty_tcp);

        Self {
            files,
            dirs,
            links,
            births,
            uids,
        }
    }
}

impl ForegroundProcHost for SimpleProcHost {
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn current_uid(&self) -> Option<u32> {
        Some(1000)
    }
    fn proc_uid(&self, pid: u64) -> Result<u32, ProcFsError> {
        self.uids
            .get(&pid)
            .copied()
            .ok_or_else(|| ProcFsError::errno("ENOENT", "no pid"))
    }
    fn read_process_birth(&self, pid: u64) -> BirthReading {
        match self.births.get(&pid) {
            Some(v) => BirthReading::Identified {
                birth: ProcessBirth {
                    platform: "linux".into(),
                    value: v.clone(),
                },
            },
            None => BirthReading::Absent,
        }
    }
    fn read_bounded_file(&self, path: &str, _limit: usize) -> Result<String, ProcFsError> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| ProcFsError::errno("ENOENT", path))
    }
    fn list_dir(&self, path: &str) -> Result<Vec<String>, ProcFsError> {
        self.dirs
            .get(path)
            .cloned()
            .ok_or_else(|| ProcFsError::errno("ENOENT", path))
    }
    fn read_link(&self, path: &str) -> Result<String, ProcFsError> {
        self.links
            .get(path)
            .cloned()
            .ok_or_else(|| ProcFsError::errno("ENOENT", path))
    }
    fn now_ms(&self) -> u64 {
        1000
    }
    fn sleep_ms(&self, _ms: u64) {}
}

fn frame_json(val: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(val).unwrap();
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

struct MockConn {
    port: u16,
    chunks: VecDeque<Vec<u8>>,
    closed: bool,
}

impl RpcConnection for MockConn {
    fn local_port(&self) -> Option<u16> {
        Some(self.port)
    }
    fn is_destroyed(&self) -> bool {
        self.closed
    }
    fn write_all(&mut self, _data: &[u8]) -> Result<(), Diagnostic> {
        Ok(())
    }
    fn read_chunk(&mut self, _timeout_ms: u64) -> Result<Option<Vec<u8>>, Diagnostic> {
        Ok(self.chunks.pop_front())
    }
    fn poll_available(&mut self) -> Result<Option<Vec<u8>>, Diagnostic> {
        Ok(None)
    }
    fn close(&mut self) {
        self.closed = true;
    }
}

struct FixedConnector {
    port: u16,
    processing: bool,
}

impl RpcConnector for FixedConnector {
    fn connect(
        &self,
        _host: &str,
        _port: u16,
        _timeout_ms: u64,
    ) -> Result<Box<dyn RpcConnection>, Diagnostic> {
        Ok(Box::new(MockConn {
            port: self.port,
            chunks: VecDeque::from([
                frame_json(
                    &json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 4, "ok": true}}),
                ),
                frame_json(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": SID}})),
                frame_json(
                    &json!({"jsonrpc": "2.0", "id": 3, "result": {"processing": self.processing}}),
                ),
                frame_json(&json!({"jsonrpc": "2.0", "id": 4, "result": {"sessionId": SID}})),
            ]),
            closed: false,
        }))
    }
}

fn proc_entry(pid: u64, argv: &[&str]) -> PaneProcessInfoProcess {
    PaneProcessInfoProcess {
        argv: Some(argv.iter().map(|s| (*s).to_string()).collect()),
        argv0: None,
        cmdline: None,
        cwd: None,
        name: "copilot".to_string(),
        pid,
    }
}

fn roster_pane(id: &str, term: &str, agent: Option<&str>) -> RosterPane {
    RosterPane {
        pane_id: id.to_string(),
        terminal_id: term.to_string(),
        agent: agent.map(str::to_string),
    }
}

fn snap_pane(id: &str, term: &str, agent: Option<&str>) -> CopilotSnapshotPane {
    CopilotSnapshotPane {
        pane_id: id.to_string(),
        terminal_id: term.to_string(),
        agent: agent.map(str::to_string),
        copilot_processing: None,
        extra: Map::new(),
    }
}

#[test]
fn sample_pane_processing_collapses_launcher_pair_and_reads_activity() {
    let host = SimpleProcHost::new_launcher_pair(100, 200, 4444, 55555);
    let provider = MockProcessProvider::single(
        "own",
        vec![
            proc_entry(200, &["/opt/copilot/copilot", "--ui-server"]),
            proc_entry(100, &["node", "/usr/bin/copilot", "--ui-server"]),
        ],
    );
    let connector = FixedConnector {
        port: 55555,
        processing: true,
    };
    let mut pool = ForegroundClientPool::new();
    assert_eq!(
        sample_pane_processing("own", &provider, &host, &connector, &mut pool),
        Some(true)
    );
}

#[test]
fn sample_pane_processing_returns_none_if_pid_changes_during_read() {
    let host = SimpleProcHost::new_launcher_pair(100, 200, 4444, 55555);
    let mut map = HashMap::new();
    map.insert(
        "own".to_string(),
        VecDeque::from([
            Some(PaneProcessInfo {
                foreground_process_group_id: None,
                foreground_processes: vec![proc_entry(
                    100,
                    &["node", "/usr/bin/copilot", "--ui-server"],
                )],
                pane_id: "own".into(),
                shell_pid: None,
                tty: None,
            }),
            Some(PaneProcessInfo {
                foreground_process_group_id: None,
                foreground_processes: vec![proc_entry(999, &["copilot", "--ui-server"])],
                pane_id: "own".into(),
                shell_pid: None,
                tty: None,
            }),
        ]),
    );
    let provider = MockProcessProvider {
        sequence: Mutex::new(map),
    };
    let connector = FixedConnector {
        port: 55555,
        processing: true,
    };
    let mut pool = ForegroundClientPool::new();
    assert_eq!(
        sample_pane_processing("own", &provider, &host, &connector, &mut pool),
        None
    );
}

#[test]
fn apply_annotates_only_matching_copilot_pane_herdr_and_terminal() {
    let mut activity = CopilotActivity::new(Platform::Linux);
    let roster = MockRoster::new(
        Some("h1"),
        vec![
            roster_pane("p1", "t1", Some("copilot")),
            roster_pane("p2", "t2", Some("claude")),
        ],
    );
    let mut changes = 0;
    activity.tick(&roster, |_| Some(true), || changes += 1, true);
    assert_eq!(changes, 1);

    // Matching herdr and terminal
    let snap = activity.apply(CopilotSessionSnapshot {
        herdr_lifetime: Some("h1".into()),
        panes: vec![
            snap_pane("p1", "t1", Some("copilot")),
            snap_pane("p2", "t2", Some("claude")),
        ],
        extra: Map::new(),
    });
    assert_eq!(snap.panes[0].copilot_processing, Some(true));
    assert_eq!(snap.panes[1].copilot_processing, None);

    // Mismatched herdr lifetime -> not annotated
    let wrong_herdr = activity.apply(CopilotSessionSnapshot {
        herdr_lifetime: Some("h2".into()),
        panes: vec![snap_pane("p1", "t1", Some("copilot"))],
        extra: Map::new(),
    });
    assert_eq!(wrong_herdr.panes[0].copilot_processing, None);

    // Mismatched terminal_id -> not annotated
    let wrong_term = activity.apply(CopilotSessionSnapshot {
        herdr_lifetime: Some("h1".into()),
        panes: vec![snap_pane("p1", "t9", Some("copilot"))],
        extra: Map::new(),
    });
    assert_eq!(wrong_term.panes[0].copilot_processing, None);
}

#[test]
fn boundary_non_linux_and_unwatched_tick_behavior() {
    let mut mac = CopilotActivity::new(Platform::Darwin);
    let roster = MockRoster::new(Some("h1"), vec![roster_pane("p1", "t1", Some("copilot"))]);
    let mut called = false;
    mac.tick(&roster, |_| Some(true), || called = true, true);
    assert!(!called);
    assert_eq!(mac.sample_count(), 0);

    // Linux: watched=false clears samples
    let mut linux = CopilotActivity::new(Platform::Linux);
    linux.tick(&roster, |_| Some(true), || {}, true);
    assert_eq!(linux.sample_count(), 1);
    linux.tick(&roster, |_| Some(true), || {}, false);
    assert_eq!(linux.sample_count(), 0);
}

#[test]
fn boundary_round_robin_cursor_and_max_four_concurrent_reads() {
    assert_eq!(MAX_CONCURRENT_ACTIVITY_READS, 4);
    let panes: Vec<_> = (0..6)
        .map(|i| roster_pane(&format!("p{i}"), "t1", Some("copilot")))
        .collect();
    let roster = MockRoster::new(Some("h1"), panes);
    let mut activity = CopilotActivity::new(Platform::Linux);

    let batch1 = activity.begin_tick(&roster, true);
    let ids1: Vec<_> = batch1.iter().map(|p| p.pane_id.as_str()).collect();
    assert_eq!(ids1, vec!["p0", "p1", "p2", "p3"]);
    assert_eq!(activity.in_flight_count(), 4);

    // While all 4 are in-flight, another begin_tick schedules 0
    assert!(activity.begin_tick(&roster, true).is_empty());

    // Finish 2 reads -> next begin_tick schedules 2 starting at p4
    for item in batch1.into_iter().take(2) {
        activity.finish_read(item, Some(true), &roster);
    }
    assert_eq!(activity.in_flight_count(), 2);
    let batch2 = activity.begin_tick(&roster, true);
    let ids2: Vec<_> = batch2.iter().map(|p| p.pane_id.as_str()).collect();
    assert_eq!(ids2, vec!["p4", "p5"]);
}

#[test]
fn boundary_in_flight_guards_lifetime_herdr_terminal_agent_change() {
    let mut roster = MockRoster::new(
        Some("h1"),
        vec![
            roster_pane("p1", "t1", Some("copilot")),
            roster_pane("p2", "t1", Some("copilot")),
            roster_pane("p3", "t1", Some("copilot")),
            roster_pane("p4", "t1", Some("copilot")),
        ],
    );
    let mut activity = CopilotActivity::new(Platform::Linux);
    let pending = activity.begin_tick(&roster, true);
    assert_eq!(pending.len(), 4);

    // Mutate p1 lifetime, p2 terminal_id, p3 agent
    roster.lifetimes.insert("p1".into(), 2);
    roster.panes[1].terminal_id = "t2".into();
    roster.panes[2].agent = Some("claude".into());

    assert!(!activity.finish_read(pending[0].clone(), Some(true), &roster));
    assert!(!activity.finish_read(pending[1].clone(), Some(true), &roster));
    assert!(!activity.finish_read(pending[2].clone(), Some(true), &roster));

    // Mutate herdr lifetime before p4 finishes
    roster.herdr = Some("h2".into());
    assert!(!activity.finish_read(pending[3].clone(), Some(true), &roster));
    assert_eq!(activity.sample_count(), 0);
    assert_eq!(activity.in_flight_count(), 0);
}

#[test]
fn boundary_forget_and_stop_during_in_flight_read() {
    let roster = MockRoster::new(
        Some("h1"),
        vec![
            roster_pane("p1", "t1", Some("copilot")),
            roster_pane("p2", "t1", Some("copilot")),
        ],
    );
    let mut activity = CopilotActivity::new(Platform::Linux);
    let pending = activity.begin_tick(&roster, true);
    activity.forget("p1");
    assert!(!activity.finish_read(pending[0].clone(), Some(true), &roster));

    activity.stop();
    assert!(!activity.finish_read(pending[1].clone(), Some(true), &roster));
    assert!(activity.begin_tick(&roster, true).is_empty());
}

#[test]
fn boundary_prunes_stale_panes_and_handles_none_clearing_sample() {
    let mut roster = MockRoster::new(
        Some("h1"),
        vec![
            roster_pane("p1", "t1", Some("copilot")),
            roster_pane("p2", "t1", Some("copilot")),
        ],
    );
    let mut activity = CopilotActivity::new(Platform::Linux);
    let changes = Arc::new(Mutex::new(0usize));

    let c = changes.clone();
    activity.tick(
        &roster,
        |_| Some(true),
        move || *c.lock().unwrap() += 1,
        true,
    );
    assert_eq!(*changes.lock().unwrap(), 1);
    assert_eq!(activity.sample_count(), 2);

    // Same values -> no change notification
    let c = changes.clone();
    activity.tick(
        &roster,
        |_| Some(true),
        move || *c.lock().unwrap() += 1,
        true,
    );
    assert_eq!(*changes.lock().unwrap(), 1);

    // Remove p2 from roster and return None for p1 -> p2 pruned, p1 deleted & fires change
    roster.panes.retain(|p| p.pane_id == "p1");
    let c = changes.clone();
    activity.tick(&roster, |_| None, move || *c.lock().unwrap() += 1, true);
    assert_eq!(*changes.lock().unwrap(), 2);
    assert_eq!(activity.sample_count(), 0);
}

#[test]
fn boundary_resolve_copilot_ui_pid_rejects_empty_argv_or_missing_ui_server() {
    let host = SimpleProcHost::new_launcher_pair(100, 200, 4444, 55555);

    // Entry with missing argv fails closed
    let empty_argv = MockProcessProvider::single(
        "p1",
        vec![
            proc_entry(100, &["copilot", "--ui-server"]),
            PaneProcessInfoProcess {
                argv: None,
                argv0: None,
                cmdline: None,
                cwd: None,
                name: "helper".into(),
                pid: 101,
            },
        ],
    );
    assert_eq!(
        resolve_copilot_ui_pid("p1", &empty_argv, &host).unwrap(),
        None
    );

    // Single copilot without --ui-server returns None
    let no_flag = MockProcessProvider::single("p2", vec![proc_entry(100, &["copilot"])]);
    assert_eq!(resolve_copilot_ui_pid("p2", &no_flag, &host).unwrap(), None);
}
