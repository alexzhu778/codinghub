//! 1:1 Rust port of Ovis `v0.5.16` `server/process-start.test.ts` (6 tests + mock edge cases).
//!
//! Uses real Linux `/proc` for the current test process PID (zero child processes spawned)
//! plus deterministic injectable [`ProcessStartHost`] fixtures for cross-platform coverage.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_herdr_env::env_traits::Platform;
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::process_start::{
    ProcFsStartHost, ProcessStartHost, process_alive, process_start_identity,
    process_start_lower_bound, process_start_upper_bound, process_start_upper_bound_async,
    process_started_at, process_started_at_async,
};

struct MockStartHost {
    platform: Platform,
    now_ms: i64,
    proc_stat: HashMap<u64, String>,
    boot_stat: String,
    uptime: String,
    darwin_micros: HashMap<u64, i64>,
    alive_pids: Vec<u64>,
}

impl ProcessStartHost for MockStartHost {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn now_ms(&self) -> i64 {
        self.now_ms
    }

    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError> {
        self.proc_stat
            .get(&pid)
            .cloned()
            .ok_or_else(|| LaunchProcessError::MalformedStat {
                message: format!("pid {pid} not found"),
            })
    }

    fn read_proc_boot_stat(&self) -> Result<String, LaunchProcessError> {
        Ok(self.boot_stat.clone())
    }

    fn read_proc_uptime(&self) -> Result<String, LaunchProcessError> {
        Ok(self.uptime.clone())
    }

    fn darwin_start_time_micros(&self, pid: u64) -> Option<i64> {
        self.darwin_micros.get(&pid).copied()
    }

    fn probe_alive(&self, pid: u64) -> bool {
        self.alive_pids.contains(&pid)
    }
}

fn make_stat_line(pid: u64, comm: &str, ticks: u64) -> String {
    // 19 fields after ") " before field 22 (index 19)
    format!("{pid} ({comm}) S 1 1 1 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 {ticks} 0 0")
}

// 1. "reads the same identity the synchronous read gives, with no child process"
#[test]
fn reads_the_same_identity_the_synchronous_read_gives_with_no_child_process() {
    let host = ProcFsStartHost::default();
    let self_pid = u64::from(std::process::id());
    assert_eq!(
        process_started_at_async(self_pid, &host),
        process_started_at(self_pid, &host)
    );
    assert_eq!(process_started_at_async(2_147_483_647, &host), None);
}

// 2. "tells when a running process started, to the second"
#[test]
fn tells_when_a_running_process_started_to_the_second() {
    let host = ProcFsStartHost::default();
    let self_pid = u64::from(std::process::id());
    let started = process_started_at(self_pid, &host).expect("self pid start time");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as f64;
    assert!(started <= now + 2_500.0);
    assert!(started > 1_000_000_000_000.0);
}

// 3. "bounds a new Linux process closely enough to identify its first thread"
#[test]
fn bounds_a_new_linux_process_closely_enough_to_identify_its_first_thread() {
    let mut proc_stat = HashMap::new();
    // boot = 1_700_000_000s, uptime = 100.50s, now = 1_700_000_100_500ms, process started at ticks = 10040 (100.40s -> 100ms ago)
    proc_stat.insert(42, make_stat_line(42, "codex", 10_040));
    let before = 1_700_000_100_400.0;
    let now = 1_700_000_100_500_i64;
    let host = MockStartHost {
        platform: Platform::Linux,
        now_ms: now,
        proc_stat,
        boot_stat: "cpu  0 0 0 0\nbtime 1700000000\n".to_string(),
        uptime: "100.50 50.00\n".to_string(),
        darwin_micros: HashMap::new(),
        alive_pids: vec![42],
    };

    let upper = process_start_upper_bound(42, &host).unwrap();
    assert!(upper >= before);
    assert!(upper <= (now as f64) + 25.0);
    assert_eq!(process_start_upper_bound(2_147_483_647, &host), None);

    let awaited = process_start_upper_bound_async(42, &host).unwrap();
    assert_eq!(awaited, upper);
    assert!(process_alive(42, &host));
    assert!(!process_alive(999, &host));
}

// 4. "bounds a process's start from below, closely enough to take in a thread made as it starts"
#[test]
fn bounds_a_process_start_from_below_closely_enough_for_first_thread() {
    let mut proc_stat = HashMap::new();
    proc_stat.insert(42, make_stat_line(42, "codex", 10_040));
    let before = 1_700_000_100_400.0;
    let spawned = 1_700_000_100_450.0;
    let host = MockStartHost {
        platform: Platform::Linux,
        now_ms: 1_700_000_100_500,
        proc_stat,
        boot_stat: "btime 1700000000\n".to_string(),
        uptime: "100.50 50.00\n".to_string(),
        darwin_micros: HashMap::new(),
        alive_pids: vec![42],
    };

    let lower = process_start_lower_bound(42, &host).unwrap();
    assert!(lower <= spawned);
    assert!(lower >= before - 1030.0);
    assert_eq!(process_start_lower_bound(2_147_483_647, &host), None);

    // Darwin case
    let mut darwin_micros = HashMap::new();
    darwin_micros.insert(77, 1_700_000_100_410_000);
    let darwin_host = MockStartHost {
        platform: Platform::Darwin,
        now_ms: 1_700_000_100_500,
        proc_stat: HashMap::new(),
        boot_stat: String::new(),
        uptime: String::new(),
        darwin_micros,
        alive_pids: vec![77],
    };
    let d_lower = process_start_lower_bound(77, &darwin_host).unwrap();
    assert_eq!(d_lower, 1_700_000_100_410.0);
    assert_eq!(
        process_start_identity(77, &darwin_host),
        Some(1_700_000_100_410.0)
    );
}

// 5. "keeps a Linux start the same on every read: it is the process's identity"
#[test]
fn keeps_a_linux_start_the_same_on_every_read() {
    let host = ProcFsStartHost::default();
    let self_pid = u64::from(std::process::id());
    let first = process_started_at(self_pid, &host);
    assert!(first.is_some());
    for _ in 0..20 {
        assert_eq!(process_started_at(self_pid, &host), first);
    }
    assert!(process_start_identity(self_pid, &host).is_some());
}

// 6. "bounds a Linux start below both readings: btime's and the uptime's"
#[test]
fn bounds_a_linux_start_below_both_btime_and_uptime_readings() {
    let mut proc_stat = HashMap::new();
    proc_stat.insert(42, make_stat_line(42, "codex (helper)", 10_040));
    let host = MockStartHost {
        platform: Platform::Linux,
        now_ms: 1_700_000_100_900,
        proc_stat,
        boot_stat: "btime 1700000000\n".to_string(),
        uptime: "100.50 50.00\n".to_string(),
        darwin_micros: HashMap::new(),
        alive_pids: vec![42],
    };

    let started = process_started_at(42, &host).unwrap();
    let lower = process_start_lower_bound(42, &host).unwrap();
    assert!(lower <= started - 10.0);
    // Win32 returns None for async upper bound & lower bound & identity
    let win_host = MockStartHost {
        platform: Platform::Win32,
        now_ms: 1_700_000_100_900,
        proc_stat: HashMap::new(),
        boot_stat: String::new(),
        uptime: String::new(),
        darwin_micros: HashMap::new(),
        alive_pids: vec![],
    };
    assert_eq!(process_start_upper_bound_async(42, &win_host), None);
    assert_eq!(process_start_lower_bound(42, &win_host), None);
    assert_eq!(process_start_identity(42, &win_host), None);
}
