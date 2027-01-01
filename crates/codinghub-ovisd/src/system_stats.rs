//! 1:1 Rust port of Ovis v0.5.16 `server/system-stats.ts`.
//!
//! On-demand sampler: NO permanent background timer runs when nobody requests `/api/system`.
//! - Caches results for `FRESH_MS` (1500ms).
//! - Coalesces concurrent requests via an async mutex.
//! - Uses a fresh `FIRST_WINDOW_MS` (250ms) window when `previous` is absent, older than
//!   `STALE_MS` (30s), or CPU core count changed.
//! - Reads `/proc/stat`, `/proc/meminfo`, `/proc/uptime`, `/proc/loadavg`, and `statvfs`
//!   on `/` and `$HOME` (deduped by `(dev, shape)`), with `DISK_CAP_MS` (1500ms) timeout.

use serde::Serialize;
use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

pub const FRESH_MS: u64 = 1500;
pub const FIRST_WINDOW_MS: u64 = 250;
pub const STALE_MS: u64 = 30_000;
pub const DISK_CAP_MS: u64 = 1500;
pub const DISK_STALE_MS: u64 = 60_000;
const MIN_DISK_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_DISKS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SystemMemory {
    pub used: u64,
    pub total: u64,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SystemDisk {
    pub path: String,
    pub used: u64,
    pub total: u64,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SystemReport {
    pub sampled_at: u64,
    pub platform: &'static str,
    pub uptime_s: u64,
    pub cpu_count: usize,
    pub cpu_percent: Option<f64>,
    pub memory: Option<SystemMemory>,
    pub load: Option<[f64; 3]>,
    pub disks: Vec<SystemDisk>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn round_places(value: f64, places: i32) -> f64 {
    let factor = 10_f64.powi(places);
    (value * factor).round() / factor
}

/// Parse aggregate CPU times from `/proc/stat` (`cpu  user nice system idle iowait irq softirq ...`).
/// Matches Node/libuv `os.cpus()` accounting: `work = user + nice + sys + irq`, `total = work + idle`.
pub fn parse_proc_stat(text: &str) -> Option<(CpuTimes, usize)> {
    let mut agg: Option<CpuTimes> = None;
    let mut cores: usize = 0;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if label == "cpu" {
            let user: u64 = parts.next()?.parse().ok()?;
            let nice: u64 = parts.next()?.parse().ok()?;
            let sys: u64 = parts.next()?.parse().ok()?;
            let idle: u64 = parts.next()?.parse().ok()?;
            let _iowait: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let irq: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let busy = user.saturating_add(nice).saturating_add(sys).saturating_add(irq);
            let total = busy.saturating_add(idle);
            agg = Some(CpuTimes { busy, total });
        } else if label.starts_with("cpu") && label[3..].bytes().all(|b| b.is_ascii_digit()) {
            cores += 1;
        }
    }

    agg.map(|times| (times, cores.max(1)))
}

pub fn cpu_percent(before: CpuTimes, after: CpuTimes) -> Option<f64> {
    let total = after.total.checked_sub(before.total)?;
    let busy = after.busy.checked_sub(before.busy)?;
    if total == 0 {
        return None;
    }
    let pct = ((busy as f64) / (total as f64)) * 100.0;
    Some(round_places(pct.min(100.0), 1))
}

/// Parse `MemTotal` and `MemAvailable` from `/proc/meminfo` (in bytes).
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let mut total_kib: Option<u64> = None;
    let mut avail_kib: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
    }
    let total = total_kib?.saturating_mul(1024);
    let avail = avail_kib?.saturating_mul(1024);
    if total == 0 {
        return None;
    }
    let used = total.saturating_sub(avail.min(total));
    Some((total, used))
}

fn read_uptime_s() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .map(|secs| secs.round().max(0.0) as u64)
        .unwrap_or(0)
}

fn read_loadavg() -> [f64; 3] {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .map(|s| {
            let mut it = s.split_whitespace();
            let a = it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            let b = it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            let c = it.next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            [round_places(a, 2), round_places(b, 2), round_places(c, 2)]
        })
        .unwrap_or([0.0, 0.0, 0.0])
}

#[derive(Debug, Clone, Copy)]
pub struct FsStats {
    pub bsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
}

pub fn disk_of(path: &str, stats: FsStats) -> Option<SystemDisk> {
    let used_blocks = stats.blocks.checked_sub(stats.bfree)?;
    let used = used_blocks.saturating_mul(stats.bsize);
    let avail = stats.bavail.saturating_mul(stats.bsize);
    let total = used.saturating_add(avail);
    if total < MIN_DISK_BYTES {
        return None;
    }
    let percent = round_places(((used as f64) / (total as f64)) * 100.0, 1);
    Some(SystemDisk {
        path: path.to_string(),
        used,
        total,
        percent,
    })
}

fn stat_and_statfs(path: &Path) -> Option<(u64, FsStats)> {
    let meta = std::fs::metadata(path).ok()?;
    let dev = meta.dev();
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut vfs) };
    if rc != 0 {
        return None;
    }
    let bsize = if vfs.f_frsize > 0 {
        vfs.f_frsize as u64
    } else {
        vfs.f_bsize as u64
    };
    Some((
        dev,
        FsStats {
            bsize,
            blocks: vfs.f_blocks as u64,
            bfree: vfs.f_bfree as u64,
            bavail: vfs.f_bavail as u64,
        },
    ))
}

fn disk_paths() -> Vec<PathBuf> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    vec![PathBuf::from("/"), home]
}

