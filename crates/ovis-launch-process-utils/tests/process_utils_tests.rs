//! Edge-case unit tests (>= 5 per module) for the 10 auxiliary modules without upstream unit tests:
//! `agent_process`, `agent_version`, `launched_agents`, `foreground_job`, `process_env`,
//! `process_owner`, `unix_peer`, `codex_executable`, `codex_consumed`, `codex_unix_peer`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ovis_agent_rules::agent_identity::AgentStatus;
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, CommandRunner, Platform};
use ovis_herdr_env::error::CommandError;
use ovis_launch_process_utils::agent_process::{agent_process_in_front, agent_processes};
use ovis_launch_process_utils::agent_version::{
    ByteReader, CommandOpenCodeVersionStore, FileByteReader, OpenCodeVersionStore,
    VERSION_WINDOW_BYTES, VersionSource, store_agent_version, store_agent_version_checked,
};
use ovis_launch_process_utils::codex_consumed::{
    CONSUMED_LIMIT, ConsumedReplay, codex_consumed_fingerprint, codex_consumed_replay,
    remember_codex_consumed,
};
use ovis_launch_process_utils::codex_executable::{
    CodexConversationMode, codex_app_server_socket, codex_args_at, codex_conversation_mode,
    is_codex_executable, is_codex_interpreter, option_value,
};
use ovis_launch_process_utils::codex_unix_peer::{
    CodexUnixPeerInput, codex_unix_peer, parse_codex_unix_peer,
};
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::foreground_job::{
    DarwinProcEntry, DarwinProcessReader, JOB_MAX, ProcFs, RealProcFs, job_processes_below,
    parse_linux_cmdline, parse_linux_stat,
};
use ovis_launch_process_utils::launched_agents::{
    LaunchedAgents, PaneAgentEntry, STARTUP_MS, transcript_source_for_kind,
};
use ovis_launch_process_utils::process_env::{env_entry, ps_environment_line, read_linux_environ};
use ovis_launch_process_utils::process_owner::{
    BirthReading, ProcessOwnerHost, ProcessProbe, legacy_owner_replaced, linux_start_ticks,
    owner_gone, parse_birth, parse_lstart, parse_owner_record, read_process_birth,
};
use ovis_launch_process_utils::unix_peer::{
    descriptor_targets, parse_unix_socket_table, same_descriptors, socket_inodes, ss_inode,
    unix_socket_table,
};
use serde_json::json;
use tempfile::TempDir;

struct StaticRunner {
    code: Option<i32>,
    stdout: String,
    timed_out: bool,
}

