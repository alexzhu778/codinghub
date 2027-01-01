//! Port of `ovis/server/grok-store.ts`.
//!
//! Resolves Grok session transcripts strictly by proof (exact session ID in
//! `updates.jsonl`, held `events.jsonl` descriptors via `/proc` or `lsof`, and
//! `active_sessions.json` with `(pid, pid_start)` matching). Reuses
//! [`ovis_herdr_client::PaneProcessInfo`] and
//! [`ovis_conversation_and_ledgers::datetime::parse_iso_date_ms`].

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use ovis_conversation_and_ledgers::datetime::parse_iso_date_ms;
use ovis_herdr_client::PaneProcessInfo;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StoreError;
use crate::proc_fs::{linux_stat_number, path_inside};

/// Maximum number of CWD session groups inspected under `<GROK_HOME>/sessions`.
pub const MAX_GROUPS: usize = 4096;
/// Maximum number of file descriptors or `lsof` records inspected.
pub const MAX_LISTED_FILES: usize = 4096;
/// Maximum size in bytes of `lsof` output.
pub const MAX_LISTING_BYTES: usize = 1024 * 1024;
/// Maximum size in bytes of `<GROK_HOME>/active_sessions.json`.
pub const MAX_ACTIVE_SESSIONS_BYTES: usize = 1024 * 1024;

/// Linux appends this to `/proc/<pid>/exe` after the inode is unlinked.
const DELETED_SUFFIX: &str = " (deleted)";
/// Packaging suffixes stripped from executable names (`grok-1.0.52` keeps its dots).
const EXECUTABLE_SUFFIXES: [&str; 4] = [".cjs", ".mjs", ".exe", ".js"];

/// `/proc/<pid>/stat` fields counted from the one after `(comm)`: 5 (pgrp) and 22 (starttime).
const PGRP_FIELD: usize = 2;
const START_FIELD: usize = 19;

fn session_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("valid static SESSION regex")
    })
}

fn launcher_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)(^|[\\/])(?:bun|node)(?:\.exe)?$").expect("valid static LAUNCHER regex")
    })
}

/// Validates a Grok session identifier against `^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$`.
#[must_use]
pub fn is_valid_grok_session_id(session: &str) -> bool {
    session_re().is_match(session)
}

/// True when `exe_path`'s file name is Grok: `grok`, or `grok-` plus anything
/// else (`grok-1.0.52-linux-x86_64`, `grok.exe`).
#[must_use]
pub fn is_grok_executable(exe_path: &str) -> bool {
    let slash = exe_path.rfind(['/', '\\']);
    let mut name = match slash {
        Some(idx) => &exe_path[idx + 1..],
        None => exe_path,
    };
    if let Some(stripped) = name.strip_suffix(DELETED_SUFFIX) {
        name = stripped;
    }
    let mut lower = name.to_ascii_lowercase();
    loop {
        let Some(suffix) = EXECUTABLE_SUFFIXES
            .iter()
            .copied()
            .find(|candidate| lower.ends_with(candidate))
        else {
            break;
        };
        let new_len = lower.len().saturating_sub(suffix.len());
        lower.truncate(new_len);
    }
    lower == "grok" || lower.starts_with("grok-")
}

fn is_grok_launcher(argv: &[String]) -> bool {
    let arg0 = argv.first().map_or("", String::as_str);
    let arg1 = argv.get(1).map_or("", String::as_str);
    launcher_re().is_match(arg0) && is_grok_executable(arg1)
}

/// Returns PIDs of foreground processes in `info` that are direct Grok
/// executables or `bun`/`node` launchers running Grok.
#[must_use]
pub fn grok_pane_processes(info: &PaneProcessInfo) -> Vec<u64> {
    info.foreground_processes
        .iter()
        .filter(|p| {
            let argv = p.argv.as_deref().unwrap_or(&[]);
            let arg0 = argv.first().map_or("", String::as_str);
            is_grok_executable(arg0) || is_grok_launcher(argv)
        })
        .map(|p| p.pid)
        .collect()
}

/// Resolved Grok session store and its CWD group directory names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokSessionGroups {
    pub store: PathBuf,
    pub groups: Vec<String>,
}

