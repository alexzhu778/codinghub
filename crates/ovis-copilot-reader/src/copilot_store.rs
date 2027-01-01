//! Port of `ovis/server/copilot-store.ts`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_conversation_and_ledgers::conversation_shared::check_bound;
use ovis_conversation_and_ledgers::datetime::parse_iso_date_ms;
use ovis_conversation_and_ledgers::transcript_store::{
    flag_values, is_path_inside, read_proc_stat_fields,
};
use ovis_herdr_env::env_traits::{CommandOutput, CommandRequest, Platform};
use ovis_launch_process_utils::error::LaunchProcessError;
use ovis_launch_process_utils::process_owner::{
    BirthReading, ProcessOwnerHost, ProcessProbe, read_process_birth,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::CopilotReaderError;
use crate::hmac::{fill_random_bytes, hex_encode};

const HEADER_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTORS: usize = 4096;
const LOG_WINDOW_BYTES: usize = 16 * 1024 * 1024;
const LOG_HASH_BYTES: usize = 64 * 1024 * 1024;
const MAX_LOG_ARCHIVES: usize = 16;
const LOG_TIMESTAMP_MARGIN_NS: i128 = 3_000_000_000;
const LOG_START_MARGIN_MS: i64 = 5_000;
const FOREGROUND_PREFIXES: [&str; 2] = [
    "Registering foreground session: ",
    "Unregistering foreground session: ",
];
const LIFECYCLE_WORDS: &str = "egistering foreground session: ";
const MAX_TRACKED_PROCESSES: usize = 256;

fn session_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
    })
    .as_ref()
}

fn log_name_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^process-(\d+)-(\d+)\.log$").ok())
        .as_ref()
}

fn log_line_time_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z) ").ok())
        .as_ref()
}

fn foreground_event_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z \[INFO\] (Registering foreground session: |Unregistering foreground session: )([\da-f-]{36})$").ok()
    })
    .as_ref()
}

fn tail_info_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d+Z \[INFO\] (.*)$").ok())
        .as_ref()
}

fn random_epoch_id() -> String {
    let mut bytes = [0u8; 16];
    fill_random_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex_encode(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(unix)]
fn stat_mtime_ns(meta: &Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

#[cfg(unix)]
fn stat_ctime_ns(meta: &Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
}

#[cfg(unix)]
fn is_transient_errno(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINTR | libc::EAGAIN | libc::EBUSY | libc::EIO | libc::ESTALE)
    )
}

#[cfg(unix)]
fn is_open_transient_errno(err: &std::io::Error) -> bool {
    err.kind() == ErrorKind::NotFound || is_transient_errno(err)
}

#[cfg(unix)]
fn is_unopenable_archive_errno(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::ELOOP)
    )
}

/// Real Linux [`ProcessOwnerHost`] reading `/proc/<pid>` without unsafe code.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinuxProcessOwnerHost;

impl ProcessOwnerHost for LinuxProcessOwnerHost {
    fn platform(&self) -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::Darwin
        } else if cfg!(target_os = "windows") {
            Platform::Win32
        } else {
            Platform::Other
        }
    }

    fn probe_process(&self, pid: u64) -> ProcessProbe {
        if Path::new(&format!("/proc/{pid}")).exists() {
            ProcessProbe::Running
        } else {
            ProcessProbe::Absent
        }
    }

    fn read_proc_stat(&self, pid: u64) -> Result<String, LaunchProcessError> {
        let path = format!("/proc/{pid}/stat");
        fs::read_to_string(&path).map_err(|source| LaunchProcessError::Io {
            path: Some(path),
            source,
        })
    }

    fn read_boot_id(&self) -> Result<String, LaunchProcessError> {
        let path = "/proc/sys/kernel/random/boot_id".to_string();
        fs::read_to_string(&path).map_err(|source| LaunchProcessError::Io {
            path: Some(path),
            source,
        })
    }

    fn run_command(&self, _req: &CommandRequest) -> Result<CommandOutput, LaunchProcessError> {
        Err(LaunchProcessError::Io {
            path: Some("/proc".to_string()),
            source: std::io::Error::new(
                ErrorKind::Unsupported,
                "external command execution not used on Linux",
            ),
        })
    }
}

/// Foreground session resolution mode for [`read_copilot_process_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessSessionMode {
    #[default]
    Current,
    Unregistered,
}

/// A resolved Copilot session bound to a running process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSession {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub path: PathBuf,
    pub logged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// Result of resolving a process's Copilot session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessResolution {
    Session(ProcessSession),
    Unavailable { diagnostic: &'static str },
}

impl ProcessResolution {
    /// Returns the resolved session if available.
    #[must_use]
    pub fn session(self) -> Option<ProcessSession> {
        match self {
            Self::Session(s) => Some(s),
            Self::Unavailable { .. } => None,
        }
    }

    /// Returns the diagnostic code if unavailable.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&'static str> {
        match self {
            Self::Session(_) => None,
            Self::Unavailable { diagnostic } => Some(diagnostic),
        }
    }
}

/// Process descriptor for [`copilot_handoff_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffProcess {
    pub pid: u32,
    pub argv: Vec<String>,
}

/// An unwritten process-held session whose `events.jsonl` does not exist yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwrittenSession {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForegroundBinding {
    session_id: String,
    generation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ForegroundState {
    Legacy,
    Selected(ForegroundBinding),
    Unregistered(Option<ForegroundBinding>),
    Unavailable(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

#[derive(Clone)]
struct ForegroundCheckpoint {
    dev: u64,
    ino: u64,
    path: PathBuf,
    size: usize,
    observed_size: usize,
    mtime_ns: i128,
    ctime_ns: i128,
    checked_at_ns: i128,
    pending_switch: bool,
    hash: Sha256,
    epoch: String,
    selection: ForegroundState,
    read_conflict: bool,
    newest_copy: Option<CopyStamp>,
}

#[derive(Debug, Clone)]
struct InitialLogRead {
    dev: u64,
    ino: u64,
    path: PathBuf,
    size: usize,
    hash: String,
}

#[derive(Default)]
struct ProcessLogOwner {
    started: String,
    observed: bool,
    initial_read: Option<InitialLogRead>,
    checkpoint: Option<ForegroundCheckpoint>,
    denial: Option<&'static str>,
}

/// Mutable state holding per-PID foreground log checkpoints.
#[derive(Default)]
pub struct ForegroundLogStore {
    processes: HashMap<u32, ProcessLogOwner>,
}

impl ForegroundLogStore {
    /// Creates an empty foreground log store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all tracked per-PID foreground log state.
    pub fn clear(&mut self) {
        self.processes.clear();
    }
}

fn global_store() -> &'static Mutex<ForegroundLogStore> {
    static STORE: OnceLock<Mutex<ForegroundLogStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(ForegroundLogStore::new()))
}

/// Clears the global process foreground log checkpoint cache.
pub fn forget_copilot_store_state() {
    if let Ok(mut guard) = global_store().lock() {
        guard.clear();
    }
}