impl CommandRunner for StaticRunner {
    fn run(&self, _req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        Ok(CommandOutput {
            code: self.code,
            stdout: self.stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: self.timed_out,
            truncated: false,
        })
    }
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// ============================================================================
// 1. agent_process (6 tests)
// ============================================================================

fn mk_proc(pid: u64, name: &str, argv: Option<&[&str]>) -> PaneProcessInfoProcess {
    PaneProcessInfoProcess {
        argv: argv.map(svec),
        argv0: None,
        cmdline: None,
        cwd: None,
        name: name.to_string(),
        pid,
    }
}

fn mk_info(procs: Vec<PaneProcessInfoProcess>) -> PaneProcessInfo {
    PaneProcessInfo {
        foreground_process_group_id: Some(100),
        foreground_processes: procs,
        pane_id: "p1".to_string(),
        shell_pid: Some(10),
        tty: Some("/dev/pts/1".to_string()),
    }
}

#[test]
fn agent_process_prefers_bound_pid_over_held_and_agent_name() {
    let info = mk_info(vec![
        mk_proc(10, "zsh", Some(&["zsh"])),
        mk_proc(20, "claude", Some(&["/usr/bin/claude"])),
        mk_proc(30, "custom", Some(&["custom"])),
    ]);
    let found = agent_process_in_front(Some(&info), Some("claude"), Some(30), Some(20));
    assert_eq!(found.map(|p| p.pid), Some(30));
}

#[test]
fn agent_process_falls_back_to_held_when_bound_absent() {
    let info = mk_info(vec![
        mk_proc(10, "bash", Some(&["bash"])),
        mk_proc(25, "bun", Some(&["bun", "custom-omo"])),
    ]);
    let found = agent_process_in_front(Some(&info), Some("claude"), Some(999), Some(25));
    assert_eq!(found.map(|p| p.pid), Some(25));
}

#[test]
fn agent_process_prefers_native_binary_before_interpreted_script() {
    let procs = vec![
        mk_proc(11, "node", Some(&["node", "/usr/local/bin/codex"])),
        mk_proc(12, "codex", Some(&["/opt/codex"])),
    ];
    let matched = agent_processes(&procs, "codex");
    assert_eq!(
        matched.iter().map(|p| p.pid).collect::<Vec<_>>(),
        vec![12, 11]
    );
}

#[test]
fn agent_process_matches_omp_and_pi_npm_entries() {
    let procs = vec![
        mk_proc(
            41,
            "bun",
            Some(&[
                "bun",
                "/home/u/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js",
            ]),
        ),
        mk_proc(
            42,
            "node",
            Some(&[
                "node",
                "/home/u/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js",
            ]),
        ),
    ];
    assert_eq!(agent_processes(&procs, "omp")[0].pid, 41);
    assert_eq!(agent_processes(&procs, "pi")[0].pid, 42);
}

#[test]
fn agent_process_never_returns_shell_or_none_agent() {
    let info = mk_info(vec![mk_proc(10, "zsh", Some(&["zsh"]))]);
    assert!(agent_process_in_front(Some(&info), Some("claude"), None, None).is_none());
    assert!(agent_process_in_front(Some(&info), None, None, None).is_none());
    assert!(agent_process_in_front(None, Some("claude"), Some(10), None).is_none());
}

#[test]
fn agent_process_uses_argv0_or_name_when_argv_missing() {
    let mut p = mk_proc(55, "opencode", None);
    p.argv0 = Some("/usr/local/bin/opencode".to_string());
    let info = mk_info(vec![p]);
    assert_eq!(
        agent_process_in_front(Some(&info), Some("opencode"), None, None).map(|x| x.pid),
        Some(55)
    );
}

// ============================================================================
// 2. agent_version (6 tests)
// ============================================================================

struct MemReader(Vec<u8>);
impl ByteReader for MemReader {
    fn size(&self, _path: &Path) -> Result<u64, LaunchProcessError> {
        Ok(self.0.len() as u64)
    }
    fn read(
        &self,
        _path: &Path,
        position: u64,
        length: usize,
    ) -> Result<Vec<u8>, LaunchProcessError> {
        let start = (position as usize).min(self.0.len());
        let end = start.saturating_add(length).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

struct StubOpenCode(Option<String>);
impl OpenCodeVersionStore for StubOpenCode {
    fn session_version(
        &self,
        _path: &Path,
        _session_id: &str,
    ) -> Result<Option<String>, LaunchProcessError> {
        Ok(self.0.clone())
    }
}

#[test]
fn agent_version_reads_codex_session_meta_cli_version() {
    let data = b"{\"type\":\"session_meta\",\"payload\":{\"cli_version\":\"0.171.0\"}}\n{\"type\":\"turn\"}\n";
    let src = VersionSource {
        path: PathBuf::from("rollout.jsonl"),
        session_id: None,
    };
    assert_eq!(
        store_agent_version(Some("codex"), Some(&src), &MemReader(data.to_vec()), None).as_deref(),
        Some("0.171.0")
    );
}

#[test]
fn agent_version_reads_truncated_codex_session_meta_beyond_64kib() {
    let prefix = r#"{"type":"session_meta","payload":{"cli_version":"0.175.2","instructions":""#;
    let mut buf = prefix.as_bytes().to_vec();
    buf.resize(VERSION_WINDOW_BYTES + 100, b'x');
    let src = VersionSource {
        path: PathBuf::from("huge.jsonl"),
        session_id: None,
    };
    assert_eq!(
        store_agent_version(Some("codex"), Some(&src), &MemReader(buf), None).as_deref(),
        Some("0.175.2")
    );
}

#[test]
fn agent_version_reads_claude_last_version_and_drops_partial_head_line() {
    let mut buf = vec![b'z'; VERSION_WINDOW_BYTES];
    buf.extend_from_slice(
        b"\n{\"version\":\"2.1.100\"}\n{\"no_version\":true}\n{\"version\":\"2.1.330\"}\n",
    );
    let src = VersionSource {
        path: PathBuf::from("claude.jsonl"),
        session_id: None,
    };
    assert_eq!(
        store_agent_version(Some("claude"), Some(&src), &MemReader(buf), None).as_deref(),
        Some("2.1.330")
    );
}

#[test]
fn agent_version_reads_opencode_via_store_and_command_runner() {
    let src = VersionSource {
        path: PathBuf::from("opencode.db"),
        session_id: Some("sess-1".to_string()),
    };
    let store = StubOpenCode(Some("1.4.0".to_string()));
    assert_eq!(
        store_agent_version(Some("opencode"), Some(&src), &FileByteReader, Some(&store)).as_deref(),
        Some("1.4.0")
    );

    let runner = StaticRunner {
        code: Some(0),
        stdout: " 1.5.2\n".to_string(),
        timed_out: false,
    };
    let cmd_store = CommandOpenCodeVersionStore::new(&runner, "opencode-ver");
    assert_eq!(
        store_agent_version(
            Some("opencode"),
            Some(&src),
            &FileByteReader,
            Some(&cmd_store)
        )
        .as_deref(),
        Some("1.5.2")
    );
}

#[test]
fn agent_version_rejects_malformed_version_strings_and_unknown_agents() {
    let data = b"{\"type\":\"session_meta\",\"payload\":{\"cli_version\":\"dev-build\"}}\n";
    let src = VersionSource {
        path: PathBuf::from("rollout.jsonl"),
        session_id: None,
    };
    assert_eq!(
        store_agent_version(Some("codex"), Some(&src), &MemReader(data.to_vec()), None),
        None
    );
    assert_eq!(
        store_agent_version(Some("grok"), Some(&src), &MemReader(data.to_vec()), None),
        None
    );
}

#[test]
fn agent_version_checked_propagates_io_error_for_missing_file() {
    let src = VersionSource {
        path: PathBuf::from("/nonexistent-ovis-path/missing.jsonl"),
        session_id: None,
    };
    let err = store_agent_version_checked(Some("claude"), Some(&src), &FileByteReader, None);
    assert!(matches!(err, Err(LaunchProcessError::Io { .. })));
    assert_eq!(
        store_agent_version(Some("claude"), Some(&src), &FileByteReader, None),
        None
    );
}

// ============================================================================
// 3. launched_agents (6 tests)
// ============================================================================

#[test]
fn launched_agents_settles_working_and_done_to_idle_during_startup() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "codex", 1_000);
    assert_eq!(
        reg.settle("p1", AgentStatus::Working, 5_000),
        AgentStatus::Idle
    );
    assert_eq!(
        reg.settle("p1", AgentStatus::Done, 6_000),
        AgentStatus::Idle
    );
    // Blocked is preserved even while unbegun (e.g., Claude folder prompt)
    reg.launched("p2", "claude", 1_000);
    assert_eq!(
        reg.settle("p2", AgentStatus::Blocked, 5_000),
        AgentStatus::Blocked
    );
}

#[test]
fn launched_agents_begins_after_resting_and_becoming_busy() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "claude", 1_000);
    let u = reg.not_begun("p1", Some(AgentStatus::Idle), 2_000).unwrap();
    assert_eq!(u.source, "claude-transcript");
    assert_eq!(u.history_id, "unwritten:launch:p1:1");
    // Now busy after resting -> begun (returns None and forgets)
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Working), 3_000)
            .is_none()
    );
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Idle), 4_000)
            .is_none()
    );
}