/// Lists the resolved `<home>/sessions` directory and its subdirectory group names.
///
/// # Errors
/// Returns [`StoreError::InvalidArgument`] if `home` is not absolute,
/// [`StoreError::Io`] if `<home>/sessions` cannot be read, or
/// [`StoreError::InvalidFormat`] if more than [`MAX_GROUPS`] entries exist.
pub fn grok_session_groups(home: &Path) -> Result<GrokSessionGroups, StoreError> {
    if !home.is_absolute() {
        return Err(StoreError::InvalidArgument(format!(
            "grok home must be absolute: {}",
            home.display()
        )));
    }
    let sessions_dir = home.join("sessions");
    let store = fs::canonicalize(&sessions_dir).map_err(|e| StoreError::io(&sessions_dir, e))?;
    let entries = fs::read_dir(&store).map_err(|e| StoreError::io(&store, e))?;
    let mut groups = Vec::new();
    let mut count = 0usize;
    for entry in entries {
        let entry = entry.map_err(|e| StoreError::io(&store, e))?;
        count += 1;
        if count > MAX_GROUPS {
            return Err(StoreError::InvalidFormat(format!(
                "grok session store exceeds {MAX_GROUPS} entries"
            )));
        }
        let ft = entry
            .file_type()
            .map_err(|e| StoreError::io(entry.path(), e))?;
        if ft.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            groups.push(name.to_owned());
        }
    }
    Ok(GrokSessionGroups { store, groups })
}

/// Searches `<home>/sessions/<group>/<session>/updates.jsonl` by exact session ID.
/// Duplicate custom IDs across groups fail closed with [`StoreError::AmbiguousSession`].
///
/// # Errors
/// Returns [`StoreError::InvalidArgument`] for an invalid `session` ID or
/// non-absolute `home`, [`StoreError::AmbiguousSession`] when multiple groups
/// contain the same session ID, or [`StoreError::Io`]/[`StoreError::InvalidFormat`]
/// from [`grok_session_groups`].
pub fn grok_transcript_path(home: &Path, session: &str) -> Result<Option<PathBuf>, StoreError> {
    if !is_valid_grok_session_id(session) {
        return Err(StoreError::InvalidArgument(format!(
            "invalid grok session id: {session}"
        )));
    }
    let listed = grok_session_groups(home)?;
    let mut found: Option<PathBuf> = None;
    for group in &listed.groups {
        let candidate = listed.store.join(group).join(session).join("updates.jsonl");
        let Ok(resolved) = fs::canonicalize(&candidate) else {
            continue;
        };
        if resolved != candidate || !path_inside(&listed.store, &resolved) {
            continue;
        }
        let Ok(meta) = fs::metadata(&resolved) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if found.is_some() {
            return Err(StoreError::AmbiguousSession(format!(
                "duplicate grok session id '{session}' across multiple groups"
            )));
        }
        found = Some(resolved);
    }
    Ok(found)
}

/// Resolves `GROK_HOME` (or `<HOME>/.grok` / `<USERPROFILE>/.grok`) from a
/// NUL-delimited process environment string (`/proc/<pid>/environ`).
///
/// Returns `None` if no absolute home path is present.
#[must_use]
pub fn grok_home_from_environment(environment: &str) -> Option<PathBuf> {
    let mut explicit: Option<&str> = None;
    let mut home_env: Option<&str> = None;
    let mut userprofile_env: Option<&str> = None;
    for field in environment.split('\0') {
        if explicit.is_none()
            && let Some(val) = field.strip_prefix("GROK_HOME=")
            && !val.is_empty()
        {
            explicit = Some(val);
        }
        if home_env.is_none()
            && let Some(val) = field.strip_prefix("HOME=")
            && !val.is_empty()
        {
            home_env = Some(val);
        }
        if userprofile_env.is_none()
            && let Some(val) = field.strip_prefix("USERPROFILE=")
            && !val.is_empty()
        {
            userprofile_env = Some(val);
        }
    }
    let candidate = if let Some(exp) = explicit {
        PathBuf::from(exp)
    } else if let Some(user_home) = home_env.or(userprofile_env) {
        Path::new(user_home).join(".grok")
    } else {
        return None;
    };
    if candidate.is_absolute() {
        Some(candidate)
    } else {
        None
    }
}

enum HeldDirCheck {
    Ignore,
    Invalid,
    SessionDir(PathBuf),
}

fn held_session_dir(store: &Path, target: &Path, others: &mut HashSet<PathBuf>) -> HeldDirCheck {
    if !path_inside(store, target) {
        return HeldDirCheck::Ignore;
    }
    let Ok(rel) = target.strip_prefix(store) else {
        return HeldDirCheck::Ignore;
    };
    let parts: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    let base = target.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !base.starts_with("events.jsonl") {
        if parts.len() >= 3 {
            others.insert(store.join(parts[0]).join(parts[1]));
        }
        return HeldDirCheck::Ignore;
    }
    if parts.len() != 3 || !is_valid_grok_session_id(parts[1]) || base != "events.jsonl" {
        return HeldDirCheck::Invalid;
    }
    let Ok(resolved) = fs::canonicalize(target) else {
        return HeldDirCheck::Invalid;
    };
    if resolved != target {
        return HeldDirCheck::Invalid;
    }
    match target.parent() {
        Some(parent) => HeldDirCheck::SessionDir(parent.to_path_buf()),
        None => HeldDirCheck::Invalid,
    }
}

