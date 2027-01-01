//! Unit tests for `muse_store` (`server/muse-store.ts`).

use std::fs::{self, FileTimes};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use ovis_devin_muse_pack::{
    MuseLock, MuseLogUnreadable, MuseMissCache, MuseOwner, default_muse_data_with,
    forget_muse_miss_cache, is_muse_executable, muse_session_for, muse_session_live,
    parse_muse_lock, resolve_muse_binding, resolve_muse_session,
};
use ovis_herdr_client::{PaneProcessInfo, PaneProcessInfoProcess};
use ovis_herdr_env::env_traits::Platform;
use ovis_herdr_layout::types::HerdrPane;
use ovis_launch_process_utils::LaunchProcessError;
use ovis_launch_process_utils::process_start::ProcessStartHost;
use tempfile::TempDir;

const END_LINE: &str = r#"{"payload_type":"session.end","payload":{"kind":"session_end"}}"#;
const SAMPLE_LINE: &str = r#"{"payload_type":"session.started","payload":{}}"#;

fn uuid(n: u64) -> String {
    format!("00000000-0000-7000-8000-{n:012}")
}

fn write_session(
    root: &Path,
    day: &str,
    id: &str,
    lock: Option<&str>,
    log: Option<&str>,
    mtime_ms: u64,
) -> PathBuf {
    let dir = root.join("sessions/2026/10").join(day).join(id);
    fs::create_dir_all(&dir).expect("mkdir");
    let log_path = dir.join("session.jsonl");
    if let Some(content) = log {
        fs::write(&log_path, content).expect("write log");
    }
    if let Some(lock_text) = lock {
        let lock_path = dir.join(".session.lock");
        fs::write(&lock_path, lock_text).expect("write lock");
        let f = fs::File::options()
            .write(true)
            .open(&lock_path)
            .expect("open lock");
        let ts = UNIX_EPOCH + Duration::from_millis(mtime_ms);
        f.set_times(FileTimes::new().set_modified(ts))
            .expect("set mtime");
    }
    log_path
}

struct MockStartHost {
    start_micros: i64,
}

impl ProcessStartHost for MockStartHost {
    fn platform(&self) -> Platform {
        Platform::Darwin
    }
    fn now_ms(&self) -> i64 {
        self.start_micros / 1000 + 60_000
    }
    fn read_proc_stat(&self, _pid: u64) -> Result<String, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: None,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "unused"),
        })
    }
    fn read_proc_boot_stat(&self) -> Result<String, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: None,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "unused"),
        })
    }
    fn read_proc_uptime(&self) -> Result<String, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: None,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "unused"),
        })
    }
    fn darwin_start_time_micros(&self, _pid: u64) -> Option<i64> {
        Some(self.start_micros)
    }
    fn probe_alive(&self, _pid: u64) -> bool {
        true
    }
}

fn dummy_pane() -> HerdrPane {
    HerdrPane {
        core_status_time: None,
        agent_session: None,
        acp_child: None,
        acp_hold: None,
        parent_pane_id: None,
        own_tab: None,
        agent_kind: None,
        agent_message: None,
        agent_progress: None,
        plan: None,
        pane_id: "p1".to_string(),
        terminal_id: "t1".to_string(),
        grid: None,
        workspace_id: "w1".to_string(),
        tab_id: "tab1".to_string(),
        agent: Some("muse".to_string()),
        agent_status: "idle".to_string(),
        cwd: Some("/repo".to_string()),
        foreground_cwd: None,
        title: None,
        terminal_title: None,
        label: None,
        labels: None,
        focused: false,
        revision: 0,
    }
}

#[test]
fn recognizes_muse_executables_locks_and_default_data_paths() {
    for ok in [
        "muse",
        "/Users/a/.local/bin/muse-bin-1.4.12-R6909.1",
        r"C:\bin\muse.exe",
    ] {
        assert!(is_muse_executable(ok), "expected true for {ok}");
    }
    for bad in ["museum", "muse-helper", "bash"] {
        assert!(!is_muse_executable(bad), "expected false for {bad}");
    }
    assert_eq!(
        parse_muse_lock("pid=10362\nhost=mini\n"),
        Some(MuseLock {
            pid: 10362,
            host: Some("mini".to_string())
        })
    );
    assert_eq!(
        parse_muse_lock("pid=56643\n"),
        Some(MuseLock {
            pid: 56643,
            host: None
        })
    );
    assert_eq!(parse_muse_lock(""), None);
    assert_eq!(
        default_muse_data_with(Some("/xdg/data"), "/home/u"),
        "/xdg/data/muse"
    );
    assert_eq!(
        default_muse_data_with(Some("relative/path"), "/home/u"),
        "/home/u/.local/share/muse"
    );
}

#[test]
fn muse_session_live_detects_ended_live_partial_and_missing_logs() {
    let tmp = TempDir::new().expect("tempdir");
    let ended_path = write_session(
        tmp.path(),
        "22",
        &uuid(1),
        None,
        Some(&format!("{SAMPLE_LINE}\n{END_LINE}\n")),
        1_700_000_000_000,
    );
    assert!(!muse_session_live(&ended_path));
    // Partial line after session.end counts as live
    fs::write(
        &ended_path,
        format!("{SAMPLE_LINE}\n{END_LINE}\n{{\"payload_type\":\"session.resumed\""),
    )
    .expect("append");
    assert!(muse_session_live(&ended_path));
    assert!(!muse_session_live(&tmp.path().join("missing.jsonl")));
}