fn now_checked_at_ns() -> i128 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_millis());
    (ms as i128) * 1_000_000
}

fn current_foreground(checkpoint: &ForegroundCheckpoint) -> ForegroundState {
    if !checkpoint.pending_switch || matches!(checkpoint.selection, ForegroundState::Unavailable(_))
    {
        return checkpoint.selection.clone();
    }
    match checkpoint.selection {
        ForegroundState::Unregistered(_) => {
            ForegroundState::Unavailable("copilot_session_unregistered")
        }
        _ => ForegroundState::Unavailable("copilot_log_partial"),
    }
}

#[cfg(unix)]
fn pread_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Option<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset).ok()?;
        if n == 0 {
            return None;
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Some(())
}

#[cfg(unix)]
fn log_prefix(file: &File, size: usize) -> Option<Sha256> {
    let mut bytes = vec![0u8; HEADER_BYTES];
    let mut hash = Sha256::new();
    let mut position = 0usize;
    while position < size {
        let length = bytes.len().min(size - position);
        pread_exact_at(file, &mut bytes[..length], position as u64)?;
        hash.update(&bytes[..length]);
        position += length;
    }
    Some(hash)
}

fn apply_lifecycle<F>(
    mut selected: ForegroundState,
    complete: &str,
    mut position: usize,
    generation: F,
) -> Option<ForegroundState>
where
    F: Fn(usize) -> String,
{
    let event_re = foreground_event_re()?;
    let sid_re = session_id_re()?;
    let mut counted = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = complete[search_from..].find(LIFECYCLE_WORDS) {
        let hit = search_from + rel;
        let start = complete[..hit].rfind('\n').map_or(0, |i| i + 1);
        let end = complete[hit..]
            .find('\n')
            .map_or(complete.len(), |i| hit + i);
        position += complete[counted..start].len();
        counted = start;
        search_from = end;

        if let Some(caps) = event_re.captures(&complete[start..end]) {
            let prefix = caps.get(1)?.as_str();
            let sid = caps.get(2)?.as_str();
            if !sid_re.is_match(sid) {
                return None;
            }
            if prefix == FOREGROUND_PREFIXES[0] {
                selected = ForegroundState::Selected(ForegroundBinding {
                    session_id: sid.to_string(),
                    generation: generation(position),
                });
            } else {
                let released = match &selected {
                    ForegroundState::Selected(binding) if binding.session_id == sid => {
                        Some(binding.clone())
                    }
                    ForegroundState::Legacy => Some(ForegroundBinding {
                        session_id: sid.to_string(),
                        generation: generation(position),
                    }),
                    _ => None,
                };
                selected = ForegroundState::Unregistered(released);
            }
        }
    }

    Some(selected)
}

fn archive_path(target: &Path, index: usize) -> PathBuf {
    let s = target.to_string_lossy();
    let base = s.strip_suffix(".log").unwrap_or(&s);
    PathBuf::from(format!("{base}.{index}.log"))
}

#[cfg(unix)]
fn newest_copy(target: &Path) -> Option<CopyStamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(archive_path(target, 1)).ok()?;
    Some(CopyStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime_ns: stat_mtime_ns(&meta),
        ctime_ns: stat_ctime_ns(&meta),
    })
}

fn older_log_copy(target: &Path, missing: usize) -> std::io::Result<bool> {
    for index in (missing + 1)..=MAX_LOG_ARCHIVES {
        match fs::symlink_metadata(archive_path(target, index)) {
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(false)
}

#[cfg(unix)]
fn open_readonly_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(unix)]
enum RotatedOutcome {
    Continued(ForegroundState),
    Uncontinued(ForegroundState),
    LogReadChanged,
    RotationGap,
    None,
}

#[cfg(unix)]
fn rotated_lifecycle(
    target: &Path,
    cached: &ForegroundCheckpoint,
    uid: u32,
    pid: u32,
) -> std::io::Result<RotatedOutcome> {
    use std::os::unix::fs::MetadataExt;

    struct ArchiveEntry {
        file: File,
        size: usize,
        dev: u64,
        ino: u64,
    }

    let mut archives: Vec<ArchiveEntry> = Vec::new();
    let consumed = hex_encode(&cached.hash.clone().finalize());
    let mut hashed = 0usize;
    let mut continued: Option<usize> = None;

    for index in 1..=MAX_LOG_ARCHIVES {
        let path = archive_path(target, index);
        let file = match open_readonly_nofollow(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if older_log_copy(target, index)? {
                    return Ok(RotatedOutcome::RotationGap);
                }
                break;
            }
            Err(err) => return Err(err),
        };
        let stat = file.metadata()?;
        let size = stat.len() as usize;
        let dev = stat.dev();
        let ino = stat.ino();
        let mtime_ns = stat_mtime_ns(&stat);
        if !stat.is_file() || stat.uid() != uid {
            return Ok(RotatedOutcome::None);
        }
        archives.push(ArchiveEntry {
            file,
            size,
            dev,
            ino,
        });
        if let Some(nc) = cached.newest_copy
            && dev == nc.dev
            && ino == nc.ino
            && stat.len() == nc.size
            && mtime_ns == nc.mtime_ns
        {
            break;
        }
        if size < cached.size {
            continue;
        }
        hashed = hashed.saturating_add(cached.size);
        if hashed > LOG_HASH_BYTES {
            return Ok(RotatedOutcome::None);
        }
        let idx = archives.len() - 1;
        if let Some(prefix_hash) = log_prefix(&archives[idx].file, cached.size)
            && hex_encode(&prefix_hash.finalize()) == consumed
        {
            continued = Some(idx);
        }
    }

    let Some(continued_idx) = continued else {
        return if matches!(cached.selection, ForegroundState::Unregistered(_)) {
            Ok(RotatedOutcome::Uncontinued(ForegroundState::Unregistered(
                None,
            )))
        } else {
            Ok(RotatedOutcome::None)
        };
    };

    let mut replayed = 0usize;
    for entry in &archives[..=continued_idx] {
        replayed = replayed.saturating_add(entry.size);
    }
    if replayed > LOG_HASH_BYTES {
        return Ok(RotatedOutcome::None);
    }

    let mut selected = cached.selection.clone();
    let epoch = &cached.epoch;
    for index in (0..=continued_idx).rev() {
        let entry = &archives[index];
        let start = if index == continued_idx {
            cached.size
        } else {
            0
        };
        let mut bytes = vec![0u8; entry.size.saturating_sub(start)];
        if pread_exact_at(&entry.file, &mut bytes, start as u64).is_none() {
            return Ok(RotatedOutcome::LogReadChanged);
        }
        let after = entry.file.metadata()?;
        if after.len() as usize != entry.size {
            return Ok(RotatedOutcome::LogReadChanged);
        }
        if !bytes.is_empty() && bytes[bytes.len() - 1] != b'\n' {
            return Ok(RotatedOutcome::None);
        }
        let text = String::from_utf8_lossy(&bytes);
        let dev = entry.dev;
        let ino = entry.ino;
        let Some(next) = apply_lifecycle(selected, &text, start, |pos| {
            format!("{pid}:{dev}:{ino}:{epoch}:{pos}")
        }) else {
            return Ok(RotatedOutcome::None);
        };
        selected = next;
    }

    Ok(RotatedOutcome::Continued(selected))
}