fn metadata_mtime_ms(meta: &fs::Metadata) -> f64 {
    #[cfg(unix)]
    {
        (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
    }
}

/// Inspects open descriptors under `/proc/<pid>/fd` for held `events.jsonl`
/// session directories and their write times (milliseconds since epoch).
///
/// # Errors
/// Returns [`StoreError`] if the store or `/proc/<pid>/fd` is unreadable,
/// exceeds [`MAX_LISTED_FILES`], or contains evidence of a renamed/deleted/replaced
/// `events.jsonl` file.
pub fn grok_held_sessions(pid: u64, home: &Path) -> Result<HashMap<PathBuf, f64>, StoreError> {
    grok_held_sessions_with_proc(pid, home, Path::new("/proc"))
}

/// Same as [`grok_held_sessions`] with an injectable `proc_root` for offline testing.
///
/// # Errors
/// Returns [`StoreError`] on invalid arguments, I/O errors, or fail-closed
/// integrity violations.
pub fn grok_held_sessions_with_proc(
    pid: u64,
    home: &Path,
    proc_root: &Path,
) -> Result<HashMap<PathBuf, f64>, StoreError> {
    if pid == 0 {
        return Err(StoreError::InvalidArgument(
            "pid must be positive".to_owned(),
        ));
    }
    let sessions_dir = home.join("sessions");
    let store = fs::canonicalize(&sessions_dir).map_err(|e| StoreError::io(&sessions_dir, e))?;
    let fd_dir = proc_root.join(pid.to_string()).join("fd");
    let entries = fs::read_dir(&fd_dir).map_err(|e| StoreError::io(&fd_dir, e))?;

    let mut sessions = HashMap::new();
    let mut others = HashSet::new();
    let mut count = 0usize;

    for entry in entries {
        let entry = entry.map_err(|e| StoreError::io(&fd_dir, e))?;
        count += 1;
        if count > MAX_LISTED_FILES {
            return Err(StoreError::InvalidFormat(format!(
                "descriptor table exceeds {MAX_LISTED_FILES} entries"
            )));
        }
        let descriptor = entry.path();
        let Ok(target) = fs::read_link(&descriptor) else {
            continue;
        };
        match held_session_dir(&store, &target, &mut others) {
            HeldDirCheck::Ignore => continue,
            HeldDirCheck::Invalid => {
                return Err(StoreError::InvalidFormat(format!(
                    "invalid held events.jsonl path: {}",
                    target.display()
                )));
            }
            HeldDirCheck::SessionDir(dir) => {
                let held = fs::metadata(&descriptor).map_err(|e| StoreError::io(&descriptor, e))?;
                let named = fs::metadata(&target).map_err(|e| StoreError::io(&target, e))?;
                if !held.is_file() || !named.is_file() {
                    return Err(StoreError::InvalidFormat(
                        "held session events.jsonl is not a regular file".to_owned(),
                    ));
                }
                #[cfg(unix)]
                if held.dev() != named.dev() || held.ino() != named.ino() {
                    return Err(StoreError::InvalidFormat(
                        "held descriptor dev/ino mismatch".to_owned(),
                    ));
                }
                sessions.insert(dir, metadata_mtime_ms(&held));
            }
        }
    }

    for folder in others {
        if sessions.contains_key(&folder) {
            continue;
        }
        let events = folder.join("events.jsonl");
        let is_file = fs::metadata(&events).is_ok_and(|m| m.is_file());
        if !is_file {
            return Err(StoreError::InvalidFormat(format!(
                "other held file in session directory missing events.jsonl: {}",
                folder.display()
            )));
        }
    }

    Ok(sessions)
}

/// One numeric `lsof` descriptor. `dev` and `ino` are `None` when `lsof` did not report them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokLsofFile {
    pub path: String,
    pub dev: Option<u64>,
    pub ino: Option<u64>,
}

/// Parsed executable and numeric open descriptors from `lsof -FfDin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokLsofEvidence {
    pub executable: Option<String>,
    pub files: Vec<GrokLsofFile>,
}

