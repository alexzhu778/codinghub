//! Port of `ovis/server/muse-store.ts`.
//!
//! Resolves which Muse Code session log a pane displays by matching `.session.lock` pid/host/mtime
//! against live foreground Muse processes and verifying that `session.jsonl` has not ended.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use ovis_conversation_and_ledgers::transcript_store::lru_set;
use ovis_herdr_client::PaneProcessInfo;
use ovis_herdr_layout::types::HerdrPane;
use ovis_launch_process_utils::process_start::{ProcessStartHost, process_start_upper_bound};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::MuseLogUnreadable;

const START_SLACK_MS: f64 = if cfg!(target_os = "macos") {
    3000.0
} else {
    20.0
};
const TAIL_BYTES: usize = 64 * 1024;
const LOCK_BYTES: usize = 1024;
const MAX_SESSIONS: usize = 4096;
const MISS_MS: f64 = 2000.0;
const MISS_CACHE_MAX: usize = 64;

fn session_uuid_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
    })
    .as_ref()
}

fn year_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}$").ok()).as_ref()
}

fn two_digit_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{2}$").ok()).as_ref()
}

fn lock_pid_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^pid=(\d+)$").ok())
        .as_ref()
}

fn lock_host_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^host=(.+)$").ok())
        .as_ref()
}

/// Checks whether `argv0` names `muse` or the versioned `muse-bin-<version>` binary.
#[must_use]
pub fn is_muse_executable(argv0: &str) -> bool {
    let normalized = argv0.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let stripped = if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    };
    stripped == "muse" || stripped.starts_with("muse-bin-")
}

/// Returns `$XDG_DATA_HOME/muse` when `$XDG_DATA_HOME` is an absolute path, else `~/.local/share/muse`.
#[must_use]
pub fn default_muse_data() -> String {
    let xdg = std::env::var("XDG_DATA_HOME").ok();
    let home = std::env::var("HOME").unwrap_or_default();
    default_muse_data_with(xdg.as_deref(), &home)
}

#[must_use]
pub fn default_muse_data_with(xdg_data_home: Option<&str>, home: &str) -> String {
    let base = match xdg_data_home {
        Some(xdg) if !xdg.is_empty() && Path::new(xdg).is_absolute() => PathBuf::from(xdg),
        _ => PathBuf::from(home).join(".local").join("share"),
    };
    base.join("muse").to_string_lossy().into_owned()
}

/// Parsed `.session.lock` content (`pid=<pid>` and optional `host=<host>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuseLock {
    pub pid: u64,
    pub host: Option<String>,
}

/// Parses `.session.lock` content; returns `None` if no `pid=<digits>` line is present.
#[must_use]
pub fn parse_muse_lock(text: &str) -> Option<MuseLock> {
    let pid_str = lock_pid_re()?
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())?;
    let pid = pid_str.parse::<u64>().ok()?;
    let host = lock_host_re()
        .and_then(|re| re.captures(text))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim_end_matches('\r').to_string());
    Some(MuseLock { pid, host })
}

fn open_readonly_nonblock(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().read(true).open(path)
    }
}