#[cfg(unix)]
enum ArchivedOutcome {
    State(ForegroundState),
    LogReadChanged,
    RotationGap,
    None,
}

#[cfg(unix)]
fn archived_lifecycle(
    target: &Path,
    open_uid: u32,
    open_size: usize,
    pid: u32,
) -> std::io::Result<ArchivedOutcome> {
    use std::os::unix::fs::MetadataExt;

    struct ArchiveEntry {
        path: PathBuf,
        file: File,
        size: usize,
        dev: u64,
        ino: u64,
        mtime_ns: i128,
        ctime_ns: i128,
    }

    let started = target
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|name| log_name_re()?.captures(name))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());

    let mut archives: Vec<ArchiveEntry> = Vec::new();
    let mut total = open_size;

    for index in 1..=MAX_LOG_ARCHIVES {
        let path = archive_path(target, index);
        let file = match open_readonly_nofollow(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if older_log_copy(target, index)? {
                    return Ok(ArchivedOutcome::RotationGap);
                }
                break;
            }
            Err(err) if is_unopenable_archive_errno(&err) => {
                return Ok(ArchivedOutcome::None);
            }
            Err(err) => return Err(err),
        };
        let stat = file.metadata()?;
        let size = stat.len() as usize;
        total = total.saturating_add(size);
        if !stat.is_file() || stat.uid() != open_uid || total > LOG_HASH_BYTES {
            return Ok(ArchivedOutcome::None);
        }
        archives.push(ArchiveEntry {
            path,
            file,
            size,
            dev: stat.dev(),
            ino: stat.ino(),
            mtime_ns: stat_mtime_ns(&stat),
            ctime_ns: stat_ctime_ns(&stat),
        });
    }

    let Some(started_ms) = started else {
        return Ok(ArchivedOutcome::None);
    };
    if archives.is_empty() {
        return Ok(ArchivedOutcome::None);
    }

    let mut selected = ForegroundState::Legacy;
    let mut starts_at_launch = true;
    let mut starts_after_launch = false;

    for index in (0..archives.len()).rev() {
        let entry = &archives[index];
        let mut bytes = vec![0u8; entry.size];
        if pread_exact_at(&entry.file, &mut bytes, 0).is_none() {
            return Ok(ArchivedOutcome::LogReadChanged);
        }
        let after = entry.file.metadata()?;
        if after.len() as usize != entry.size
            || stat_mtime_ns(&after) != entry.mtime_ns
            || stat_ctime_ns(&after) != entry.ctime_ns
        {
            return Ok(ArchivedOutcome::LogReadChanged);
        }
        if index == archives.len() - 1 {
            let head_len = bytes.len().min(64);
            let head = String::from_utf8_lossy(&bytes[..head_len]);
            let first = log_line_time_re()
                .and_then(|re| re.captures(&head))
                .and_then(|c| c.get(1))
                .and_then(|m| parse_iso_date_ms(m.as_str()));
            starts_at_launch = first.is_some_and(|f| {
                f >= started_ms && f.saturating_sub(started_ms) <= LOG_START_MARGIN_MS
            });
            starts_after_launch =
                first.is_some_and(|f| f.saturating_sub(started_ms) > LOG_START_MARGIN_MS);
            if !starts_at_launch {
                selected = ForegroundState::Unavailable("copilot_log_gap");
            }
        }
        if entry.size > 0 && bytes[entry.size - 1] != b'\n' {
            return Ok(ArchivedOutcome::None);
        }
        let text = String::from_utf8_lossy(&bytes);
        let dev = entry.dev;
        let ino = entry.ino;
        let Some(next) = apply_lifecycle(selected, &text, 0, |pos| {
            format!("{pid}:{dev}:{ino}:copies:{pos}")
        }) else {
            return Ok(ArchivedOutcome::None);
        };
        selected = next;
    }

    for entry in &archives {
        let Ok(now) = fs::symlink_metadata(&entry.path) else {
            return Ok(ArchivedOutcome::LogReadChanged);
        };
        if now.dev() != entry.dev || now.ino() != entry.ino {
            return Ok(ArchivedOutcome::LogReadChanged);
        }
    }
    if fs::symlink_metadata(archive_path(target, archives.len() + 1)).is_ok() {
        return Ok(ArchivedOutcome::LogReadChanged);
    }

    if starts_at_launch
        || starts_after_launch
        || !matches!(selected, ForegroundState::Unavailable(_))
    {
        Ok(ArchivedOutcome::State(selected))
    } else {
        Ok(ArchivedOutcome::None)
    }
}

fn refresh_keeps(selection: &ForegroundState, held: Option<&HashSet<String>>) -> bool {
    let only_bound = |session_id: &str| -> bool {
        held.is_some_and(|set| set.iter().all(|id| id == session_id))
    };
    match selection {
        ForegroundState::Selected(binding) => {
            held.is_some_and(|set| set.contains(&binding.session_id))
                && only_bound(&binding.session_id)
        }
        ForegroundState::Unregistered(binding) => match binding {
            None => true,
            Some(b) => only_bound(&b.session_id),
        },
        ForegroundState::Legacy | ForegroundState::Unavailable(_) => false,
    }
}

#[cfg(unix)]
enum ScanOutcome {
    State(ForegroundState),
    LogReadChanged,
}

#[cfg(unix)]
fn logged_foreground(
    store_state: &mut ForegroundLogStore,
    pid: u32,
    log_directories: &[PathBuf],
    store: &Path,
    host: &dyn ProcessOwnerHost,
    checked_at_ns: i128,
) -> std::io::Result<ForegroundState> {
    for _ in 0..2 {
        match scan_foreground_log(
            store_state,
            pid,
            log_directories,
            store,
            host,
            checked_at_ns,
        )? {
            ScanOutcome::State(state) => return Ok(state),
            ScanOutcome::LogReadChanged => continue,
        }
    }
    Ok(ForegroundState::Unavailable("copilot_log_read_raced"))
}