fn parse_lsof_number(field: &str) -> Option<u64> {
    if field.is_empty() {
        return None;
    }
    let val = if let Some(hex) = field
        .strip_prefix("0x")
        .or_else(|| field.strip_prefix("0X"))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()?
    } else {
        if !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        field.parse::<u64>().ok()?
    };
    if val <= 9_007_199_254_740_991 {
        Some(val)
    } else {
        None
    }
}

/// Parses open files and the executable from `lsof -FfDin` output.
///
/// # Errors
/// Returns [`StoreError::InvalidFormat`] if the listing is not newline-terminated,
/// exceeds [`MAX_LISTED_FILES`], has duplicate/orphaned `n` fields, or has any
/// unnamed/empty descriptor record.
pub fn grok_lsof_evidence(text: &str) -> Result<GrokLsofEvidence, StoreError> {
    if !text.ends_with('\n') {
        return Err(StoreError::InvalidFormat(
            "lsof output must end with a newline".to_owned(),
        ));
    }
    struct Record {
        fd: String,
        dev: Option<u64>,
        ino: Option<u64>,
        name: Option<String>,
    }
    let mut records: Vec<Record> = Vec::new();
    for line in text.split('\n') {
        if let Some(fd) = line.strip_prefix('f') {
            records.push(Record {
                fd: fd.to_owned(),
                dev: None,
                ino: None,
                name: None,
            });
            if records.len() > MAX_LISTED_FILES {
                return Err(StoreError::InvalidFormat(format!(
                    "lsof listing exceeds {MAX_LISTED_FILES} records"
                )));
            }
        } else if let Some(name) = line.strip_prefix('n') {
            let Some(last) = records.last_mut() else {
                return Err(StoreError::InvalidFormat(
                    "lsof name field before fd field".to_owned(),
                ));
            };
            if last.name.is_some() {
                return Err(StoreError::InvalidFormat(
                    "duplicate lsof name field for descriptor".to_owned(),
                ));
            }
            last.name = Some(name.to_owned());
        } else if let Some(dev_raw) = line.strip_prefix('D') {
            if let Some(last) = records.last_mut() {
                last.dev = parse_lsof_number(dev_raw);
            }
        } else if let Some(ino_raw) = line.strip_prefix('i')
            && let Some(last) = records.last_mut()
        {
            last.ino = parse_lsof_number(ino_raw);
        }
    }

    if records
        .iter()
        .any(|r| r.name.as_deref().is_none_or(str::is_empty))
    {
        return Err(StoreError::InvalidFormat(
            "lsof listing contains a record with missing or empty name".to_owned(),
        ));
    }

    let executable = records
        .iter()
        .find(|r| r.fd == "txt")
        .and_then(|r| r.name.clone());
    let files = records
        .into_iter()
        .filter(|r| r.fd.as_bytes().first().is_some_and(u8::is_ascii_digit))
        .filter_map(|r| {
            r.name.map(|path| GrokLsofFile {
                path,
                dev: r.dev,
                ino: r.ino,
            })
        })
        .collect();

    Ok(GrokLsofEvidence { executable, files })
}

/// Applies the same held-file rules as [`grok_held_sessions`] using `lsof`'s
/// device and inode in place of `/proc/<pid>/fd` stat.
///
/// # Errors
/// Returns [`StoreError`] if the store cannot be resolved, any held events file
/// lacks `dev`/`ino` or mismatches `stat(path)`, or another held file's session
/// directory lacks `events.jsonl`.
pub fn grok_held_sessions_from_lsof(
    files: &[GrokLsofFile],
    home: &Path,
) -> Result<HashMap<PathBuf, f64>, StoreError> {
    let sessions_dir = home.join("sessions");
    let store = fs::canonicalize(&sessions_dir).map_err(|e| StoreError::io(&sessions_dir, e))?;
    let mut sessions = HashMap::new();
    let mut others = HashSet::new();

    for file in files {
        let target = Path::new(&file.path);
        match held_session_dir(&store, target, &mut others) {
            HeldDirCheck::Ignore => continue,
            HeldDirCheck::Invalid => {
                return Err(StoreError::InvalidFormat(format!(
                    "invalid lsof events.jsonl path: {}",
                    file.path
                )));
            }
            HeldDirCheck::SessionDir(dir) => {
                let (Some(dev), Some(ino)) = (file.dev, file.ino) else {
                    return Err(StoreError::InvalidFormat(format!(
                        "missing dev/ino for held lsof file: {}",
                        file.path
                    )));
                };
                let named = fs::metadata(target).map_err(|e| StoreError::io(target, e))?;
                if !named.is_file() {
                    return Err(StoreError::InvalidFormat(
                        "lsof held events.jsonl is not a regular file".to_owned(),
                    ));
                }
                #[cfg(unix)]
                if named.dev() != dev || named.ino() != ino {
                    return Err(StoreError::InvalidFormat(
                        "lsof dev/ino does not match filesystem stat".to_owned(),
                    ));
                }
                #[cfg(not(unix))]
                let _ = (dev, ino);
                sessions.insert(dir, metadata_mtime_ms(&named));
            }
        }
    }

    for folder in others {
        if sessions.contains_key(&folder) {
            continue;
        }
        let events = folder.join("events.jsonl");
        let is_file = fs::metadata(&events).is_ok_and(|m| m.is_file());
        if !is_file {
            return Err(StoreError::InvalidFormat(format!(
                "other held file in session directory missing events.jsonl: {}",
                folder.display()
            )));
        }
    }

    Ok(sessions)
}