#[test]
fn launched_agents_expires_after_startup_ms_when_busy() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "codex", 1_000);
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Working), 1_000 + STARTUP_MS)
            .is_some()
    );
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Working), 1_000 + STARTUP_MS + 1)
            .is_none()
    );
}

#[test]
fn launched_agents_started_panes_respects_aliases_and_forgets_changed_panes() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "claude", 1_000);
    reg.launched("p2", "codex", 1_000);
    reg.launched("p3", "opencode", 1_000);

    let mut aliases = HashMap::new();
    aliases.insert("claude".to_string(), svec(&["claude-code"]));

    let panes = vec![
        PaneAgentEntry {
            pane_id: "p1".to_string(),
            agent: Some("claude-code".to_string()),
        },
        PaneAgentEntry {
            pane_id: "p2".to_string(),
            agent: Some("pi".to_string()), // switched kind
        },
        PaneAgentEntry {
            pane_id: "p3".to_string(),
            agent: None, // no agent
        },
    ];
    let kept = reg.started_panes(&panes, &aliases);
    assert!(kept.contains("p1"));
    assert!(!kept.contains("p2"));
    assert!(!kept.contains("p3"));
}

#[test]
fn launched_agents_unknown_kind_clears_previous_unwritten_entry() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "codex", 1_000);
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Idle), 1_500)
            .is_some()
    );
    reg.launched("p1", "zcode", 2_000);
    assert!(transcript_source_for_kind("zcode").is_none());
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Idle), 2_500)
            .is_none()
    );
}

#[test]
fn launched_agents_forget_and_clear_reset_state() {
    let mut reg = LaunchedAgents::new();
    reg.launched("p1", "pi", 1_000);
    reg.launched("p2", "omp", 1_000);
    reg.forget("p1");
    assert!(
        reg.not_begun("p1", Some(AgentStatus::Idle), 1_500)
            .is_none()
    );
    assert!(
        reg.not_begun("p2", Some(AgentStatus::Idle), 1_500)
            .is_some()
    );
    reg.clear();
    assert!(
        reg.not_begun("p2", Some(AgentStatus::Idle), 1_500)
            .is_none()
    );
}

// ============================================================================
// 4. foreground_job (6 tests)
// ============================================================================

struct MockProcFs {
    stats: HashMap<u32, String>,
    tasks: HashMap<u32, Vec<String>>,
    children: HashMap<(u32, String), String>,
    cmdlines: HashMap<u32, String>,
    fail_first_task_read: AtomicUsize,
}

impl ProcFs for MockProcFs {
    fn read_stat(&self, pid: u32) -> Result<String, LaunchProcessError> {
        self.stats
            .get(&pid)
            .cloned()
            .ok_or_else(|| LaunchProcessError::MalformedStat {
                message: "missing".to_string(),
            })
    }
    fn list_tasks(&self, pid: u32) -> Result<Vec<String>, LaunchProcessError> {
        if self.fail_first_task_read.swap(0, Ordering::Relaxed) > 0 {
            return Err(LaunchProcessError::MalformedStat {
                message: "transient thread exit".to_string(),
            });
        }
        Ok(self.tasks.get(&pid).cloned().unwrap_or_default())
    }
    fn read_task_children(&self, pid: u32, tid: &str) -> Result<String, LaunchProcessError> {
        Ok(self
            .children
            .get(&(pid, tid.to_string()))
            .cloned()
            .unwrap_or_default())
    }
    fn read_cmdline(&self, pid: u32) -> Result<String, LaunchProcessError> {
        Ok(self.cmdlines.get(&pid).cloned().unwrap_or_default())
    }
}

struct MockDarwin {
    entries: Vec<DarwinProcEntry>,
    argvs: HashMap<u32, Vec<String>>,
}