#[cfg(unix)]
fn scan_foreground_log(
    store_state: &mut ForegroundLogStore,
    pid: u32,
    log_directories: &[PathBuf],
    store: &Path,
    host: &dyn ProcessOwnerHost,
    checked_at_ns: i128,
) -> std::io::Result<ScanOutcome> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    if !cfg!(target_os = "linux") {
        return Ok(ScanOutcome::State(ForegroundState::Unavailable(
            "copilot_process_unproved",
        )));
    }
    let started = match read_process_birth(u64::from(pid), host) {
        BirthReading::Identified { birth } => birth.value,
        BirthReading::Absent | BirthReading::Unknown => {
            return Ok(ScanOutcome::State(ForegroundState::Unavailable(
                "copilot_process_unproved",
            )));
        }
    };

    let needs_reset = store_state
        .processes
        .get(&pid)
        .is_some_and(|o| o.started != started);
    if needs_reset {
        store_state.processes.remove(&pid);
    }

    if !store_state.processes.contains_key(&pid) {
        if store_state.processes.len() >= MAX_TRACKED_PROCESSES {
            let stale: Vec<u32> = store_state
                .processes
                .iter()
                .filter_map(|(&prev_pid, prev)| {
                    match read_process_birth(u64::from(prev_pid), host) {
                        BirthReading::Absent => Some(prev_pid),
                        BirthReading::Identified { birth } if birth.value != prev.started => {
                            Some(prev_pid)
                        }
                        _ => None,
                    }
                })
                .collect();
            for stale_pid in stale {
                store_state.processes.remove(&stale_pid);
            }
        }
        if store_state.processes.len() >= MAX_TRACKED_PROCESSES {
            return Ok(ScanOutcome::State(ForegroundState::Unavailable(
                "copilot_reader_capacity",
            )));
        }
        store_state.processes.insert(
            pid,
            ProcessLogOwner {
                started,
                observed: false,
                initial_read: None,
                checkpoint: None,
                denial: None,
            },
        );
    }

    let owner = match store_state.processes.get_mut(&pid) {
        Some(o) => o,
        None => {
            return Ok(ScanOutcome::State(ForegroundState::Unavailable(
                "copilot_reader_capacity",
            )));
        }
    };

    let observed_before = owner.observed;
    let deny = |owner: &mut ProcessLogOwner, diagnostic: &'static str| -> ScanOutcome {
        owner.initial_read = None;
        owner.denial = Some(diagnostic);
        if let Some(cp) = owner.checkpoint.as_mut() {
            cp.selection = ForegroundState::Unavailable(diagnostic);
        }
        ScanOutcome::State(ForegroundState::Unavailable(diagnostic))
    };

    let entries = fs::read_dir(format!("/proc/{pid}/fd"))?;
    let mut found = ForegroundState::Legacy;
    let mut log_found = false;
    let mut logged: Option<(PathBuf, u64, u64)> = None;
    let mut count = 0usize;
    let pid_str = pid.to_string();

    for entry_res in entries {
        let entry = entry_res?;
        count += 1;
        if count > MAX_DESCRIPTORS {
            return Ok(deny(owner, "copilot_log_limit"));
        }
        let fd_path = entry.path();
        let target = match fs::read_link(&fd_path) {
            Ok(p) => p,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) if is_transient_errno(&err) => {
                if let Some(cp) = owner.checkpoint.as_mut() {
                    cp.read_conflict = true;
                }
                return Ok(ScanOutcome::LogReadChanged);
            }
            Err(_) => return Ok(deny(owner, "copilot_log_unreadable")),
        };

        let target_str = target.to_string_lossy();
        if let Some(stripped) = target_str.strip_suffix(" (deleted)")
            && let Some(base) = Path::new(stripped).file_name().and_then(|n| n.to_str())
            && log_name_re().is_some_and(|re| re.is_match(base))
        {
            owner.observed = true;
            return Ok(deny(owner, "copilot_log_missing"));
        }

        let in_log_dir = target
            .parent()
            .is_some_and(|parent| log_directories.iter().any(|dir| dir == parent));
        let pid_matches = target
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|base| log_name_re()?.captures(base))
            .and_then(|c| c.get(2))
            .is_some_and(|m| m.as_str() == pid_str);
        if !in_log_dir || !pid_matches {
            continue;
        }

        if log_found
            && let Some((ref logged_target, logged_dev, logged_ino)) = logged
            && &target == logged_target
            && let Ok(twin) = fs::metadata(&fd_path)
            && twin.dev() == logged_dev
            && twin.ino() == logged_ino
        {
            continue;
        }

        owner.observed = true;
        if log_found {
            return Ok(deny(owner, "copilot_log_ambiguous"));
        }
        log_found = true;

        let handle_err = |owner: &mut ProcessLogOwner, err: std::io::Error| -> ScanOutcome {
            if is_open_transient_errno(&err) {
                if let Some(cp) = owner.checkpoint.as_mut() {
                    cp.read_conflict = true;
                }
                ScanOutcome::LogReadChanged
            } else {
                deny(owner, "copilot_log_unreadable")
            }
        };

        let canonical_target = match fs::canonicalize(&target) {
            Ok(p) => p,
            Err(err) => return Ok(handle_err(owner, err)),
        };
        if canonical_target != target {
            return Ok(deny(owner, "copilot_log_replaced"));
        }

        // `/proc/<pid>/fd/<n>` is a magic symlink; open with O_NONBLOCK (without O_NOFOLLOW).
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fd_path)
        {
            Ok(f) => f,
            Err(err) => return Ok(handle_err(owner, err)),
        };

        let stat = match file.metadata() {
            Ok(m) => m,
            Err(err) => return Ok(handle_err(owner, err)),
        };
        let dev = stat.dev();
        let ino = stat.ino();
        let mtime_ns = stat_mtime_ns(&stat);
        let ctime_ns = stat_ctime_ns(&stat);
        logged = Some((target.clone(), dev, ino));

        let named = match fs::metadata(&target) {
            Ok(m) => m,
            Err(err) => return Ok(handle_err(owner, err)),
        };
        if !stat.is_file() || dev != named.dev() || ino != named.ino() {
            return Ok(deny(owner, "copilot_log_replaced"));
        }
        if stat.len() > LOG_HASH_BYTES as u64 {
            return Ok(deny(owner, "copilot_log_limit"));
        }
        let size = stat.len() as usize;
        let newest = newest_copy(&target);

        if let Some(cached) = owner.checkpoint.as_ref()
            && !cached.read_conflict
            && cached.dev == dev
            && cached.ino == ino
            && cached.path == target
            && cached.observed_size == size
            && cached.mtime_ns == mtime_ns
            && cached.ctime_ns == ctime_ns
            && checked_at_ns >= cached.checked_at_ns
            && cached.checked_at_ns - mtime_ns >= LOG_TIMESTAMP_MARGIN_NS
            && cached.checked_at_ns - ctime_ns >= LOG_TIMESTAMP_MARGIN_NS
        {
            found = current_foreground(cached);
            continue;
        }

        let prefix = owner
            .checkpoint
            .as_ref()
            .filter(|c| size >= c.size)
            .and_then(|c| log_prefix(&file, c.size));

        let mut held: Option<HashSet<String>> = None;
        if let Some(cached) = owner.checkpoint.as_mut()
            && size > 0
            && size == cached.size
            && cached.observed_size == size
            && mtime_ns != ctime_ns
            && (mtime_ns != cached.mtime_ns || ctime_ns != cached.ctime_ns)
            && matches!(
                cached.selection,
                ForegroundState::Selected(_) | ForegroundState::Unregistered(Some(_))
            )
        {
            held = held_sessions(pid, store);
            if held.is_none() {
                cached.read_conflict = true;
                return Ok(ScanOutcome::LogReadChanged);
            }
        }

        let changed: Option<&'static str> = if let Some(cached) = owner.checkpoint.as_ref() {
            if cached.dev != dev || cached.ino != ino || cached.path != target {
                Some("copilot_log_replaced")
            } else if size < cached.observed_size {
                Some("copilot_log_truncated")
            } else if size.saturating_sub(cached.size) > LOG_WINDOW_BYTES {
                Some("copilot_log_gap")
            } else if prefix.as_ref().map(|h| hex_encode(&h.clone().finalize()))
                != Some(hex_encode(&cached.hash.clone().finalize()))
            {
                Some("copilot_log_rewritten")
            } else {
                let older_missing_copy = match older_log_copy(&target, 1) {
                    Ok(v) => v,
                    Err(err) => return Ok(handle_err(owner, err)),
                };
                if newest != cached.newest_copy || (newest.is_none() && older_missing_copy) {
                    Some("copilot_log_rewritten")
                } else if size == cached.size
                    && (mtime_ns != cached.mtime_ns || ctime_ns != cached.ctime_ns)
                    && !(size > 0
                        && cached.observed_size == size
                        && mtime_ns != ctime_ns
                        && refresh_keeps(&cached.selection, held.as_ref()))
                {
                    Some("copilot_log_metadata_changed")
                } else {
                    None
                }
            }
        } else {
            None
        };

        let same = owner.checkpoint.is_some() && changed.is_none();
        let rotation = if let Some(cached) = owner.checkpoint.as_ref()
            && size <= LOG_WINDOW_BYTES
            && matches!(
                changed,
                Some("copilot_log_truncated" | "copilot_log_rewritten")
            ) {
            match rotated_lifecycle(&target, cached, stat.uid(), pid) {
                Ok(r) => r,
                Err(err) => return Ok(handle_err(owner, err)),
            }
        } else {
            RotatedOutcome::None
        };

        if matches!(rotation, RotatedOutcome::LogReadChanged) {
            if let Some(cp) = owner.checkpoint.as_mut() {
                cp.read_conflict = true;
            }
            return Ok(ScanOutcome::LogReadChanged);
        }

        let (rotated_selection, rotated_continued, rotation_is_gap) = match rotation {
            RotatedOutcome::Continued(s) => (Some(s), true, false),
            RotatedOutcome::Uncontinued(s) => (Some(s), false, false),
            RotatedOutcome::RotationGap => (None, false, true),
            RotatedOutcome::None | RotatedOutcome::LogReadChanged => (None, false, false),
        };

        let epoch = if same {
            owner
                .checkpoint
                .as_ref()
                .map(|c| c.epoch.clone())
                .unwrap_or_else(random_epoch_id)
        } else {
            random_epoch_id()
        };
        let start = if same {
            owner.checkpoint.as_ref().map_or(0, |c| c.size)
        } else {
            size.saturating_sub(LOG_WINDOW_BYTES)
        };

        let mut bytes = vec![0u8; size.saturating_sub(start)];
        let read_ok = pread_exact_at(&file, &mut bytes, start as u64).is_some();

        let initial_continues = owner.initial_read.as_ref().is_some_and(|init| {
            start == 0
                && init.dev == dev
                && init.ino == ino
                && init.path == target
                && read_ok
                && bytes.len() >= init.size
                && hex_encode(&Sha256::digest(&bytes[..init.size])) == init.hash
        });

        let hash_opt = if same {
            prefix
        } else {
            log_prefix(&file, start)
        };
        let initial_log = !same && start == 0 && (!observed_before || initial_continues);

        let archived = if !same
            && start == 0
            && owner.checkpoint.is_none()
            && owner.denial.is_none()
            && (owner.initial_read.is_none() || initial_continues)
        {
            match archived_lifecycle(&target, stat.uid(), size, pid) {
                Ok(a) => a,
                Err(err) => return Ok(handle_err(owner, err)),
            }
        } else {
            ArchivedOutcome::None
        };

        let archived_is_gap = matches!(archived, ArchivedOutcome::RotationGap);
        let archived_changed = matches!(archived, ArchivedOutcome::LogReadChanged);
        let chain = match archived {
            ArchivedOutcome::State(s) => Some(s),
            _ => None,
        };
        let from_copies = chain
            .as_ref()
            .is_some_and(|c| initial_log || !matches!(c, ForegroundState::Legacy));

        let after = match file.metadata() {
            Ok(m) => m,
            Err(err) => return Ok(handle_err(owner, err)),
        };

        if archived_changed
            || !read_ok
            || hash_opt.is_none()
            || after.len() != stat.len()
            || stat_mtime_ns(&after) != mtime_ns
            || stat_ctime_ns(&after) != ctime_ns
            || (from_copies && newest_copy(&target) != newest)
        {
            if let Some(cp) = owner.checkpoint.as_mut() {
                cp.read_conflict = true;
            } else if (!observed_before || initial_continues)
                && start == 0
                && read_ok
                && let Some(mut h) = hash_opt
            {
                h.update(&bytes);
                owner.initial_read = Some(InitialLogRead {
                    dev,
                    ino,
                    path: target,
                    size,
                    hash: hex_encode(&h.finalize()),
                });
            } else {
                owner.initial_read = None;
            }
            return Ok(ScanOutcome::LogReadChanged);
        }

        let Some(mut hash) = hash_opt else {
            return Ok(ScanOutcome::LogReadChanged);
        };

        let text = String::from_utf8_lossy(&bytes);
        let skip = if start == 0 || same {
            0
        } else {
            text.find('\n').map_or(0, |i| i + 1)
        };
        let complete_end = text.rfind('\n').map_or(0, |i| i + 1);
        let complete = if complete_end >= skip {
            &text[skip..complete_end]
        } else {
            ""
        };
        if start > 0 && complete.is_empty() && !same {
            return Ok(deny(owner, "copilot_log_gap"));
        }

        let previous = if same {
            owner
                .checkpoint
                .as_ref()
                .map_or(ForegroundState::Legacy, |c| c.selection.clone())
        } else if from_copies {
            chain.unwrap_or(ForegroundState::Legacy)
        } else if initial_log {
            ForegroundState::Legacy
        } else if let Some(rot_sel) = rotated_selection {
            rot_sel
        } else {
            ForegroundState::Unavailable(changed.or(owner.denial).unwrap_or(if start > 0 {
                "copilot_log_gap"
            } else {
                "copilot_log_read_raced"
            }))
        };

        let position = start + text[..skip].len();
        let lost_complete_lines = owner.checkpoint.as_ref().is_some_and(|c| {
            changed == Some("copilot_log_truncated") && size < c.size && !rotated_continued
        });
        let selected = if lost_complete_lines {
            previous.clone()
        } else {
            let Some(next) = apply_lifecycle(previous.clone(), complete, position, |at| {
                format!("{pid}:{dev}:{ino}:{epoch}:{at}")
            }) else {
                return Ok(deny(owner, "copilot_log_unreadable"));
            };
            next
        };

        if rotation_is_gap && selected == previous {
            if let Some(cp) = owner.checkpoint.as_mut() {
                cp.read_conflict = true;
            }
            return Ok(ScanOutcome::LogReadChanged);
        }
        if archived_is_gap && selected == previous {
            owner.observed = observed_before;
            return Ok(ScanOutcome::LogReadChanged);
        }

        let complete_bytes = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        hash.update(&bytes[..complete_bytes]);
        let tail = &text[complete_end..];
        let message = tail_info_re()
            .and_then(|re| re.captures(tail))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str());
        let pending_switch = !tail.is_empty()
            && (matches!(
                selected,
                ForegroundState::Unavailable(_) | ForegroundState::Unregistered(_)
            ) || (tail.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && (message.is_none()
                    || FOREGROUND_PREFIXES.iter().any(|ev| {
                        message.is_some_and(|m| ev.starts_with(m) || m.starts_with(ev))
                    }))));

        let checkpoint = ForegroundCheckpoint {
            dev,
            ino,
            path: target,
            size: start + complete_bytes,
            observed_size: size,
            mtime_ns,
            ctime_ns,
            checked_at_ns,
            pending_switch,
            hash,
            epoch,
            selection: selected.clone(),
            read_conflict: false,
            newest_copy: newest,
        };

        let should_store_checkpoint =
            lost_complete_lines || (!rotated_continued && !from_copies) || checkpoint.size > 0;
        let current = current_foreground(&checkpoint);
        if should_store_checkpoint {
            owner.checkpoint = Some(checkpoint);
        }
        match selected {
            ForegroundState::Unavailable(diag) => owner.denial = Some(diag),
            ForegroundState::Selected(_) | ForegroundState::Legacy => owner.denial = None,
            ForegroundState::Unregistered(_) => {}
        }
        owner.initial_read = None;
        found = current;
    }

    if !log_found && owner.observed {
        Ok(deny(owner, "copilot_log_missing"))
    } else {
        Ok(ScanOutcome::State(found))
    }
}