/// Confirms that `session_id` has a unique held directory in `held` with the
/// strictly greatest `mtime`, and that `grok_transcript_path(home, session_id)`
/// resolves inside that exact directory.
///
/// # Errors
/// Returns [`StoreError`] on invalid arguments or store I/O failures.
pub fn reported_session_path(
    home: &Path,
    session_id: &str,
    held: &HashMap<PathBuf, f64>,
) -> Result<Option<PathBuf>, StoreError> {
    let reported: Vec<&PathBuf> = held
        .keys()
        .filter(|dir| dir.file_name().and_then(|s| s.to_str()) == Some(session_id))
        .collect();
    if reported.len() != 1 {
        return Ok(None);
    }
    let session_dir = reported[0];
    let Some(&written) = held.get(session_dir) else {
        return Ok(None);
    };
    for (dir, &mtime) in held {
        if dir != session_dir && mtime >= written {
            return Ok(None);
        }
    }
    let Some(path) = grok_transcript_path(home, session_id)? else {
        return Ok(None);
    };
    if path.parent() == Some(session_dir.as_path()) {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn linux_grok_executable(proc_root: &Path, pid: u64) -> bool {
    let exe_link = proc_root.join(pid.to_string()).join("exe");
    fs::read_link(exe_link)
        .ok()
        .and_then(|p| p.to_str().map(is_grok_executable))
        .unwrap_or(false)
}

fn linux_thread_children(proc_root: &Path, pid: u64) -> Option<Vec<u64>> {
    let task_dir = proc_root.join(pid.to_string()).join("task");
    let entries: Vec<_> = fs::read_dir(&task_dir)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if entries.len() > MAX_LISTED_FILES {
        return None;
    }
    let mut children = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let list = fs::read_to_string(entry.path().join("children")).ok()?;
        for word in list.split(|c: char| js_blank::is_js_whitespace(c)) {
            if word.is_empty() {
                continue;
            }
            if let Ok(child) = word.parse::<u64>()
                && child > 0
                && child <= 9_007_199_254_740_991
                && seen.insert(child)
            {
                children.push(child);
            }
        }
    }
    Some(children)
}

fn linux_children(proc_root: &Path, pid: u64) -> Option<Vec<u64>> {
    linux_thread_children(proc_root, pid).or_else(|| linux_thread_children(proc_root, pid))
}

/// Identifies the single Grok owner PID for a pane on `platform` (`"linux"` or
/// `"darwin"`), using `/proc` on Linux.
#[must_use]
pub fn grok_owner_pid(info: &PaneProcessInfo, platform: &str) -> Option<u64> {
    grok_owner_pid_with_proc(info, platform, Path::new("/proc"))
}

/// Same as [`grok_owner_pid`] with an injectable `proc_root` for offline testing.
#[must_use]
pub fn grok_owner_pid_with_proc(
    info: &PaneProcessInfo,
    platform: &str,
    proc_root: &Path,
) -> Option<u64> {
    let mut direct = Vec::new();
    let mut launchers = Vec::new();
    for p in &info.foreground_processes {
        let argv = p.argv.as_deref().unwrap_or(&[]);
        let arg0 = argv.first().map_or("", String::as_str);
        if is_grok_executable(arg0) {
            direct.push(p.pid);
        } else if is_grok_launcher(argv) {
            launchers.push(p.pid);
        }
    }
    if !direct.is_empty() {
        if direct.len() != 1 {
            return None;
        }
        let pid = direct[0];
        if pid == 0 || pid > 9_007_199_254_740_991 {
            return None;
        }
        return match platform {
            "linux" => linux_grok_executable(proc_root, pid).then_some(pid),
            "darwin" => Some(pid),
            _ => None,
        };
    }
    if launchers.len() != 1 {
        return None;
    }
    let launcher = launchers[0];
    if launcher == 0 || launcher > 9_007_199_254_740_991 {
        return None;
    }
    if platform == "darwin" {
        return Some(launcher);
    }
    if platform != "linux" {
        return None;
    }
    let children = linux_children(proc_root, launcher)?;
    let group = linux_stat_number(proc_root, launcher, PGRP_FIELD)?;
    let grok_children: Vec<u64> = children
        .into_iter()
        .filter(|&child| {
            linux_grok_executable(proc_root, child)
                && linux_stat_number(proc_root, child, PGRP_FIELD) == Some(group)
        })
        .collect();
    if grok_children.len() == 1 {
        Some(grok_children[0])
    } else {
        None
    }
}

/// Reads a regular file up to `max` bytes through one open descriptor.
fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>, StoreError> {
    let mut file = File::open(path).map_err(|e| StoreError::io(path, e))?;
    let meta = file.metadata().map_err(|e| StoreError::io(path, e))?;
    if !meta.is_file() {
        return Err(StoreError::InvalidFormat(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    file.by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| StoreError::io(path, e))?;
    if buf.len() > max {
        return Err(StoreError::InvalidFormat(format!(
            "file {} exceeds maximum size of {max} bytes",
            path.display()
        )));
    }
    Ok(buf)
}

fn json_safe_nonneg_int(val: Option<&Value>) -> Option<u64> {
    let n = val?.as_u64()?;
    if n <= 9_007_199_254_740_991 {
        Some(n)
    } else {
        None
    }
}

/// Reads `<home>/active_sessions.json` bounded to [`MAX_ACTIVE_SESSIONS_BYTES`],
/// validates every entry, and returns the session ID with the strictly latest
/// `opened_at` matching `(pid, pid_start)`.
///
/// # Errors
/// Returns [`StoreError::InvalidArgument`] for invalid `home`/`pid`/`pid_start`,
/// [`StoreError::Io`] if `active_sessions.json` cannot be read,
/// [`StoreError::InvalidFormat`] if JSON or any entry is malformed, or
/// [`StoreError::AmbiguousSession`] if two matching entries tie on `opened_at`.
pub fn grok_active_session(
    home: &Path,
    pid: u64,
    pid_start: u64,
) -> Result<Option<String>, StoreError> {
    if !home.is_absolute()
        || pid == 0
        || pid > 9_007_199_254_740_991
        || pid_start > 9_007_199_254_740_991
    {
        return Err(StoreError::InvalidArgument(
            "invalid home, pid, or pid_start for grok_active_session".to_owned(),
        ));
    }
    let registry_path = home.join("active_sessions.json");
    let raw = read_bounded(&registry_path, MAX_ACTIVE_SESSIONS_BYTES)?;
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::InvalidFormat(format!("invalid active_sessions.json: {e}")))?;
    let Some(items) = parsed.as_array() else {
        return Err(StoreError::InvalidFormat(
            "active_sessions.json must be a JSON array".to_owned(),
        ));
    };

    let mut latest: Option<(String, i64)> = None;
    let mut tied = false;

    for item in items {
        let Some(record) = item.as_object() else {
            return Err(StoreError::InvalidFormat(
                "active_sessions.json entry must be an object".to_owned(),
            ));
        };
        let Some(id) = record.get("session_id").and_then(Value::as_str) else {
            return Err(StoreError::InvalidFormat(
                "active_sessions.json entry missing string session_id".to_owned(),
            ));
        };
        if !is_valid_grok_session_id(id) {
            return Err(StoreError::InvalidFormat(format!(
                "invalid session_id '{id}' in active_sessions.json"
            )));
        }
        let Some(entry_pid) = json_safe_nonneg_int(record.get("pid")).filter(|&p| p > 0) else {
            return Err(StoreError::InvalidFormat(
                "invalid pid in active_sessions.json".to_owned(),
            ));
        };
        let Some(entry_start) = json_safe_nonneg_int(record.get("pid_start")) else {
            return Err(StoreError::InvalidFormat(
                "invalid pid_start in active_sessions.json".to_owned(),
            ));
        };
        let Some(opened_str) = record.get("opened_at").and_then(Value::as_str) else {
            return Err(StoreError::InvalidFormat(
                "invalid opened_at in active_sessions.json".to_owned(),
            ));
        };
        let Some(at) = parse_iso_date_ms(opened_str) else {
            return Err(StoreError::InvalidFormat(format!(
                "unparseable opened_at '{opened_str}' in active_sessions.json"
            )));
        };
        if let Some(cwd_val) = record.get("cwd")
            && !cwd_val.is_string()
        {
            return Err(StoreError::InvalidFormat(
                "non-string cwd in active_sessions.json".to_owned(),
            ));
        }

        if entry_pid != pid || entry_start != pid_start {
            continue;
        }
        match &latest {
            None => {
                latest = Some((id.to_owned(), at));
                tied = false;
            }
            Some((_, prev_at)) if at > *prev_at => {
                latest = Some((id.to_owned(), at));
                tied = false;
            }
            Some((_, prev_at)) if at == *prev_at => {
                tied = true;
            }
            Some(_) => {}
        }
    }

    if tied {
        return Err(StoreError::AmbiguousSession(
            "multiple active_sessions.json entries share the latest opened_at".to_owned(),
        ));
    }
    Ok(latest.map(|(id, _)| id))
}

/// Reported Grok agent session metadata from a Herdr pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrAgentSession {
    pub agent: String,
    pub kind: String,
    pub source: String,
    pub value: String,
}

/// Minimal Herdr pane view required by Grok session resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrokPaneRef {
    pub pane_id: String,
    pub agent: Option<String>,
    pub agent_session: Option<HerdrAgentSession>,
}