fn read_disks_blocking() -> Vec<SystemDisk> {
    let paths = disk_paths();
    let mut devices = HashSet::new();
    let mut shapes = HashSet::new();
    let mut disks = Vec::new();

    for p in paths {
        let Some((dev, stats)) = stat_and_statfs(&p) else {
            continue;
        };
        if !devices.insert(dev) {
            continue;
        }
        let shape = (stats.bsize, stats.blocks, stats.bfree, stats.bavail);
        if !shapes.insert(shape) {
            continue;
        }
        if let Some(d) = disk_of(&p.to_string_lossy(), stats) {
            disks.push(d);
            if disks.len() >= MAX_DISKS {
                break;
            }
        }
    }
    disks
}

fn read_cpu_now() -> (CpuTimes, usize) {
    if let Ok(text) = std::fs::read_to_string("/proc/stat") {
        if let Some(parsed) = parse_proc_stat(&text) {
            return parsed;
        }
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    (CpuTimes { busy: 0, total: 0 }, cores)
}

#[derive(Default)]
struct SamplerState {
    previous: Option<(u64, CpuTimes, usize)>,
    last: Option<SystemReport>,
    last_disks: Option<(Vec<SystemDisk>, u64)>,
}

/// On-demand system stats sampler matching `createSystemSampler` in Ovis `system-stats.ts`.
/// Does NOT spawn any background timer when idle.
pub struct SystemSampler {
    state: Arc<Mutex<SamplerState>>,
}

impl SystemSampler {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SamplerState::default())),
        }
    }

    pub async fn read(&self) -> SystemReport {
        // Hold the async mutex only to coalesce concurrent callers (matching `inflight` in TS).
        let mut guard = self.state.lock().await;
        let now = now_ms();
        if let Some(ref last) = guard.last {
            if now.saturating_sub(last.sampled_at) < FRESH_MS {
                return last.clone();
            }
        }

        let (initial_cpu, cores) = tokio::task::spawn_blocking(read_cpu_now)
            .await
            .unwrap_or((CpuTimes { busy: 0, total: 0 }, 1));

        let needs_window = match guard.previous {
            None => true,
            Some((prev_at, _, prev_cores)) => {
                now.saturating_sub(prev_at) > STALE_MS || prev_cores != cores
            }
        };

        let before = if needs_window {
            guard.previous = Some((now, initial_cpu, cores));
            tokio::time::sleep(Duration::from_millis(FIRST_WINDOW_MS)).await;
            initial_cpu
        } else {
            guard.previous.map(|(_, cpu, _)| cpu).unwrap_or(initial_cpu)
        };

        let at = now_ms();
        let (after_cpu, after_cores, uptime_s, load, mem_opt) =
            tokio::task::spawn_blocking(|| {
                let (cpu, c) = read_cpu_now();
                let up = read_uptime_s();
                let ld = read_loadavg();
                let mem = std::fs::read_to_string("/proc/meminfo")
                    .ok()
                    .and_then(|t| parse_meminfo(&t))
                    .map(|(total, used)| SystemMemory {
                        used,
                        total,
                        percent: round_places(((used as f64) / (total as f64)) * 100.0, 1),
                    });
                (cpu, c, up, ld, mem)
            })
            .await
            .unwrap_or((initial_cpu, cores, 0, [0.0, 0.0, 0.0], None));

        // Disk read with DISK_CAP_MS cap, falling back to non-stale cache if slow.
        let disk_res = tokio::time::timeout(
            Duration::from_millis(DISK_CAP_MS),
            tokio::task::spawn_blocking(read_disks_blocking),
        )
        .await;

        let disks = match disk_res {
            Ok(Ok(list)) => {
                guard.last_disks = Some((list.clone(), now_ms()));
                list
            }
            _ => match guard.last_disks {
                Some((ref cached, cached_at))
                    if now_ms().saturating_sub(cached_at) <= DISK_STALE_MS =>
                {
                    cached.clone()
                }
                _ => Vec::new(),
            },
        };

        guard.previous = Some((at, after_cpu, after_cores));

        let platform = if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(target_os = "windows") {
            "win32"
        } else {
            "other"
        };

        let report = SystemReport {
            sampled_at: at,
            platform,
            uptime_s,
            cpu_count: after_cores,
            cpu_percent: cpu_percent(before, after_cpu),
            memory: mem_opt,
            load: if platform == "win32" {
                None
            } else {
                Some(load)
            },
            disks,
        };
        guard.last = Some(report.clone());
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_computes_cpu_delta() {
        let s1 = "cpu  100 10 50 800 5 10 0 0 0 0\ncpu0 50 5 25 400 2 5 0 0 0 0\ncpu1 50 5 25 400 3 5 0 0 0 0\n";
        let s2 = "cpu  150 10 75 825 5 10 0 0 0 0\ncpu0 75 5 35 410 2 5 0 0 0 0\ncpu1 75 5 40 415 3 5 0 0 0 0\n";
        let (t1, c1) = parse_proc_stat(s1).expect("parse s1");
        let (t2, c2) = parse_proc_stat(s2).expect("parse s2");
        assert_eq!(c1, 2);
        assert_eq!(c2, 2);
        // busy delta = 50 + 25 = 75; idle delta = 25; total delta = 100 => 75.0%
        assert_eq!(cpu_percent(t1, t2), Some(75.0));
        // zero busy delta with positive idle delta => 0.0% (legal value)
        let t3 = CpuTimes {
            busy: t2.busy,
            total: t2.total + 100,
        };
        assert_eq!(cpu_percent(t2, t3), Some(0.0));
    }

    #[test]
    fn parses_meminfo_correctly() {
        let text = "MemTotal:       16384000 kB\nMemFree:         2000000 kB\nMemAvailable:    8192000 kB\n";
        let (total, used) = parse_meminfo(text).expect("parse meminfo");
        assert_eq!(total, 16384000 * 1024);
        assert_eq!(used, 8192000 * 1024);
    }
}