impl DarwinProcessReader for MockDarwin {
    fn process_group(&self, _pid: u32) -> Option<Vec<DarwinProcEntry>> {
        Some(self.entries.clone())
    }
    fn argv(&self, pid: u32) -> Option<Vec<String>> {
        self.argvs.get(&pid).cloned()
    }
}

#[test]
fn foreground_job_parse_linux_stat_handles_spaces_and_parens_in_comm() {
    let stat = parse_linux_stat("42 (my (app) v2) S 10 55 10 0").unwrap();
    assert_eq!(stat.name, "my (app) v2");
    assert_eq!(stat.parent, 10);
    assert_eq!(stat.group, 55);
    assert!(parse_linux_stat("invalid").is_err());
}

#[test]
fn foreground_job_parse_linux_cmdline_drops_trailing_nul() {
    assert_eq!(
        parse_linux_cmdline("node\0/usr/bin/codex\0--model\0o3\0"),
        svec(&["node", "/usr/bin/codex", "--model", "o3"])
    );
    assert_eq!(parse_linux_cmdline(""), Vec::<String>::new());
}

#[test]
fn foreground_job_linux_bfs_filters_process_group_and_retries_thread_read() {
    let mut stats = HashMap::new();
    stats.insert(100, "100 (sh) S 1 100 100".to_string());
    stats.insert(101, "101 (node) S 100 100 100".to_string());
    stats.insert(102, "102 (bg) S 100 200 100".to_string()); // different pgrp
    stats.insert(103, "103 (claude) S 101 100 100".to_string());

    let mut tasks = HashMap::new();
    tasks.insert(100, svec(&["100"]));
    tasks.insert(101, svec(&["101"]));
    tasks.insert(103, svec(&["103"]));

    let mut children = HashMap::new();
    children.insert((100, "100".to_string()), "101 102".to_string());
    children.insert((101, "101".to_string()), "103".to_string());

    let mut cmdlines = HashMap::new();
    cmdlines.insert(101, "node\0launcher.js\0".to_string());
    cmdlines.insert(103, "claude\0--effort\0high\0".to_string());

    let fs_mock = MockProcFs {
        stats,
        tasks,
        children,
        cmdlines,
        fail_first_task_read: AtomicUsize::new(1),
    };

    let below = job_processes_below(100, Platform::Linux, &fs_mock, None).unwrap();
    assert_eq!(below.len(), 2);
    assert_eq!(below[0].pid, 101);
    assert_eq!(below[1].pid, 103);
    assert_eq!(below[1].argv, svec(&["claude", "--effort", "high"]));
}

#[test]
fn foreground_job_darwin_traverses_children_nearest_first() {
    let darwin = MockDarwin {
        entries: vec![
            DarwinProcEntry {
                pid: 10,
                parent: 1,
                name: "sh".to_string(),
            },
            DarwinProcEntry {
                pid: 20,
                parent: 10,
                name: "node".to_string(),
            },
            DarwinProcEntry {
                pid: 30,
                parent: 20,
                name: "codex".to_string(),
            },
        ],
        argvs: HashMap::from([(30, svec(&["codex", "--model", "o3"]))]),
    };
    let empty_proc = RealProcFs::new("/nonexistent");
    let below = job_processes_below(10, Platform::Darwin, &empty_proc, Some(&darwin)).unwrap();
    assert_eq!(
        below.iter().map(|p| p.pid).collect::<Vec<_>>(),
        vec![20, 30]
    );
    assert_eq!(below[1].argv, svec(&["codex", "--model", "o3"]));
}

#[test]
fn foreground_job_rejects_invalid_pid_and_windows_platform() {
    let proc_fs = RealProcFs::new("/nonexistent");
    assert!(job_processes_below(0, Platform::Linux, &proc_fs, None).is_none());
    assert!(job_processes_below(-5, Platform::Linux, &proc_fs, None).is_none());
    assert!(job_processes_below(100, Platform::Win32, &proc_fs, None).is_none());
}

#[test]
fn foreground_job_respects_job_max_constant_and_real_procfs_tempdir() {
    assert_eq!(JOB_MAX, 256);
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("10/task/10")).unwrap();
    fs::write(tmp.path().join("10/stat"), "10 (sh) S 1 10 10").unwrap();
    fs::write(tmp.path().join("10/task/10/children"), "20").unwrap();
    fs::create_dir_all(tmp.path().join("20/task/20")).unwrap();
    fs::write(tmp.path().join("20/stat"), "20 (pi) S 10 10 10").unwrap();
    fs::write(tmp.path().join("20/task/20/children"), "").unwrap();
    fs::write(tmp.path().join("20/cmdline"), "pi\0--fast\0").unwrap();

    let proc_fs = RealProcFs::new(tmp.path());
    let below = job_processes_below(10, Platform::Linux, &proc_fs, None).unwrap();
    assert_eq!(below.len(), 1);
    assert_eq!(below[0].name, "pi");
    assert_eq!(below[0].argv, svec(&["pi", "--fast"]));
}

// ============================================================================
// 5. process_env (5 tests)
// ============================================================================

#[test]
fn process_env_reads_nul_delimited_linux_environ() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join("123")).unwrap();
    fs::write(
        tmp.path().join("123/environ"),
        "HOME=/root\0OVIS_PANE=p1\0EMPTY=\0",
    )
    .unwrap();
    let entries = read_linux_environ(123, Platform::Linux, tmp.path())
        .unwrap()
        .unwrap();
    assert_eq!(env_entry(&entries, "HOME").as_deref(), Some("/root"));
    assert_eq!(env_entry(&entries, "OVIS_PANE").as_deref(), Some("p1"));
    assert_eq!(env_entry(&entries, "EMPTY"), None);
    assert_eq!(env_entry(&entries, "MISSING"), None);
}