/// Resolved Grok transcript file and owner PID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedGrokSession {
    pub path: PathBuf,
    pub pid: u64,
}

/// Injectable platform and Herdr provider for [`resolve_grok_session_with`].
pub trait GrokSystem {
    /// Query current pane process info from Herdr.
    fn pane_process_info(&self, pane_id: &str) -> Option<PaneProcessInfo>;
    /// Path to `/proc` root on Linux.
    fn proc_root(&self) -> &Path {
        Path::new("/proc")
    }
    /// Darwin `lsof -FfDin` output, if available.
    fn darwin_lsof_listing(&self, _pid: u64) -> Option<String> {
        None
    }
    /// Darwin process environment (NUL-delimited), if available.
    fn darwin_environment(&self, _pid: u64) -> Option<String> {
        None
    }
    /// Darwin process start time in microseconds, if available.
    fn darwin_start_time(&self, _pid: u64) -> Option<u64> {
        None
    }
}

fn herdr_reported_grok_session(pane: &GrokPaneRef) -> (bool, Option<&str>) {
    let Some(session) = pane.agent_session.as_ref() else {
        return (false, None);
    };
    if session.agent != "grok" || session.kind != "id" || session.source != "herdr:grok" {
        return (false, None);
    }
    if is_valid_grok_session_id(&session.value) {
        (true, Some(session.value.as_str()))
    } else {
        (true, None)
    }
}