/// Opens a Copilot transcript file safely (`O_NONBLOCK | O_NOFOLLOW`), verifying canonical path,
/// regular file identity, active file binding, and matching `session.start` header.
#[cfg(unix)]
pub fn open_copilot_file(file: &Path) -> Result<File, CopilotReaderError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let canonical = fs::canonicalize(file)?;
    if canonical != file {
        return Err(CopilotReaderError::NonCanonicalPath {
            path: file.to_path_buf(),
        });
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(file)?;
    let stat = opened.metadata()?;
    let path_stat = fs::metadata(file)?;
    if !stat.is_file() || path_stat.dev() != stat.dev() || path_stat.ino() != stat.ino() {
        return Err(CopilotReaderError::NotRegularCanonicalFile {
            path: file.to_path_buf(),
        });
    }
    check_bound(file, &opened)?;

    if let Some(session) = file
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        && session_id_re().is_some_and(|re| re.is_match(session))
    {
        use std::os::unix::fs::FileExt;
        let want = (stat.len() as usize).min(HEADER_BYTES);
        let mut bytes = vec![0u8; want];
        let length = opened.read_at(&mut bytes, 0)?;
        let Some(newline) = bytes[..length].iter().position(|&b| b == b'\n') else {
            return Err(CopilotReaderError::IncompleteTranscriptHeader {
                path: file.to_path_buf(),
            });
        };
        let header: Value = serde_json::from_slice(&bytes[..newline])?;
        let header_ok = header.as_object().is_some_and(|obj| {
            obj.get("type").and_then(Value::as_str) == Some("session.start")
                && obj
                    .get("data")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("sessionId"))
                    .and_then(Value::as_str)
                    == Some(session)
        });
        if !header_ok {
            return Err(CopilotReaderError::HeaderSessionMismatch {
                path: file.to_path_buf(),
            });
        }
    }

    Ok(opened)
}

