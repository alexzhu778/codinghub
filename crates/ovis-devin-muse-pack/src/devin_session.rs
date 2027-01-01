//! Port of `ovis/server/devin-session.ts`.
//!
//! Verifies Devin CLI process identity, Linux `/proc` ACP flock proof, and pane session binding.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use js_blank::{is_js_whitespace, js_trim};
use ovis_conversation_and_ledgers::conversation_shared::ConversationUnavailable;
use ovis_herdr_layout::types::HerdrPane;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::devin::is_safe_integer;
use crate::error::DevinLockError;

fn devin_exe_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[\\/])devin(?:\.exe)?$").ok())
        .as_ref()
}

fn lock_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").ok())
        .as_ref()
}

fn digits_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+$").ok()).as_ref()
}

/// Checks whether `argv[0]` names a Devin CLI executable (`devin` or `devin.exe`).
#[must_use]
pub fn is_devin_process_for_platform(argv: &[String], is_win32: bool) -> bool {
    let executable = argv.first().map(String::as_str).unwrap_or("");
    let Some(re) = devin_exe_re() else {
        return false;
    };
    if is_win32 {
        re.is_match(&executable.to_lowercase())
    } else {
        re.is_match(executable)
    }
}

/// Checks whether `argv[0]` names a Devin CLI executable on the current platform.
#[must_use]
pub fn is_devin_process(argv: &[String]) -> bool {
    is_devin_process_for_platform(argv, cfg!(target_os = "windows"))
}

/// File metadata snapshot required by [`DevinProc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcStat {
    pub dev: u64,
    pub ino: u64,
    pub uid: u32,
    pub is_file: bool,
    pub is_dir: bool,
}

/// Injectable `/proc` and filesystem interface for [`devin_lock_proof`].
pub trait DevinProc {
    fn read(&self, path: &str) -> io::Result<String>;
    fn list(&self, path: &str) -> io::Result<Vec<String>>;
    fn link(&self, path: &str) -> io::Result<String>;
    fn real(&self, path: &str) -> io::Result<String>;
    fn stat(&self, path: &str, follow: bool) -> io::Result<ProcStat>;
    fn uid(&self) -> u32;
}

/// Real OS implementation of [`DevinProc`].
#[derive(Debug, Clone, Copy)]
pub struct LocalDevinProc {
    uid: u32,
}