/// Resolves a Grok pane's transcript path and owner PID using an injectable [`GrokSystem`].
///
/// # Errors
/// Returns [`StoreError::UnsupportedEngine`] if `pane.agent` is not `"grok"`.
pub fn resolve_grok_session_with<S: GrokSystem>(
    pane: &GrokPaneRef,
    configured_home: Option<&Path>,
    platform: &str,
    sys: &S,
) -> Result<Option<ResolvedGrokSession>, StoreError> {
    if pane.agent.as_deref() != Some("grok") {
        return Err(StoreError::UnsupportedEngine(
            pane.agent.clone().unwrap_or_else(|| "none".to_owned()),
        ));
    }
    if platform != "linux" && platform != "darwin" {
        return Ok(None);
    }
    let (reported_present, reported_id) = herdr_reported_grok_session(pane);
    if reported_present {
        if reported_id.is_none() {
            return Ok(None);
        }
    } else if platform != "linux" {
        return Ok(None);
    }

    let Some(info) = sys.pane_process_info(&pane.pane_id) else {
        return Ok(None);
    };
    let Some(owner_pid) = grok_owner_pid_with_proc(&info, platform, sys.proc_root()) else {
        return Ok(None);
    };

    if platform == "darwin" {
        let Some(started) = sys.darwin_start_time(owner_pid) else {
            return Ok(None);
        };
        let Some(session_id) = reported_id else {
            return Ok(None);
        };
        let Some(listed) = sys.darwin_lsof_listing(owner_pid) else {
            return Ok(None);
        };
        let Ok(evidence) = grok_lsof_evidence(&listed) else {
            return Ok(None);
        };
        if !is_grok_executable(evidence.executable.as_deref().unwrap_or("")) {
            return Ok(None);
        }
        let home = match configured_home {
            Some(h) => h.to_path_buf(),
            None => {
                let Some(env) = sys.darwin_environment(owner_pid) else {
                    return Ok(None);
                };
                let Some(h) = grok_home_from_environment(&env) else {
                    return Ok(None);
                };
                h
            }
        };
        let Ok(held) = grok_held_sessions_from_lsof(&evidence.files, &home) else {
            return Ok(None);
        };
        let Ok(Some(path)) = reported_session_path(&home, session_id, &held) else {
            return Ok(None);
        };
        if sys.darwin_start_time(owner_pid) != Some(started) {
            return Ok(None);
        }
        let current = sys
            .pane_process_info(&pane.pane_id)
            .and_then(|i| grok_owner_pid_with_proc(&i, "darwin", sys.proc_root()));
        return if current == Some(owner_pid) && sys.darwin_start_time(owner_pid) == Some(started) {
            Ok(Some(ResolvedGrokSession {
                path,
                pid: owner_pid,
            }))
        } else {
            Ok(None)
        };
    }

    // Linux path
    let proc_root = sys.proc_root();
    let Some(started) = linux_stat_number(proc_root, owner_pid, START_FIELD) else {
        return Ok(None);
    };
    let pid_start = if reported_present {
        None
    } else {
        Some(started)
    };
    let home = match configured_home {
        Some(h) => h.to_path_buf(),
        None => {
            let env_path = proc_root.join(owner_pid.to_string()).join("environ");
            let Ok(env) = fs::read_to_string(env_path) else {
                return Ok(None);
            };
            let Some(h) = grok_home_from_environment(&env) else {
                return Ok(None);
            };
            h
        }
    };
    let session_id = if let Some(id) = reported_id {
        id.to_owned()
    } else {
        let Some(ps) = pid_start else {
            return Ok(None);
        };
        match grok_active_session(&home, owner_pid, ps) {
            Ok(Some(id)) => id,
            _ => return Ok(None),
        }
    };
    let Ok(held) = grok_held_sessions_with_proc(owner_pid, &home, proc_root) else {
        return Ok(None);
    };
    if !reported_present {
        if linux_stat_number(proc_root, owner_pid, START_FIELD) != pid_start {
            return Ok(None);
        }
        let current = sys
            .pane_process_info(&pane.pane_id)
            .and_then(|i| grok_owner_pid_with_proc(&i, platform, proc_root));
        if current != Some(owner_pid) {
            return Ok(None);
        }
        if linux_stat_number(proc_root, owner_pid, START_FIELD) != pid_start {
            return Ok(None);
        }
    }
    let Ok(Some(path)) = reported_session_path(&home, &session_id, &held) else {
        return Ok(None);
    };
    if linux_stat_number(proc_root, owner_pid, START_FIELD) == Some(started) {
        Ok(Some(ResolvedGrokSession {
            path,
            pid: owner_pid,
        }))
    } else {
        Ok(None)
    }
}