#[test]
fn binds_unique_live_session_and_matches_host_first_label() {
    let tmp = TempDir::new().expect("tempdir");
    let start = 1_792_670_400_000u64;
    let live = write_session(
        tmp.path(),
        "22",
        &uuid(1),
        Some("pid=4242\nhost=Fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    write_session(
        tmp.path(),
        "22",
        &uuid(2),
        Some("pid=7\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    let owners = [MuseOwner {
        pid: 4242,
        started_at: start as f64,
    }];
    let mut cache = MuseMissCache::new();
    let found = cache
        .session_binding(
            tmp.path(),
            &owners,
            "fiction.local",
            (start + 70_000) as f64,
        )
        .expect("scan");
    assert_eq!(
        found.map(|b| b.path),
        Some(live.to_string_lossy().into_owned())
    );
}

#[test]
fn rejects_stale_foreign_ended_missing_log_and_ambiguous_sessions() {
    let tmp = TempDir::new().expect("tempdir");
    let start = 1_792_670_400_000u64;
    let owners = [MuseOwner {
        pid: 4242,
        started_at: start as f64,
    }];
    write_session(
        tmp.path(),
        "20",
        &uuid(1),
        Some("pid=4242\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start - 3_600_000,
    );
    write_session(
        tmp.path(),
        "22",
        &uuid(2),
        Some("pid=4242\nhost=elsewhere\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    write_session(
        tmp.path(),
        "22",
        &uuid(3),
        Some("pid=4242\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n{END_LINE}\n")),
        start + 60_000,
    );
    write_session(
        tmp.path(),
        "22",
        &uuid(4),
        Some("pid=4242\nhost=fiction\n"),
        None,
        start + 60_000,
    );
    let mut cache = MuseMissCache::new();
    assert_eq!(
        cache
            .session_binding(tmp.path(), &owners, "fiction", (start + 70_000) as f64)
            .expect("scan"),
        None
    );

    // Two live sessions bind neither
    let first = write_session(
        tmp.path(),
        "22",
        &uuid(5),
        Some("pid=4242\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    let second = write_session(
        tmp.path(),
        "22",
        &uuid(6),
        Some("pid=4242\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    assert_eq!(
        cache
            .session_binding(tmp.path(), &owners, "fiction", (start + 75_000) as f64)
            .expect("ambiguous"),
        None
    );
    // Ending second lets first bind
    fs::write(&second, format!("{SAMPLE_LINE}\n{END_LINE}\n")).expect("end second");
    let resolved = cache
        .session_binding(tmp.path(), &owners, "fiction", (start + 80_000) as f64)
        .expect("resolved");
    assert_eq!(
        resolved.map(|b| b.path),
        Some(first.to_string_lossy().into_owned())
    );
}

use std::sync::Mutex;

static MISS_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn miss_cache_suppresses_rescan_for_two_seconds_and_ignores_other_pids() {
    let _guard = MISS_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().expect("tempdir");
    let start = 1_792_670_400_000u64;
    let owners = [MuseOwner {
        pid: 4242,
        started_at: start as f64,
    }];
    let now = (start + 100_000) as f64;
    forget_muse_miss_cache();
    assert_eq!(
        muse_session_for(tmp.path(), &owners, "fiction", now).expect("miss"),
        None
    );
    let live = write_session(
        tmp.path(),
        "22",
        &uuid(1),
        Some("pid=4242\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    assert_eq!(
        muse_session_for(tmp.path(), &owners, "fiction", now + 1999.0).expect("cached"),
        None
    );
    assert_eq!(
        muse_session_for(tmp.path(), &owners, "fiction", now + 2000.0).expect("expired"),
        Some(live.to_string_lossy().into_owned())
    );
}

#[test]
fn resolve_muse_binding_does_not_poison_miss_cache_for_resolve_muse_session() {
    let _guard = MISS_CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().expect("tempdir");
    let start_ms = 1_792_670_400_000i64;
    let host = MockStartHost {
        start_micros: start_ms * 1000,
    };
    let pane = dummy_pane();
    let info = PaneProcessInfo {
        pane_id: pane.pane_id.clone(),
        tty: None,
        shell_pid: None,
        foreground_process_group_id: None,
        foreground_processes: vec![PaneProcessInfoProcess {
            argv: Some(vec!["muse".to_string()]),
            argv0: None,
            cmdline: None,
            cwd: None,
            name: "muse".to_string(),
            pid: 5555,
        }],
    };
    forget_muse_miss_cache();
    assert_eq!(
        resolve_muse_binding(&pane, tmp.path(), Some(&info), &host, "mini").expect("binding"),
        None
    );
    let live = write_session(
        tmp.path(),
        "22",
        &uuid(1),
        Some("pid=5555\nhost=mini\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        (start_ms + 60_000) as u64,
    );
    assert_eq!(
        resolve_muse_session(
            &pane,
            tmp.path(),
            Some(&info),
            &host,
            "mini",
            (start_ms + 70_000) as f64
        )
        .expect("session"),
        Some(live.to_string_lossy().into_owned())
    );
}

#[cfg(unix)]
#[test]
fn unreadable_held_log_returns_muse_log_unreadable_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().expect("tempdir");
    let start = 1_792_670_400_000u64;
    let log = write_session(
        tmp.path(),
        "22",
        &uuid(1),
        Some("pid=4242\nhost=fiction\n"),
        Some(&format!("{SAMPLE_LINE}\n")),
        start + 60_000,
    );
    fs::set_permissions(&log, fs::Permissions::from_mode(0o000)).expect("chmod 000");
    let owners = [MuseOwner {
        pid: 4242,
        started_at: start as f64,
    }];
    let mut cache = MuseMissCache::new();
    let res = cache.session_binding(tmp.path(), &owners, "fiction", (start + 70_000) as f64);
    fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).expect("restore perms");
    assert_eq!(res, Err(MuseLogUnreadable));
}