impl Default for LocalDevinProc {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalDevinProc {
    #[must_use]
    pub fn new() -> Self {
        #[cfg(unix)]
        let uid = {
            // Avoid unsafe by reading `/proc/self/status` or metadata of `/proc/self`.
            use std::os::unix::fs::MetadataExt;
            fs::metadata("/proc/self")
                .map(|m| m.uid())
                .unwrap_or(u32::MAX)
        };
        #[cfg(not(unix))]
        let uid = u32::MAX;
        Self { uid }
    }
}

impl DevinProc for LocalDevinProc {
    fn read(&self, path: &str) -> io::Result<String> {
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)?;
            let mut out = String::new();
            file.read_to_string(&mut out)?;
            Ok(out)
        }
        #[cfg(not(unix))]
        {
            fs::read_to_string(path)
        }
    }

    fn list(&self, path: &str) -> io::Result<Vec<String>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            entries.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(entries)
    }

    fn link(&self, path: &str) -> io::Result<String> {
        Ok(fs::read_link(path)?.to_string_lossy().into_owned())
    }

    fn real(&self, path: &str) -> io::Result<String> {
        Ok(fs::canonicalize(path)?.to_string_lossy().into_owned())
    }

    fn stat(&self, path: &str, follow: bool) -> io::Result<ProcStat> {
        let meta = if follow {
            fs::metadata(path)?
        } else {
            fs::symlink_metadata(path)?
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(ProcStat {
                dev: meta.dev(),
                ino: meta.ino(),
                uid: meta.uid(),
                is_file: meta.is_file(),
                is_dir: meta.is_dir(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(ProcStat {
                dev: 0,
                ino: 0,
                uid: self.uid,
                is_file: meta.is_file(),
                is_dir: meta.is_dir(),
            })
        }
    }

    fn uid(&self) -> u32 {
        self.uid
    }
}

/// Verified Devin ACP session lock proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinLockProof {
    pub session: String,
    pub binding: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessInfo {
    parent: i64,
    start: String,
    argv: Vec<String>,
    exe: String,
}

fn normalize_path(path: &str) -> String {
    let p = Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized.to_string_lossy().into_owned()
}

fn read_process_info(pid: i64, proc: &dyn DevinProc) -> Result<ProcessInfo, DevinLockError> {
    let base = format!("/proc/{pid}");
    let base_stat = proc
        .stat(&base, true)
        .map_err(|_| DevinLockError::unavailable())?;
    if base_stat.uid != proc.uid() {
        return Err(DevinLockError::unavailable());
    }
    let raw = proc
        .read(&format!("{base}/stat"))
        .map_err(|_| DevinLockError::unavailable())?;
    let end = raw.rfind(") ").ok_or_else(DevinLockError::unavailable)?;
    let tail = js_trim(&raw[end + 2..]);
    let fields: Vec<&str> = tail
        .split(is_js_whitespace)
        .filter(|s| !s.is_empty())
        .collect();
    let d_re = digits_re().ok_or_else(DevinLockError::unavailable)?;
    let parent_str = fields.get(1).copied().unwrap_or("");
    let start_str = fields.get(19).copied().unwrap_or("");
    if !d_re.is_match(parent_str) || !d_re.is_match(start_str) {
        return Err(DevinLockError::unavailable());
    }
    let parent = parent_str
        .parse::<i64>()
        .map_err(|_| DevinLockError::unavailable())?;
    let cmdline = proc
        .read(&format!("{base}/cmdline"))
        .map_err(|_| DevinLockError::unavailable())?;
    let argv: Vec<String> = cmdline
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let exe = proc
        .stat(&format!("{base}/exe"), true)
        .map_err(|_| DevinLockError::unavailable())?;
    Ok(ProcessInfo {
        parent,
        start: start_str.to_string(),
        argv,
        exe: format!("{}:{}", exe.dev, exe.ino),
    })
}

/// Verifies which Devin session a running process holds an exclusive flock on.
pub fn devin_lock_proof(
    pid: i64,
    db_path: &str,
    proc: &dyn DevinProc,
) -> Result<DevinLockProof, DevinLockError> {
    if !is_safe_integer(pid) || pid <= 0 {
        return Err(DevinLockError::unavailable());
    }
    let resolved_db = normalize_path(db_path);
    let root = Path::new(&resolved_db)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());
    let locks = Path::new(&root)
        .join("session_locks")
        .to_string_lossy()
        .into_owned();

    for dir in [&root, &locks] {
        let stat = proc
            .stat(dir, false)
            .map_err(|_| DevinLockError::missing())?;
        let real = proc.real(dir).map_err(|_| DevinLockError::unavailable())?;
        if !stat.is_dir || real != *dir {
            return Err(DevinLockError::missing());
        }
        if stat.uid != proc.uid() {
            return Err(DevinLockError::unavailable());
        }
    }

    let db = proc
        .stat(db_path, false)
        .map_err(|_| DevinLockError::missing())?;
    let real_db = proc
        .real(db_path)
        .map_err(|_| DevinLockError::unavailable())?;
    if !db.is_file || real_db != resolved_db {
        return Err(DevinLockError::missing());
    }
    if db.uid != proc.uid() {
        return Err(DevinLockError::unavailable());
    }

    let outer = read_process_info(pid, proc)?;
    if !is_devin_process(&outer.argv) || outer.argv.get(1).map(String::as_str) == Some("acp") {
        return Err(DevinLockError::unavailable());
    }

    let d_re = digits_re().ok_or_else(DevinLockError::unavailable)?;
    let mut children: BTreeSet<i64> = BTreeSet::new();
    let tasks = proc
        .list(&format!("/proc/{pid}/task"))
        .map_err(|_| DevinLockError::unavailable())?;
    for tid in tasks {
        if !d_re.is_match(&tid) {
            return Err(DevinLockError::unavailable());
        }
        let listed = proc
            .read(&format!("/proc/{pid}/task/{tid}/children"))
            .map_err(|_| DevinLockError::missing())?;
        for child_str in js_trim(&listed)
            .split(is_js_whitespace)
            .filter(|s| !s.is_empty())
        {
            if !d_re.is_match(child_str) {
                return Err(DevinLockError::unavailable());
            }
            let child_pid = child_str
                .parse::<i64>()
                .map_err(|_| DevinLockError::unavailable())?;
            children.insert(child_pid);
        }
    }

    let id_re = lock_id_re().ok_or_else(DevinLockError::unavailable)?;
    let locks_prefix = format!("{locks}/");
    let mut proofs: Vec<DevinLockProof> = Vec::new();
    let mut unread = false;

    for child in children {
        let Ok(info) = read_process_info(child, proc) else {
            unread = true;
            continue;
        };
        if info.parent != pid {
            return Err(DevinLockError::unavailable());
        }
        if !is_devin_process(&info.argv) || info.argv.get(1).map(String::as_str) != Some("acp") {
            continue;
        }
        if info.exe != outer.exe {
            return Err(DevinLockError::unavailable());
        }
        let fds = proc
            .list(&format!("/proc/{child}/fd"))
            .map_err(|_| DevinLockError::unavailable())?;
        for fd in fds {
            if !d_re.is_match(&fd) {
                return Err(DevinLockError::unavailable());
            }
            let fd_path = format!("/proc/{child}/fd/{fd}");
            let target = proc
                .link(&fd_path)
                .map_err(|_| DevinLockError::unavailable())?;
            if !target.starts_with(&locks_prefix) {
                continue;
            }
            let name = Path::new(&target)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let Some(session) = name.strip_suffix(".lock") else {
                return Err(DevinLockError::unavailable());
            };
            let expected_target = Path::new(&locks)
                .join(format!("{session}.lock"))
                .to_string_lossy()
                .into_owned();
            if !id_re.is_match(session) || target != expected_target {
                return Err(DevinLockError::unavailable());
            }
            let file = proc
                .stat(&target, false)
                .map_err(|_| DevinLockError::unavailable())?;
            let held = proc
                .stat(&fd_path, true)
                .map_err(|_| DevinLockError::unavailable())?;
            let real_target = proc
                .real(&target)
                .map_err(|_| DevinLockError::unavailable())?;
            if !file.is_file
                || file.uid != proc.uid()
                || file.dev != held.dev
                || file.ino != held.ino
                || real_target != target
            {
                return Err(DevinLockError::unavailable());
            }
            let fdinfo = proc
                .read(&format!("/proc/{child}/fdinfo/{fd}"))
                .map_err(|_| DevinLockError::unavailable())?;
            let lock_lines: Vec<&str> = fdinfo
                .split('\n')
                .filter(|line| line.starts_with("lock:"))
                .collect();
            let lock_pattern = format!(
                r"^lock:\s+\d+: FLOCK\s+ADVISORY\s+WRITE\s+{child}\s+[0-9a-fA-F]+:[0-9a-fA-F]+:{}\s+0\s+EOF\s*$",
                file.ino
            );
            let lock_re = Regex::new(&lock_pattern).map_err(|_| DevinLockError::unavailable())?;
            if lock_lines.len() != 1 || !lock_re.is_match(lock_lines[0]) {
                return Err(DevinLockError::unavailable());
            }
            let binding = serde_json::to_string(&(
                pid,
                &outer.start,
                &outer.exe,
                child,
                &info.start,
                file.dev,
                file.ino,
                &fd,
                db.dev,
                db.ino,
            ))
            .map_err(|_| DevinLockError::unavailable())?;
            proofs.push(DevinLockProof {
                session: session.to_string(),
                binding,
            });
        }
    }

    if proofs.len() > 1 {
        return Err(DevinLockError::unavailable());
    }
    if unread || proofs.is_empty() {
        return Err(DevinLockError::missing());
    }

    let outer_after = read_process_info(pid, proc)?;
    if outer_after.start != outer.start
        || outer_after.exe != outer.exe
        || outer_after.parent != outer.parent
        || outer_after.argv != outer.argv
    {
        return Err(DevinLockError::unavailable());
    }

    proofs
        .into_iter()
        .next()
        .ok_or_else(DevinLockError::missing)
}

/// Resolves the active Devin session ID for a pane from its reported session, argv `--resume`/`-r`,
/// and optional verified `live` flock session.
pub fn devin_session_for_pane(
    pane: &HerdrPane,
    panes: &[HerdrPane],
    argv: &[String],
    live: Option<&str>,
) -> Result<String, Box<ConversationUnavailable>> {
    let no_id = || {
        Box::new(ConversationUnavailable::new(
            "no_session_id",
            None,
            None,
            None,
        ))
    };
    if pane.agent.as_deref() != Some("devin") {
        return Err(no_id());
    }
    let reported = pane
        .agent_session
        .as_ref()
        .filter(|s| s.agent == "devin" && s.kind == "id" && !s.value.is_empty())
        .map(|s| s.value.as_str());

    let mut resumed: Vec<&str> = Vec::new();
    let mut index = 1usize;
    while index < argv.len() {
        let arg = argv[index].as_str();
        if arg == "--" {
            break;
        }
        if let Some(id) = arg.strip_prefix("--resume=") {
            if id.is_empty() || id.starts_with('-') {
                return Err(no_id());
            }
            resumed.push(id);
        } else if arg == "--resume" || arg == "-r" {
            let Some(id) = argv.get(index + 1).map(String::as_str) else {
                return Err(no_id());
            };
            if id.is_empty() || id.starts_with('-') {
                return Err(no_id());
            }
            resumed.push(id);
            index += 1;
        }
        index += 1;
    }

    let named = resumed.first().copied();
    if resumed.iter().any(|&id| Some(id) != named)
        || (reported.is_some() && named.is_some() && reported != named)
    {
        return Err(no_id());
    }
    let explicit = reported.or(named);
    if let (Some(live_id), Some(explicit_id)) = (live, explicit)
        && explicit_id != live_id
    {
        return Err(no_id());
    }
    let Some(selected) = live.or(explicit) else {
        return Err(Box::new(ConversationUnavailable::new(
            "no_session_id",
            None,
            Some("devin_current_session_unverified".to_string()),
            None,
        )));
    };

    let duplicated = panes.iter().any(|other| {
        other.pane_id != pane.pane_id
            && other.agent.as_deref() == Some("devin")
            && other
                .agent_session
                .as_ref()
                .is_some_and(|s| s.agent == "devin" && s.kind == "id" && s.value == selected)
    });
    if duplicated {
        return Err(no_id());
    }

    Ok(selected.to_string())
}