#[cfg(unix)]
enum HeldScan {
    Sessions(HashSet<String>),
    Retry,
    Invalid,
}

#[cfg(unix)]
fn scan_held_sessions(pid: u32, store: &Path) -> HeldScan {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return HeldScan::Invalid;
    };
    let mut sessions = HashSet::new();
    let mut count = 0usize;
    let hold_name = format!("inuse.{pid}.hold");
    let Some(sid_re) = session_id_re() else {
        return HeldScan::Invalid;
    };

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            return HeldScan::Invalid;
        };
        count += 1;
        if count > MAX_DESCRIPTORS {
            return HeldScan::Invalid;
        }
        let fd_path = entry.path();
        let target = match fs::read_link(&fd_path) {
            Ok(p) => p,
            Err(err) if err.kind() == ErrorKind::NotFound => return HeldScan::Retry,
            Err(_) => return HeldScan::Invalid,
        };
        if !is_path_inside(store, &target, true) {
            continue;
        }
        let Ok(rel) = target.strip_prefix(store) else {
            continue;
        };
        let parts: Vec<&str> = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        if parts.len() != 2 || !sid_re.is_match(parts[0]) || parts[1] != hold_name {
            let target_s = target.to_string_lossy();
            if target_s.contains("inuse.") || target_s.contains(".hold") {
                return HeldScan::Invalid;
            }
            continue;
        }
        let session_dir = store.join(parts[0]);
        if fs::canonicalize(&session_dir).ok().as_deref() != Some(session_dir.as_path())
            || fs::canonicalize(&target).ok().as_deref() != Some(target.as_path())
        {
            return HeldScan::Invalid;
        }
        let (Ok(marker), Ok(open)) = (fs::metadata(&target), fs::metadata(&fd_path)) else {
            return HeldScan::Invalid;
        };
        if !marker.is_file()
            || !open.is_file()
            || marker.dev() != open.dev()
            || marker.ino() != open.ino()
        {
            return HeldScan::Invalid;
        }
        sessions.insert(parts[0].to_string());
    }

    HeldScan::Sessions(sessions)
}

/// Scans `/proc/<pid>/fd` for canonical `inuse.<pid>.hold` session markers inside `store`.
#[cfg(unix)]
#[must_use]
pub fn held_sessions(pid: u32, store: &Path) -> Option<HashSet<String>> {
    for _ in 0..2 {
        match scan_held_sessions(pid, store) {
            HeldScan::Sessions(set) => return Some(set),
            HeldScan::Retry => continue,
            HeldScan::Invalid => return None,
        }
    }
    None
}

struct StoreLayout {
    store: PathBuf,
    logs: Vec<PathBuf>,
}

