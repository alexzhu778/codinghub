//! Kernel process start timestamps and bounds (1:1 port of `server/process-start.ts`).
//!
//! Reads `/proc` on Linux or kernel start microseconds on macOS without spawning child processes.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_herdr_env::env_traits::Platform;
use regex::Regex;

use crate::error::LaunchProcessError;

fn btime_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?m)^btime (\d+)$").expect("static btime regex")
    })
}

/// Injectable host abstraction for process start time queries.
pub trait ProcessStartHost {
    /// Current target platform.
    fn platform(&self) -> Platform;
    /// Current wall clock in milliseconds since Unix epoch.
    fn now_ms(&self) -> i64;
    /// Reads `/proc/<pid>/stat`.
    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError>;
    /// Reads `/proc/stat`.
    fn read_proc_boot_stat(&self) -> Result<String, LaunchProcessError>;
    /// Reads `/proc/uptime`.
    fn read_proc_uptime(&self) -> Result<String, LaunchProcessError>;
    /// Returns macOS kernel process start time in microseconds since Unix epoch, if available.
    fn darwin_start_time_micros(&self, pid: u64) -> Option<i64>;
    /// Probes whether `pid` is currently running.
    fn probe_alive(&self, pid: u64) -> bool;
}

/// Local filesystem [`ProcessStartHost`] for Linux `/proc` (configurable `proc_root`, zero child processes).
#[derive(Debug, Clone)]
pub struct ProcFsStartHost {
    pub platform: Platform,
    pub proc_root: PathBuf,
}

impl Default for ProcFsStartHost {
    fn default() -> Self {
        Self {
            platform: Platform::current(),
            proc_root: PathBuf::from("/proc"),
        }
    }
}

impl ProcFsStartHost {
    /// Creates a [`ProcFsStartHost`] with an explicit platform and `/proc` root directory.
    #[must_use]
    pub fn new(platform: Platform, proc_root: impl Into<PathBuf>) -> Self {
        Self {
            platform,
            proc_root: proc_root.into(),
        }
    }
}

impl ProcessStartHost for ProcFsStartHost {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError> {
        let path = self.proc_root.join(pid.to_string()).join("stat");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }

    fn read_proc_boot_stat(&self) -> Result<String, LaunchProcessError> {
        let path = self.proc_root.join("stat");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }

    fn read_proc_uptime(&self) -> Result<String, LaunchProcessError> {
        let path = self.proc_root.join("uptime");
        std::fs::read_to_string(&path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))
    }

    fn darwin_start_time_micros(&self, _pid: u64) -> Option<i64> {
        None
    }

    fn probe_alive(&self, pid: u64) -> bool {
        if self.platform.is_linux() {
            self.proc_root.join(pid.to_string()).exists()
        } else {
            false
        }
    }
}

fn parse_stat_ticks(stat: &str) -> Option<f64> {
    let tail = stat.rsplit(") ").next()?;
    let field = tail.split(' ').nth(19)?;
    let ticks = field.parse::<f64>().ok()?;
    if ticks.is_finite() { Some(ticks) } else { None }
}

fn parse_btime(proc_stat: &str) -> Option<f64> {
    let caps = btime_re().captures(proc_stat)?;
    let val = caps.get(1)?.as_str().parse::<f64>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

fn parse_uptime(uptime_text: &str) -> Option<f64> {
    let first = uptime_text.split(' ').next()?;
    let val = first.parse::<f64>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

fn darwin_start(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    let micros = host.darwin_start_time_micros(pid)?;
    Some((micros / 1000) as f64)
}

fn linux_birth(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    let stat = host.read_proc_stat(pid).ok()?;
    let ticks = parse_stat_ticks(&stat)?;
    let proc_stat = host.read_proc_boot_stat().ok()?;
    let boot = parse_btime(&proc_stat)?;
    Some(boot * 1000.0 + ticks * 10.0)
}

fn linux_read_start(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    let now = host.now_ms() as f64;
    let uptime_text = host.read_proc_uptime().ok()?;
    let uptime = parse_uptime(&uptime_text)?;
    let stat = host.read_proc_stat(pid).ok()?;
    let ticks = parse_stat_ticks(&stat)?;
    Some(now - uptime * 1000.0 + ticks * 10.0)
}

/// Returns when `pid` started in milliseconds since Unix epoch, or `None` when unavailable.
#[must_use]
pub fn process_started_at(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    if host.platform().is_darwin() {
        return darwin_start(pid, host);
    }
    linux_birth(pid, host)
}

/// Returns a clock-independent process start identity: Linux start ticks after boot, or macOS
/// kernel start time in milliseconds.
#[must_use]
pub fn process_start_identity(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    if host.platform().is_darwin() {
        return darwin_start(pid, host);
    }
    if !host.platform().is_linux() {
        return None;
    }
    let stat = host.read_proc_stat(pid).ok()?;
    parse_stat_ticks(&stat)
}

/// Returns `true` if `pid` names a running process on `host`.
#[must_use]
pub fn process_alive(pid: u64, host: &dyn ProcessStartHost) -> bool {
    host.probe_alive(pid)
}

/// Async-equivalent wrapper matching `processStartedAtAsync`.
#[must_use]
pub fn process_started_at_async(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    process_started_at(pid, host)
}

/// Platform-gated upper bound matching `processStartUpperBoundAsync` (`None` outside Linux/macOS).
#[must_use]
pub fn process_start_upper_bound_async(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    if !host.platform().is_linux() && !host.platform().is_darwin() {
        return None;
    }
    process_start_upper_bound(pid, host)
}

/// Upper bound for comparing a new thread's timestamp against `pid`'s start time.
#[must_use]
pub fn process_start_upper_bound(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    if !host.platform().is_linux() {
        let started = process_started_at(pid, host)?;
        return Some(started + 1000.0);
    }
    let stat = host.read_proc_stat(pid).ok()?;
    let ticks = parse_stat_ticks(&stat)?;
    let uptime_text = host.read_proc_uptime().ok()?;
    let uptime = parse_uptime(&uptime_text)?;
    let now = host.now_ms() as f64;
    Some(now - uptime * 1000.0 + ticks * 10.0 + 10.0)
}

/// Lower bound no later than `pid`'s actual start time (in ms since Unix epoch).
#[must_use]
pub fn process_start_lower_bound(pid: u64, host: &dyn ProcessStartHost) -> Option<f64> {
    if host.platform().is_darwin() {
        return darwin_start(pid, host);
    }
    if !host.platform().is_linux() {
        return None;
    }
    let mut starts = Vec::with_capacity(2);
    if let Some(b) = linux_birth(pid, host) {
        starts.push(b);
    }
    if let Some(r) = linux_read_start(pid, host) {
        starts.push(r);
    }
    if starts.is_empty() {
        return None;
    }
    let min_start = starts.into_iter().reduce(f64::min).unwrap_or(f64::INFINITY);
    Some(min_start - 10.0)
}