#[test]
fn process_env_returns_none_on_non_linux() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        read_linux_environ(123, Platform::Darwin, tmp.path()).unwrap(),
        None
    );
    assert_eq!(
        read_linux_environ(123, Platform::Win32, tmp.path()).unwrap(),
        None
    );
}

#[test]
fn process_env_returns_none_when_pid_missing() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        read_linux_environ(99999, Platform::Linux, tmp.path()).unwrap(),
        None
    );
}

#[test]
fn process_env_entry_preserves_equals_signs_in_value() {
    let entries = svec(&["TOKEN=abc=def==123", "FOO=bar"]);
    assert_eq!(
        env_entry(&entries, "TOKEN").as_deref(),
        Some("abc=def==123")
    );
}

#[test]
fn process_env_ps_environment_line_handles_success_failure_and_timeout() {
    let ok_runner = StaticRunner {
        code: Some(0),
        stdout: "claude --effort high HOME=/Users/a\n".to_string(),
        timed_out: false,
    };
    assert_eq!(
        ps_environment_line(42, 3000, &ok_runner)
            .unwrap()
            .as_deref(),
        Some("claude --effort high HOME=/Users/a\n")
    );
    let fail_runner = StaticRunner {
        code: Some(1),
        stdout: String::new(),
        timed_out: false,
    };
    assert_eq!(ps_environment_line(42, 3000, &fail_runner).unwrap(), None);
    let timeout_runner = StaticRunner {
        code: Some(0),
        stdout: "partial".to_string(),
        timed_out: true,
    };
    assert_eq!(
        ps_environment_line(42, 3000, &timeout_runner).unwrap(),
        None
    );
}

// ============================================================================
// 6. process_owner (6 tests)
// ============================================================================

struct MockOwnerHost {
    platform: Platform,
    probe: ProcessProbe,
    stat: String,
    boot_id: String,
    cmd_stdout: String,
    cmd_code: Option<i32>,
}