fn copilot_store_layout(environment: Option<&[String]>, argv: &[String]) -> Option<StoreLayout> {
    let env = environment?;
    let values = |key: &str| -> Vec<&str> {
        let prefix = format!("{key}=");
        env.iter()
            .filter_map(|item| item.strip_prefix(&prefix))
            .collect()
    };
    let home = values("HOME");
    let explicit = values("COPILOT_HOME");
    if home.len() > 1 || explicit.len() > 1 {
        return None;
    }
    let config = flag_values(argv, "--config-dir");
    if config.len() > 1 {
        return None;
    }
    let chosen: PathBuf = if let Some(c) = config.first() {
        PathBuf::from(c)
    } else if let Some(e) = explicit.first() {
        PathBuf::from(e)
    } else if let Some(h) = home.first()
        && !h.is_empty()
    {
        Path::new(h).join(".copilot")
    } else {
        PathBuf::new()
    };
    if !chosen.is_absolute() {
        return None;
    }
    let canonical_home = fs::canonicalize(&chosen).ok()?;
    if !fs::metadata(&canonical_home).ok()?.is_dir() {
        return None;
    }
    let store = canonical_home.join("session-state");
    if fs::canonicalize(&store).ok().as_deref() != Some(store.as_path()) {
        return None;
    }
    let log_options = flag_values(argv, "--log-dir");
    if log_options.len() > 1
        || (!log_options.is_empty() && !Path::new(&log_options[0]).is_absolute())
    {
        return None;
    }
    let logs = if !log_options.is_empty() {
        log_options.into_iter().map(PathBuf::from).collect()
    } else {
        let mut dirs = vec![canonical_home.join("logs")];
        if let Some(h) = home.first()
            && !h.is_empty()
        {
            dirs.push(Path::new(h).join(".copilot").join("logs"));
        }
        dirs
    };
    Some(StoreLayout { store, logs })
}

/// Validates and returns the canonical `events.jsonl` path for a Copilot API session ID.
#[cfg(unix)]
#[must_use]
pub fn copilot_api_transcript(
    session_id: &str,
    environment: Option<&[String]>,
    argv: &[String],
) -> Option<PathBuf> {
    if !session_id_re()?.is_match(session_id) {
        return None;
    }
    let layout = copilot_store_layout(environment, argv)?;
    let directory = layout.store.join(session_id);
    if fs::canonicalize(&directory).ok().as_deref() != Some(directory.as_path()) {
        return None;
    }
    let path = directory.join("events.jsonl");
    let _file = open_copilot_file(&path).ok()?;
    Some(path)
}

/// Resolves the Copilot session for `pid` using an explicit [`ForegroundLogStore`], host, and timestamp.
#[cfg(unix)]
pub fn read_copilot_process_session_with(
    store_state: &mut ForegroundLogStore,
    environment: Option<&[String]>,
    argv: &[String],
    pid: u32,
    mode: ProcessSessionMode,
    host: &dyn ProcessOwnerHost,
    checked_at_ns: i128,
) -> ProcessResolution {
    if pid < 1 {
        return ProcessResolution::Unavailable {
            diagnostic: "copilot_process_unproved",
        };
    }
    let Some(layout) = copilot_store_layout(environment, argv) else {
        return ProcessResolution::Unavailable {
            diagnostic: "copilot_store_unproved",
        };
    };
    let StoreLayout { store, logs } = layout;

    let foreground = match logged_foreground(store_state, pid, &logs, &store, host, checked_at_ns) {
        Ok(fg) => fg,
        Err(_) => {
            return ProcessResolution::Unavailable {
                diagnostic: "copilot_log_unreadable",
            };
        }
    };
    if let ForegroundState::Unavailable(diagnostic) = foreground {
        return ProcessResolution::Unavailable { diagnostic };
    }

    let canonical_events = |session_id: &str| -> Option<PathBuf> {
        let directory = store.join(session_id);
        (fs::canonicalize(&directory).ok().as_deref() == Some(directory.as_path()))
            .then(|| directory.join("events.jsonl"))
    };

    if mode == ProcessSessionMode::Unregistered {
        let ended = match foreground {
            ForegroundState::Unregistered(binding) => binding,
            _ => None,
        };
        let Some(ended) = ended else {
            return ProcessResolution::Unavailable {
                diagnostic: "copilot_session_unregistered",
            };
        };
        return match canonical_events(&ended.session_id) {
            Some(path) => ProcessResolution::Session(ProcessSession {
                session_id: ended.session_id,
                path,
                logged: true,
                generation: Some(ended.generation),
            }),
            None => ProcessResolution::Unavailable {
                diagnostic: "copilot_session_directory_unproved",
            },
        };
    }

    match foreground {
        ForegroundState::Unregistered(_) => ProcessResolution::Unavailable {
            diagnostic: "copilot_session_unregistered",
        },
        ForegroundState::Selected(binding) => match canonical_events(&binding.session_id) {
            Some(path) => ProcessResolution::Session(ProcessSession {
                session_id: binding.session_id,
                path,
                logged: true,
                generation: Some(binding.generation),
            }),
            None => ProcessResolution::Unavailable {
                diagnostic: "copilot_session_directory_unproved",
            },
        },
        ForegroundState::Legacy => {
            let Some(held) = held_sessions(pid, &store) else {
                return ProcessResolution::Unavailable {
                    diagnostic: "copilot_marker_unreadable",
                };
            };
            if held.is_empty() {
                return ProcessResolution::Unavailable {
                    diagnostic: "copilot_marker_missing",
                };
            }
            if held.len() != 1 {
                return ProcessResolution::Unavailable {
                    diagnostic: "copilot_marker_ambiguous",
                };
            }
            let Some(session) = held.into_iter().next() else {
                return ProcessResolution::Unavailable {
                    diagnostic: "copilot_marker_missing",
                };
            };
            match canonical_events(&session) {
                Some(path) => ProcessResolution::Session(ProcessSession {
                    session_id: session,
                    path,
                    logged: false,
                    generation: None,
                }),
                None => ProcessResolution::Unavailable {
                    diagnostic: "copilot_session_directory_unproved",
                },
            }
        }
        ForegroundState::Unavailable(diagnostic) => ProcessResolution::Unavailable { diagnostic },
    }
}

/// Resolves the Copilot session for `pid` using the global foreground log cache.
#[cfg(unix)]
#[must_use]
pub fn read_copilot_process_session(
    environment: Option<&[String]>,
    argv: &[String],
    pid: u32,
    mode: ProcessSessionMode,
) -> ProcessResolution {
    let Ok(mut guard) = global_store().lock() else {
        return ProcessResolution::Unavailable {
            diagnostic: "copilot_log_unreadable",
        };
    };
    read_copilot_process_session_with(
        &mut guard,
        environment,
        argv,
        pid,
        mode,
        &LinuxProcessOwnerHost,
        now_checked_at_ns(),
    )
}