fn read_part(path: &Path, bytes: usize, from_end: bool) -> Option<String> {
    let mut file = open_readonly_nonblock(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len() as usize;
    let to_read = size.min(bytes);
    if from_end && size > to_read {
        file.seek(SeekFrom::Start((size - to_read) as u64)).ok()?;
    }
    let mut buf = vec![0u8; to_read];
    let mut read_total = 0usize;
    while read_total < to_read {
        let got = file.read(&mut buf[read_total..]).ok()?;
        if got == 0 {
            break;
        }
        read_total += got;
    }
    buf.truncate(read_total);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Returns `true` when `path` exists and its last complete record is not `session.end`.
#[must_use]
pub fn muse_session_live(path: &Path) -> bool {
    let Some(tail) = read_part(path, TAIL_BYTES, true) else {
        return false;
    };
    let mut lines: Vec<&str> = tail.split('\n').collect();
    if lines.pop() != Some("") {
        return true;
    }
    lines
        .last()
        .is_none_or(|line| !line.contains("\"payload_type\":\"session.end\""))
}

fn same_host(a: &str, b: &str) -> bool {
    let fa = a.split('.').next().unwrap_or("");
    let fb = b.split('.').next().unwrap_or("");
    fa.eq_ignore_ascii_case(fb)
}

fn list_matching_names(dir: &Path, pattern: &Regex) -> Option<Vec<String>> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Some(Vec::new());
    };
    let mut found = Vec::new();
    let mut count = 0usize;
    for entry in entries {
        count += 1;
        if count > MAX_SESSIONS {
            return None;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if pattern.is_match(&name) {
            found.push(name);
        }
    }
    Some(found)
}

/// Candidate Muse process owner (pid and start timestamp upper bound in epoch ms).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MuseOwner {
    pub pid: u64,
    #[serde(rename = "startedAt")]
    pub started_at: f64,
}

/// Bound Muse session log path and owning process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MuseBinding {
    pub path: String,
    pub owner: MuseOwner,
}

fn mtime_ms(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(dur.as_secs_f64() * 1000.0)
}

fn held_log(
    dir: &Path,
    owners: &[MuseOwner],
    host: &str,
) -> Result<Option<MuseBinding>, MuseLogUnreadable> {
    let lock = dir.join(".session.lock");
    let Some(written) = mtime_ms(&lock) else {
        return Ok(None);
    };
    let fresh: Vec<MuseOwner> = owners
        .iter()
        .copied()
        .filter(|owner| written >= owner.started_at - START_SLACK_MS)
        .collect();
    if fresh.is_empty() {
        return Ok(None);
    }
    let lock_text = read_part(&lock, LOCK_BYTES, false).unwrap_or_default();
    let Some(named) = parse_muse_lock(&lock_text) else {
        return Ok(None);
    };
    if let Some(ref lock_host) = named.host
        && !same_host(lock_host, host)
    {
        return Ok(None);
    }
    let Some(held) = fresh.into_iter().find(|owner| owner.pid == named.pid) else {
        return Ok(None);
    };
    let log = dir.join("session.jsonl");
    if muse_session_live(&log) {
        return Ok(Some(MuseBinding {
            path: log.to_string_lossy().into_owned(),
            owner: held,
        }));
    }
    match open_readonly_nonblock(&log) {
        Ok(_) => Ok(None),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(MuseLogUnreadable),
    }
}

/// Scans `<data>/sessions/YYYY/MM/DD/<uuid>` for the unique live session held by `owners`.
pub fn scan_store(
    data: &Path,
    owners: &[MuseOwner],
    host: &str,
) -> Result<Option<MuseBinding>, MuseLogUnreadable> {
    let (Some(y_re), Some(d2_re), Some(s_re)) = (year_re(), two_digit_re(), session_uuid_re())
    else {
        return Ok(None);
    };
    let patterns = [y_re, d2_re, d2_re, s_re];
    let mut dirs = vec![data.join("sessions")];
    for pattern in patterns {
        let mut next = Vec::new();
        for dir in &dirs {
            let Some(found) = list_matching_names(dir, pattern) else {
                return Ok(None);
            };
            for name in found {
                next.push(dir.join(name));
                if next.len() > MAX_SESSIONS {
                    return Ok(None);
                }
            }
        }
        dirs = next;
    }

    let mut found: Option<MuseBinding> = None;
    for dir in dirs {
        let held = held_log(&dir, owners, host)?;
        if held.is_none() {
            continue;
        }
        if found.is_some() {
            return Ok(None);
        }
        found = held;
    }
    Ok(found)
}

/// Bounded miss cache preventing repeated store scans within `MISS_MS` (2000 ms).
#[derive(Debug, Default)]
pub struct MuseMissCache {
    missed: IndexMap<String, f64>,
}