impl ProcessOwnerHost for MockOwnerHost {
    fn platform(&self) -> Platform {
        self.platform
    }
    fn probe_process(&self, _pid: u64) -> ProcessProbe {
        self.probe
    }
    fn read_proc_stat(&self, _pid: u64) -> Result<String, LaunchProcessError> {
        Ok(self.stat.clone())
    }
    fn read_boot_id(&self) -> Result<String, LaunchProcessError> {
        Ok(self.boot_id.clone())
    }
    fn run_command(&self, _req: &CommandRequest) -> Result<CommandOutput, LaunchProcessError> {
        Ok(CommandOutput {
            code: self.cmd_code,
            stdout: self.cmd_stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    }
}

#[test]
fn process_owner_linux_start_ticks_handles_parens_in_comm() {
    let stat = "123 (app ) name) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 987654 0";
    assert_eq!(linux_start_ticks(stat).as_deref(), Some("987654"));
    assert_eq!(linux_start_ticks("bad stat"), None);
}

#[test]
fn process_owner_parse_lstart_normalizes_whitespace() {
    assert_eq!(
        parse_lstart("  Wed   Oct  21 17:41:40  2026 \n").as_deref(),
        Some("Wed Oct 21 17:41:40 2026")
    );
    assert_eq!(parse_lstart("2026-10-21 17:41:40"), None);
}

#[test]
fn process_owner_parse_birth_and_record_validation() {
    let valid_linux = json!({
        "platform": "linux",
        "value": "550e8400-e29b-41d4-a716-446655440000:12345"
    });
    assert!(parse_birth(&valid_linux).is_some());
    assert!(parse_birth(&json!({ "platform": "linux", "value": "not-uuid:123" })).is_none());
    assert!(parse_birth(&json!({ "platform": "win32", "value": "1700000000000" })).is_some());
    assert!(
        parse_birth(&json!({ "platform": "darwin", "value": "Wed Oct 21 17:41:40 2026" }))
            .is_some()
    );

    let rec = parse_owner_record(
        r#"{"pid":42,"generation":"gen-1","birth":{"platform":"win32","value":"1700000000000"}}"#,
    )
    .unwrap();
    assert_eq!(rec.pid, 42);
    assert_eq!(rec.generation, "gen-1");
    assert!(rec.birth.is_some());

    // Invalid pid / empty generation / >200 chars generation
    assert!(parse_owner_record(r#"{"pid":0,"generation":"g"}"#).is_none());
    assert!(parse_owner_record(r#"{"pid":42,"generation":""}"#).is_none());
    assert!(
        parse_owner_record(&format!(
            r#"{{"pid":42,"generation":"{}"}}"#,
            "a".repeat(201)
        ))
        .is_none()
    );
}

#[test]
fn process_owner_gone_detects_zombie_and_birth_mismatch() {
    let zombie_host = MockOwnerHost {
        platform: Platform::Linux,
        probe: ProcessProbe::Running,
        stat: "42 (node) Z 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 111 0".to_string(),
        boot_id: "550e8400-e29b-41d4-a716-446655440000\n".to_string(),
        cmd_stdout: String::new(),
        cmd_code: Some(0),
    };
    assert!(owner_gone(42, None, &zombie_host));

    let live_host = MockOwnerHost {
        platform: Platform::Linux,
        probe: ProcessProbe::Denied,
        stat: "42 (node) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 222 0".to_string(),
        boot_id: "550e8400-e29b-41d4-a716-446655440000\n".to_string(),
        cmd_stdout: String::new(),
        cmd_code: Some(0),
    };
    let old_birth = json!({
        "platform": "linux",
        "value": "550e8400-e29b-41d4-a716-446655440000:111"
    });
    let same_birth = json!({
        "platform": "linux",
        "value": "550e8400-e29b-41d4-a716-446655440000:222"
    });
    assert!(owner_gone(42, Some(&old_birth), &live_host));
    assert!(!owner_gone(42, Some(&same_birth), &live_host));
}

#[test]
fn process_owner_read_birth_darwin_and_absent() {
    let darwin_host = MockOwnerHost {
        platform: Platform::Darwin,
        probe: ProcessProbe::Running,
        stat: String::new(),
        boot_id: String::new(),
        cmd_stdout: "Wed Oct 21 17:41:40 2026\n".to_string(),
        cmd_code: Some(0),
    };
    assert!(matches!(
        read_process_birth(42, &darwin_host),
        BirthReading::Identified { .. }
    ));

    let absent_host = MockOwnerHost {
        probe: ProcessProbe::Absent,
        ..darwin_host
    };
    assert_eq!(read_process_birth(42, &absent_host), BirthReading::Absent);
}

#[test]
fn process_owner_legacy_owner_replaced_on_windows_only() {
    let win_host = MockOwnerHost {
        platform: Platform::Win32,
        probe: ProcessProbe::Running,
        stat: String::new(),
        boot_id: String::new(),
        cmd_stdout: "1700000005000\n".to_string(),
        cmd_code: Some(0),
    };
    assert!(legacy_owner_replaced(42, 1_700_000_000_000, &win_host));
    assert!(!legacy_owner_replaced(42, 1_700_000_005_000, &win_host));

    let linux_host = MockOwnerHost {
        platform: Platform::Linux,
        ..win_host
    };
    assert!(!legacy_owner_replaced(42, 1_700_000_000_000, &linux_host));
}

// ============================================================================
// 7. unix_peer (5 tests)
// ============================================================================

#[test]
fn unix_peer_ss_inode_masks_signed_32bit_overflow() {
    assert_eq!(ss_inode("-2140951909").unwrap(), "2154015387");
    assert_eq!(ss_inode("12345").unwrap(), "12345");
    assert_eq!(ss_inode("0").unwrap(), "0");
    assert!(ss_inode("not-a-number").is_err());
}

#[test]
fn unix_peer_socket_inodes_extracts_only_sockets() {
    let mut map = BTreeMap::new();
    map.insert("0".to_string(), "/dev/pts/1".to_string());
    map.insert("3".to_string(), "socket:[12345]".to_string());
    map.insert("4".to_string(), "pipe:[999]".to_string());
    map.insert("5".to_string(), "socket:[67890]".to_string());
    let inodes = socket_inodes(&map);
    assert_eq!(
        inodes,
        BTreeSet::from(["12345".to_string(), "67890".to_string()])
    );
}

#[test]
fn unix_peer_same_descriptors_checks_exact_equality() {
    let a = BTreeMap::from([("3".to_string(), "socket:[1]".to_string())]);
    let b = BTreeMap::from([("3".to_string(), "socket:[1]".to_string())]);
    let c = BTreeMap::from([("3".to_string(), "socket:[2]".to_string())]);
    assert!(same_descriptors(&a, Some(&b)));
    assert!(!same_descriptors(&a, Some(&c)));
    assert!(!same_descriptors(&a, None));
}

#[test]
fn unix_peer_parse_unix_socket_table_parses_names_and_peers() {
    let proc_net = "Num RefCount Protocol Flags Type St Inode Path\n\
                    0000: 00000002 00000000 00010000 0001 01 1001 /tmp/codex.sock\n\
                    0001: 00000003 00000000 00000000 0001 03 1002 /tmp/codex.sock\n";
    let ss_out = "u_str 0 0 /tmp/codex.sock 1002 * -2140951909\n";
    let table = parse_unix_socket_table(proc_net, ss_out);
    assert_eq!(
        table.names.get("1001").map(String::as_str),
        Some("/tmp/codex.sock")
    );
    assert_eq!(
        table.peers.get("1002").map(String::as_str),
        Some("2154015387")
    );
}

#[cfg(unix)]
#[test]
fn unix_peer_descriptor_targets_and_unix_socket_table_from_files() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let fd_dir = tmp.path().join("42/fd");
    fs::create_dir_all(&fd_dir).unwrap();
    symlink("socket:[555]", fd_dir.join("3")).unwrap();
    let targets = descriptor_targets(42, tmp.path()).unwrap().unwrap();
    assert_eq!(targets.get("3").map(String::as_str), Some("socket:[555]"));

    let net_unix = tmp.path().join("unix");
    fs::write(
        &net_unix,
        "0000: 00000002 00000000 00010000 0001 01 555 /tmp/a.sock\n",
    )
    .unwrap();
    let runner = StaticRunner {
        code: Some(0),
        stdout: "u_str 0 0 /tmp/a.sock 555 * 777\n".to_string(),
        timed_out: false,
    };
    let tbl = unix_socket_table(&net_unix, &runner).unwrap().unwrap();
    assert_eq!(tbl.peers.get("555").map(String::as_str), Some("777"));
}

// ============================================================================
// 8. codex_executable (6 tests)
// ============================================================================

#[test]
fn codex_executable_direct_and_target_binaries() {
    assert!(is_codex_executable(&svec(&["codex"])));
    assert!(is_codex_executable(&svec(&[
        "/usr/local/bin/codex-x86_64-unknown-linux-gnu"
    ])));
    assert!(is_codex_executable(&svec(&[r"C:\Tools\CODEX.EXE"])));
    assert_eq!(codex_args_at(&svec(&["codex", "--model", "o3"])), Some(1));
}

#[test]
fn codex_executable_interpreter_with_valueless_and_eq_flags() {
    assert!(is_codex_interpreter("/usr/bin/node"));
    assert!(is_codex_interpreter("bun.exe"));
    assert!(!is_codex_interpreter("python3"));
    assert_eq!(
        codex_args_at(&svec(&[
            "node",
            "--no-warnings",
            "--max-old-space-size=4096",
            "codex.js",
            "hi"
        ])),
        Some(4)
    );
}

#[test]
fn codex_executable_rejects_code_options_and_value_taking_options() {
    assert!(!is_codex_executable(&svec(&[
        "node", "--eval=1", "codex.js"
    ])));
    assert!(!is_codex_executable(&svec(&[
        "node",
        "--require",
        "x",
        "codex.js"
    ])));
    assert!(!is_codex_executable(&svec(&[
        "node", "--title", "codex.js"
    ])));
}

#[test]
fn codex_executable_option_value_stops_at_double_dash() {
    assert_eq!(
        option_value(&svec(&["codex", "--listen", "unix:///tmp/a"]), "--listen").as_deref(),
        Some("unix:///tmp/a")
    );
    assert_eq!(
        option_value(&svec(&["codex", "--listen=unix:///tmp/b"]), "--listen").as_deref(),
        Some("unix:///tmp/b")
    );
    assert_eq!(
        option_value(
            &svec(&["codex", "--", "--listen", "unix:///tmp/c"]),
            "--listen"
        ),
        None
    );
}

#[test]
fn codex_executable_app_server_socket_extraction() {
    assert_eq!(
        codex_app_server_socket(&svec(&[
            "codex",
            "app-server",
            "--listen",
            "unix:///tmp/s.sock"
        ]))
        .as_deref(),
        Some("unix:///tmp/s.sock")
    );
    assert_eq!(
        codex_app_server_socket(&svec(&["codex", "--", "app-server", "--listen", "x"])),
        None
    );
}

#[test]
fn codex_executable_conversation_mode_classification() {
    assert_eq!(
        codex_conversation_mode(None),
        CodexConversationMode::Unavailable
    );
    assert_eq!(
        codex_conversation_mode(Some(&[])),
        CodexConversationMode::Unavailable
    );
    assert_eq!(
        codex_conversation_mode(Some(&svec(&["claude"]))),
        CodexConversationMode::Rejected
    );
    assert_eq!(
        codex_conversation_mode(Some(&svec(&["codex", "--remote", "https://r"]))),
        CodexConversationMode::Remote
    );
    assert_eq!(
        codex_conversation_mode(Some(&svec(&["codex", "--", "--remote=x"]))),
        CodexConversationMode::Local
    );
}

// ============================================================================
// 9. codex_consumed (5 tests)
// ============================================================================

#[test]
fn codex_consumed_unknown_when_store_absent() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(
        codex_consumed_replay(tmp.path(), "id-1", "p1", "hello").unwrap(),
        ConsumedReplay::Unknown
    );
}

#[test]
fn codex_consumed_remember_and_replay_same_vs_different() {
    let tmp = TempDir::new().unwrap();
    assert!(remember_codex_consumed(tmp.path(), "id-1", "p1", "hello").unwrap());
    assert_eq!(
        codex_consumed_replay(tmp.path(), "id-1", "p1", "hello").unwrap(),
        ConsumedReplay::Same
    );
    assert_eq!(
        codex_consumed_replay(tmp.path(), "id-1", "p1", "changed").unwrap(),
        ConsumedReplay::Different
    );
    assert_eq!(
        codex_consumed_replay(tmp.path(), "id-2", "p1", "hello").unwrap(),
        ConsumedReplay::Unknown
    );
}

#[test]
fn codex_consumed_duplicate_id_below_limit_returns_error() {
    let tmp = TempDir::new().unwrap();
    assert!(remember_codex_consumed(tmp.path(), "dup", "p1", "a").unwrap());
    let err = remember_codex_consumed(tmp.path(), "dup", "p1", "a");
    assert!(matches!(err, Err(LaunchProcessError::Database { .. })));
}

#[test]
fn codex_consumed_corrupt_ledger_returns_database_error() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("codex-consumed.json"), "{not-json").unwrap();
    let err = codex_consumed_replay(tmp.path(), "id-1", "p1", "a");
    assert!(matches!(err, Err(LaunchProcessError::Database { .. })));
}

#[test]
fn codex_consumed_fingerprint_matches_json_array_sha256_and_respects_limit() {
    assert_eq!(CONSUMED_LIMIT, 4096);
    let fp1 = codex_consumed_fingerprint("p1", "hi");
    let fp2 = codex_consumed_fingerprint("p1", "hi");
    let fp3 = codex_consumed_fingerprint("p2", "hi");
    assert_eq!(fp1.len(), 64);
    assert_eq!(fp1, fp2);
    assert_ne!(fp1, fp3);
}

// ============================================================================
// 10. codex_unix_peer (5 tests)
// ============================================================================

#[test]
fn codex_unix_peer_identifies_named_tui_peer() {
    let proc_net = "0000: 00000002 00000000 00010000 0001 01 100 /tmp/codex.sock\n\
                    0001: 00000003 00000000 00000000 0001 03 101 /tmp/codex.sock\n\
                    0002: 00000003 00000000 00000000 0001 03 202\n";
    let ss_out = "u_str 0 0 /tmp/codex.sock 101 * 202\n";
    let server = BTreeSet::from(["100".to_string(), "101".to_string()]);
    let tui = BTreeSet::from(["202".to_string()]);
    let input = CodexUnixPeerInput {
        path: "/tmp/codex.sock",
        server: &server,
        tui: &tui,
        launched: false,
    };
    assert_eq!(
        parse_codex_unix_peer(&input, proc_net, ss_out).as_deref(),
        Some("100:101:202")
    );
}

#[test]
fn codex_unix_peer_falls_back_to_launch_when_kernel_lacks_unix_diag() {
    let proc_net = "0000: 00000002 00000000 00010000 0001 01 100 /tmp/codex.sock\n\
                    0001: 00000003 00000000 00000000 0001 03 101 /tmp/codex.sock\n\
                    0002: 00000003 00000000 00000000 0001 03 202\n";
    let ss_out = "u_str 0 0 /tmp/codex.sock 101 * 0\n";
    let server = BTreeSet::from(["100".to_string(), "101".to_string()]);
    let tui = BTreeSet::from(["202".to_string()]);
    let input = CodexUnixPeerInput {
        path: "/tmp/codex.sock",
        server: &server,
        tui: &tui,
        launched: true,
    };
    assert_eq!(
        parse_codex_unix_peer(&input, proc_net, ss_out).as_deref(),
        Some("100:101:launch")
    );
}

#[test]
fn codex_unix_peer_rejects_fallback_when_not_launched_or_tui_unconnected() {
    let proc_net = "0000: 00000002 00000000 00010000 0001 01 100 /tmp/codex.sock\n\
                    0001: 00000003 00000000 00000000 0001 03 101 /tmp/codex.sock\n";
    let ss_out = "u_str 0 0 /tmp/codex.sock 101 * 0\n";
    let server = BTreeSet::from(["100".to_string(), "101".to_string()]);
    let tui = BTreeSet::from(["202".to_string()]);
    let input = CodexUnixPeerInput {
        path: "/tmp/codex.sock",
        server: &server,
        tui: &tui,
        launched: true,
    };
    assert_eq!(parse_codex_unix_peer(&input, proc_net, ss_out), None);
}

#[test]
fn codex_unix_peer_rejects_multiple_listeners_or_multiple_connections() {
    let proc_net = "0000: 00000002 00000000 00010000 0001 01 100 /tmp/codex.sock\n\
                    0001: 00000002 00000000 00010000 0001 01 105 /tmp/codex.sock\n\
                    0002: 00000003 00000000 00000000 0001 03 101 /tmp/codex.sock\n";
    let ss_out = "u_str 0 0 /tmp/codex.sock 101 * 202\n";
    let server = BTreeSet::from(["100".to_string(), "101".to_string(), "105".to_string()]);
    let tui = BTreeSet::from(["202".to_string()]);
    let input = CodexUnixPeerInput {
        path: "/tmp/codex.sock",
        server: &server,
        tui: &tui,
        launched: false,
    };
    assert_eq!(parse_codex_unix_peer(&input, proc_net, ss_out), None);
}

#[test]
fn codex_unix_peer_reads_file_and_command_runner_with_spaces_in_path() {
    let tmp = TempDir::new().unwrap();
    let net_unix = tmp.path().join("unix");
    let sock_path = "/tmp/my codex/app.sock";
    fs::write(
        &net_unix,
        format!(
            "0000: 00000002 00000000 00010000 0001 01 300 {sock_path}\n\
             0001: 00000003 00000000 00000000 0001 03 301 {sock_path}\n"
        ),
    )
    .unwrap();
    let runner = StaticRunner {
        code: Some(0),
        stdout: format!("u_str 0 0 {sock_path} 301 * -2140951909\n"),
        timed_out: false,
    };
    let server = BTreeSet::from(["300".to_string(), "301".to_string()]);
    let tui = BTreeSet::from(["2154015387".to_string()]);
    let input = CodexUnixPeerInput {
        path: sock_path,
        server: &server,
        tui: &tui,
        launched: false,
    };
    assert_eq!(
        codex_unix_peer(&input, &net_unix, &runner)
            .unwrap()
            .as_deref(),
        Some("300:301:2154015387")
    );
}