/// Returns the single held transcript path for a Grok pane on Linux when no
/// Herdr hook reported an ID.
///
/// # Errors
/// Returns [`StoreError::UnsupportedEngine`] if `pane.agent` is not `"grok"`.
pub fn grok_held_transcript_with<S: GrokSystem>(
    pane: &GrokPaneRef,
    configured_home: Option<&Path>,
    platform: &str,
    sys: &S,
) -> Result<Option<PathBuf>, StoreError> {
    if pane.agent.as_deref() != Some("grok") {
        return Err(StoreError::UnsupportedEngine(
            pane.agent.clone().unwrap_or_else(|| "none".to_owned()),
        ));
    }
    if platform != "linux" {
        return Ok(None);
    }
    let Some(info) = sys.pane_process_info(&pane.pane_id) else {
        return Ok(None);
    };
    let proc_root = sys.proc_root();
    let Some(owner_pid) = grok_owner_pid_with_proc(&info, platform, proc_root) else {
        return Ok(None);
    };
    let home = match configured_home {
        Some(h) => h.to_path_buf(),
        None => {
            let env_path = proc_root.join(owner_pid.to_string()).join("environ");
            let Ok(env) = fs::read_to_string(env_path) else {
                return Ok(None);
            };
            let Some(h) = grok_home_from_environment(&env) else {
                return Ok(None);
            };
            h
        }
    };
    let Ok(held) = grok_held_sessions_with_proc(owner_pid, &home, proc_root) else {
        return Ok(None);
    };
    if held.len() != 1 {
        return Ok(None);
    }
    let Some(dir) = held.keys().next() else {
        return Ok(None);
    };
    let Some(session_id) = dir.file_name().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let Ok(Some(path)) = grok_transcript_path(&home, session_id) else {
        return Ok(None);
    };
    if path.parent() == Some(dir.as_path()) {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}