impl MuseMissCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            missed: IndexMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.missed.clear();
    }

    pub fn session_binding(
        &mut self,
        data: &Path,
        owners: &[MuseOwner],
        host: &str,
        now_ms: f64,
    ) -> Result<Option<MuseBinding>, MuseLogUnreadable> {
        let mut pids: Vec<u64> = owners.iter().map(|o| o.pid).collect();
        pids.sort_unstable();
        let pid_key = pids
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let scan_key = format!("{pid_key}\0{}", data.to_string_lossy());
        if self
            .missed
            .get(&scan_key)
            .copied()
            .is_some_and(|until| until > now_ms)
        {
            return Ok(None);
        }
        let found = scan_store(data, owners, host)?;
        if found.is_none() {
            lru_set(&mut self.missed, scan_key, now_ms + MISS_MS, MISS_CACHE_MAX);
            return Ok(None);
        }
        self.missed.shift_remove(&scan_key);
        Ok(found)
    }
}

fn global_miss_cache() -> &'static Mutex<MuseMissCache> {
    static CACHE: OnceLock<Mutex<MuseMissCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(MuseMissCache::new()))
}

/// Clears the process-wide Muse miss cache.
pub fn forget_muse_miss_cache() {
    let mut guard = global_miss_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.clear();
}

#[must_use]
pub fn now_epoch_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Finds the unique live Muse session log for `owners` on `host`, using the 2 s miss cache.
pub fn muse_session_for(
    data: &Path,
    owners: &[MuseOwner],
    host: &str,
    now_ms: f64,
) -> Result<Option<String>, MuseLogUnreadable> {
    let mut guard = global_miss_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Ok(guard
        .session_binding(data, owners, host, now_ms)?
        .map(|b| b.path))
}

/// Resolves the live Muse session binding for `pane` from its foreground processes without
/// populating the miss cache (matching `resolveMuseBinding` in `server/muse-store.ts`).
pub fn resolve_muse_binding(
    _pane: &HerdrPane,
    data: &Path,
    known: Option<&PaneProcessInfo>,
    process_host: &dyn ProcessStartHost,
    hostname: &str,
) -> Result<Option<MuseBinding>, MuseLogUnreadable> {
    let Some(info) = known else {
        return Ok(None);
    };
    let owners = collect_muse_owners(info, process_host);
    if owners.is_empty() {
        return Ok(None);
    }
    scan_store(data, &owners, hostname)
}

/// Resolves the live Muse session path for `pane` using the 2 s miss cache
/// (matching `resolveMuseSession` in `server/muse-store.ts`).
pub fn resolve_muse_session(
    _pane: &HerdrPane,
    data: &Path,
    known: Option<&PaneProcessInfo>,
    process_host: &dyn ProcessStartHost,
    hostname: &str,
    now_ms: f64,
) -> Result<Option<String>, MuseLogUnreadable> {
    let Some(info) = known else {
        return Ok(None);
    };
    let owners = collect_muse_owners(info, process_host);
    if owners.is_empty() {
        return Ok(None);
    }
    muse_session_for(data, &owners, hostname, now_ms)
}

fn collect_muse_owners(
    info: &PaneProcessInfo,
    process_host: &dyn ProcessStartHost,
) -> Vec<MuseOwner> {
    let mut owners = Vec::new();
    for proc in &info.foreground_processes {
        let pid_u64 = proc.pid;
        if pid_u64 <= 1 || pid_u64 > crate::devin::MAX_SAFE_INTEGER as u64 {
            continue;
        }
        let argv0 = proc
            .argv
            .as_ref()
            .and_then(|a| a.first())
            .map(String::as_str)
            .or(proc.argv0.as_deref())
            .unwrap_or("");
        if !is_muse_executable(argv0) {
            continue;
        }
        if let Some(started_at) = process_start_upper_bound(pid_u64, process_host) {
            owners.push(MuseOwner {
                pid: pid_u64,
                started_at,
            });
        }
    }
    owners
}