/// Convenience wrapper returning only the resolved [`ProcessSession`], if any.
#[cfg(unix)]
#[must_use]
pub fn copilot_process_session(
    environment: Option<&[String]>,
    argv: &[String],
    pid: u32,
    mode: ProcessSessionMode,
) -> Option<ProcessSession> {
    read_copilot_process_session(environment, argv, pid, mode).session()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxGroup {
    parent: i64,
    group: i64,
    session: i64,
    terminal: i64,
    foreground: i64,
    birth: i64,
}

fn linux_group(pid: u32) -> Option<LinuxGroup> {
    let fields = read_proc_stat_fields(pid)?;
    let parse = |idx: usize| -> Option<i64> { fields.get(idx)?.parse::<i64>().ok() };
    Some(LinuxGroup {
        parent: parse(1)?,
        group: parse(2)?,
        session: parse(3)?,
        terminal: parse(4)?,
        foreground: parse(5)?,
        birth: parse(19)?,
    })
}

/// Returns a closure verifying that `pid` still owns the foreground process group and terminal.
#[cfg(unix)]
pub fn copilot_terminal_owner(
    pid: u32,
    group_id: Option<i64>,
    tty: Option<PathBuf>,
) -> impl Fn() -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let before = linux_group(pid);
    move || {
        let (Some(before), Some(group_id)) = (before, group_id) else {
            return false;
        };
        if group_id == 0
            || before.group != group_id
            || before.foreground != group_id
            || before.terminal <= 0
        {
            return false;
        }
        let Some(now) = linux_group(pid) else {
            return false;
        };
        if now.birth != before.birth
            || now.group != group_id
            || now.foreground != group_id
            || now.terminal != before.terminal
        {
            return false;
        }
        let stdin = PathBuf::from(format!("/proc/{pid}/fd/0"));
        let Ok(device) = fs::metadata(&stdin) else {
            return false;
        };
        if !device.file_type().is_char_device() || device.rdev() as i64 != before.terminal {
            return false;
        }
        if let Some(ref tty_path) = tty {
            let (Ok(stdin_real), Ok(tty_real)) =
                (fs::canonicalize(&stdin), fs::canonicalize(tty_path))
            else {
                return false;
            };
            stdin_real == tty_real
        } else {
            true
        }
    }
}

fn only_option(argv: &[String], name: &str, expected: &str) -> bool {
    let values = flag_values(argv, name);
    values.len() == 1 && values[0] == expected
}

/// Verifies a parent-to-child Copilot session handoff on Linux.
#[cfg(unix)]
pub fn copilot_handoff_session<F>(
    parent: &HandoffProcess,
    child: &HandoffProcess,
    report: &str,
    group_id: Option<i64>,
    tty: Option<&Path>,
    environment: F,
) -> Option<ProcessSession>
where
    F: Fn(u32) -> Option<Vec<String>>,
{
    if !cfg!(target_os = "linux") || !session_id_re()?.is_match(report) {
        return None;
    }
    let group_id = group_id.filter(|&g| g != 0)?;
    if parent.pid == child.pid
        || !only_option(&parent.argv, "--resume", report)
        || !only_option(&child.argv, "--session-id", report)
    {
        return None;
    }
    let before_parent = linux_group(parent.pid)?;
    let before_child = linux_group(child.pid)?;
    if before_child.parent != i64::from(parent.pid)
        || before_parent.birth > before_child.birth
        || before_parent.terminal <= 0
        || before_parent.terminal != before_child.terminal
        || before_parent.session != before_child.session
        || before_parent.group != before_child.group
        || before_parent.group != group_id
        || before_parent.foreground != group_id
        || before_child.foreground != group_id
    {
        return None;
    }
    if let Some(tty_path) = tty {
        let terminal = fs::canonicalize(tty_path).ok()?;
        let parent_stdin = fs::canonicalize(format!("/proc/{}/fd/0", parent.pid)).ok()?;
        let child_stdin = fs::canonicalize(format!("/proc/{}/fd/0", child.pid)).ok()?;
        if parent_stdin != terminal || child_stdin != terminal {
            return None;
        }
    }

    let parent_env = environment(parent.pid);
    let child_env = environment(child.pid);
    let ended = copilot_process_session(
        parent_env.as_deref(),
        &parent.argv,
        parent.pid,
        ProcessSessionMode::Unregistered,
    )?;
    let held = copilot_process_session(
        child_env.as_deref(),
        &child.argv,
        child.pid,
        ProcessSessionMode::Current,
    )?;

    let child_log_ok = global_store().lock().ok().is_some_and(|guard| {
        guard.processes.get(&child.pid).is_some_and(|owner| {
            owner.observed
                && owner.checkpoint.as_ref().is_some_and(|cp| {
                    matches!(cp.selection, ForegroundState::Legacy) && !cp.pending_switch
                })
        })
    });

    let ended_gen = ended.generation.as_deref()?;
    if !ended.logged
        || held.logged
        || !child_log_ok
        || ended.session_id != report
        || held.session_id != report
        || ended.path != held.path
    {
        return None;
    }

    let after_parent = linux_group(parent.pid)?;
    let after_child = linux_group(child.pid)?;
    if after_parent.birth != before_parent.birth
        || after_child.birth != before_child.birth
        || after_child.parent != i64::from(parent.pid)
        || after_parent.group != group_id
        || after_child.group != group_id
        || after_parent.terminal != before_parent.terminal
        || after_child.terminal != before_child.terminal
        || after_parent.foreground != group_id
        || after_child.foreground != group_id
    {
        return None;
    }

    Some(ProcessSession {
        session_id: held.session_id,
        path: held.path,
        logged: true,
        generation: Some(format!(
            "handoff:{}:{ended_gen}:{}:{}",
            parent.pid, child.pid, after_child.birth
        )),
    })
}

/// Verifies that `held` authorizes reading the transcript file for `session` (or `None` when logged).
#[cfg(unix)]
#[must_use]
pub fn copilot_transcript_file(
    session: Option<&str>,
    held: Option<&ProcessSession>,
) -> Option<PathBuf> {
    let held = held?;
    match session {
        None => {
            if !held.logged {
                return None;
            }
        }
        Some(sid) => {
            if !session_id_re()?.is_match(sid) || held.session_id != sid {
                return None;
            }
        }
    }
    let _file = open_copilot_file(&held.path).ok()?;
    Some(held.path.clone())
}

/// A process-held session with no transcript yet, never permission to read unreported history.
#[must_use]
pub fn copilot_unwritten_session(
    held: Option<&ProcessSession>,
    argv: &[String],
) -> Option<UnwrittenSession> {
    let held = held?;
    if !held.logged && copilot_explicit_resume(argv) {
        return None;
    }
    match fs::symlink_metadata(&held.path) {
        Ok(_) => None,
        Err(err) if err.kind() == ErrorKind::NotFound => Some(UnwrittenSession {
            session_id: held.session_id.clone(),
            path: held.path.clone(),
        }),
        Err(_) => None,
    }
}

/// Returns `true` if `argv` contains an explicit resume flag (`--continue`, `-r`, `--resume`, `--resume=...`).
#[must_use]
pub fn copilot_explicit_resume(argv: &[String]) -> bool {
    argv.iter().any(|word| {
        word == "--continue" || word == "-r" || word == "--resume" || word.starts_with("--resume=")
    })
}
