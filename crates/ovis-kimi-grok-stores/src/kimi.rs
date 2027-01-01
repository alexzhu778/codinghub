//! Port of `ovis/server/kimi.ts`.
//!
//! Reads Kimi Code append-only `wire.jsonl` logs into structured conversation
//! turns, tracks `/undo` byte intervals, serves bounded tool output with
//! `open_bound` protection, and proves pane-to-session ownership via live lock
//! files, Linux `/proc/<pid>/fd`, Windows process tables, and MD5-keyed input
//! history files.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};

use ovis_conversation_and_ledgers::conversation_shared::open_bound;
use ovis_conversation_and_ledgers::datetime::format_iso_ms;
use ovis_grok_omp_acp_readers::protocol::{
    ConversationPart, ConversationTurn, slice_utf16_prefix, trim_output,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StoreError;
use crate::md5::md5_hex;
use crate::proc_fs::{
    JS_WS_CLASS, current_hostname, js_trim, linux_process_alive, linux_process_start_upper_bound,
    linux_program_of,
};

/// Maximum size in bytes of a Kimi CLI session lock JSON file.
pub const LOCK_BYTES: u64 = 4096;
/// Maximum input history bytes read at once.
pub const HISTORY_BYTES: u64 = 1024 * 1024;
/// Maximum drift (ms) between a history write and its lock for one prompt.
pub const PROMPT_WRITE_MS: f64 = 250.0;
/// Maximum single JSONL record size read by [`kimi_tool_output`].
pub const RECORD_BYTES: usize = 64 * 1024 * 1024;

const MAX_FD_ENTRIES: usize = 4096;

fn switch_command_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(&format!(
            r"^/(?:sessions|resume|new|clear)(?:{JS_WS_CLASS}|$)"
        ))
        .expect("valid static SWITCH_COMMAND regex")
    })
}

fn kimi_executable_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)(^|[\\/])kimi(?:-code)?(?:\.exe|\.[cm]?js)?$")
            .expect("valid static KIMI_EXECUTABLE regex")
    })
}

fn console_host_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)(^|/)(conhost|openconsole)(\.exe)?$")
            .expect("valid static CONSOLE_HOST regex")
    })
}

fn js_runtime_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)(^|[\\/])(?:bun|node)(?:\.exe)?$").expect("valid static JS_RUNTIME regex")
    })
}

/// A Windows process table row (`server/windows-processes.ts` `ProcessRow`), shared with `ovis-claude-store`.
pub use ovis_claude_store::ProcessRow;

/// Splits a Windows command line into argv tokens (double quotes group, nothing else).
///
/// Delegates to [`ovis_claude_store::cli::windows_argv`].
#[must_use]
pub fn windows_argv(command_line: &str) -> Vec<String> {
    ovis_claude_store::cli::windows_argv(command_line)
}

/// Descendant processes of `pid` in a Windows process table, filtering out PID-reuse
/// artifacts where a child started before its current parent.
///
/// Delegates to [`ovis_claude_store::cli::descendant_processes`].
#[must_use]
pub fn descendant_processes(rows: &[ProcessRow], pid: u64) -> Vec<(u64, Vec<String>)> {
    let Ok(root_pid) = i64::try_from(pid) else {
        return Vec::new();
    };
    ovis_claude_store::cli::descendant_processes(rows, root_pid)
        .into_iter()
        .filter_map(|p| u64::try_from(p.pid).ok().map(|child_pid| (child_pid, p.argv)))
        .collect()
}

/// Whether `argv` invokes an agent matching `executable` directly or via `bun`/`node`.
#[must_use]
pub fn runs_agent(argv: &[String], executable: &Regex) -> bool {
    let arg0 = argv.first().map_or("", String::as_str);
    let arg1 = argv.get(1).map_or("", String::as_str);
    executable.is_match(arg0) || (js_runtime_re().is_match(arg0) && executable.is_match(arg1))
}

fn windows_path(value: &str) -> String {
    let trimmed = js_trim(value);
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    unquoted.replace('\\', "/")
}

fn console_executable(row: &ProcessRow) -> String {
    if let Some(p) = row.path.as_deref()
        && !p.is_empty()
    {
        return windows_path(p);
    }
    let cmd = js_trim(row.command_line.as_deref().unwrap_or(""));
    if cmd.is_empty() {
        return String::new();
    }
    if let Some(rest) = cmd.strip_prefix('"') {
        if let Some(end) = rest.find('"')
            && end > 0
        {
            return windows_path(&rest[..end]);
        }
        return windows_path(rest);
    }
    let first = cmd
        .split(|c: char| js_blank::is_js_whitespace(c))
        .next()
        .unwrap_or("");
    windows_path(first)
}

/// Result of querying a process's program identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramLookup {
    /// Program identity is known (e.g. `<started>\0<cmdline>` on Linux or `<started>` on Windows).
    Known(String),
    /// Process is dead or changed.
    Gone,
    /// Snapshot omitted start time (inconclusive, preserve existing binding).
    Omitted,
}

/// Process identity oracle for Kimi session binding (`server/kimi.ts` `ProcessIdentity`).
pub trait ProcessIdentity {
    /// Upper bound (ms since epoch) for when `pid` started.
    fn start_upper_bound(&self, pid: u64) -> Option<f64>;
    /// Current program identity of `pid`.
    fn program(&self, pid: u64) -> ProgramLookup;
    /// True when a previously bound PID is still an in-pane descendant in an incomplete snapshot.
    fn inconclusive(&self, _pid: u64, _expected_program: &str) -> bool {
        false
    }
    /// Whether `pid` is currently alive.
    fn is_alive(&self, pid: u64) -> bool {
        linux_process_alive(Path::new("/proc"), pid)
    }
    /// Local hostname used to verify lock ownership.
    fn hostname(&self) -> String {
        current_hostname()
    }
    /// Path to `/proc` on Linux (`None` disables `/proc/<pid>/fd` fallback).
    fn proc_root(&self) -> Option<&Path> {
        #[cfg(target_os = "linux")]
        {
            Some(Path::new("/proc"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// Default Linux `/proc`-backed [`ProcessIdentity`].
#[derive(Debug, Clone)]
pub struct NativeProcessIdentity {
    proc_root: PathBuf,
}

impl Default for NativeProcessIdentity {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
        }
    }
}

impl NativeProcessIdentity {
    /// Create a [`NativeProcessIdentity`] pointing at a custom `proc_root`.
    #[must_use]
    pub fn with_proc_root(proc_root: PathBuf) -> Self {
        Self { proc_root }
    }
}

impl ProcessIdentity for NativeProcessIdentity {
    fn start_upper_bound(&self, pid: u64) -> Option<f64> {
        linux_process_start_upper_bound(&self.proc_root, pid)
    }

    fn program(&self, pid: u64) -> ProgramLookup {
        match linux_program_of(&self.proc_root, pid) {
            Some(p) => ProgramLookup::Known(p),
            None => ProgramLookup::Gone,
        }
    }

    fn is_alive(&self, pid: u64) -> bool {
        linux_process_alive(&self.proc_root, pid)
    }

    fn proc_root(&self) -> Option<&Path> {
        #[cfg(target_os = "linux")]
        {
            Some(&self.proc_root)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct HistoryCursor {
    path: PathBuf,
    size: i64,
}

#[derive(Debug, Clone)]
struct ProvenSession {
    path: PathBuf,
    pid: u64,
    since: Option<f64>,
    started: Option<f64>,
    program: String,
    store_mtime_ms: f64,
    history: Option<HistoryCursor>,
    probe_seq: Option<u64>,
}

enum Proof {
    Found {
        path: PathBuf,
        pid: u64,
        since: Option<f64>,
    },
    None,
    Ambiguous,
}

fn file_mtime_ms(path: &Path) -> Option<f64> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        Some((meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0)
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64() * 1000.0)
    }
}

fn wire_logs_held(proc_root: &Path, pid: u64, sessions: &Path) -> Vec<PathBuf> {
    let fd_dir = proc_root.join(pid.to_string()).join("fd");
    let Ok(entries) = fs::read_dir(&fd_dir) else {
        return Vec::new();
    };
    let mut held = Vec::new();
    let mut count = 0usize;
    let suffix = format!(
        "{}agents{}main{}wire.jsonl",
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR,
        std::path::MAIN_SEPARATOR
    );
    let prefix = format!(
        "{}{}",
        sessions.to_string_lossy(),
        std::path::MAIN_SEPARATOR
    );
    for entry in entries.flatten() {
        count += 1;
        if count > MAX_FD_ENTRIES {
            return Vec::new();
        }
        let Ok(link) = fs::read_link(entry.path()) else {
            continue;
        };
        let Ok(resolved) = fs::canonicalize(link) else {
            continue;
        };
        let s = resolved.to_string_lossy();
        if s.starts_with(&prefix) && s.ends_with(&suffix) {
            held.push(resolved);
        }
    }
    held
}

fn lock_owner(
    path: &Path,
    own: &HashSet<u64>,
    identity: &dyn ProcessIdentity,
) -> Option<(u64, f64)> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > LOCK_BYTES {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let lock: Value = serde_json::from_str(&raw).ok()?;
    let obj = lock.as_object()?;
    let pid = obj.get("pid").and_then(Value::as_u64)?;
    if !own.contains(&pid) {
        return None;
    }
    if let Some(host) = obj.get("hostname").and_then(Value::as_str)
        && !host.is_empty()
        && host != identity.hostname()
    {
        return None;
    }
    let started_at = obj.get("startedAt").and_then(Value::as_f64)?;
    if !started_at.is_finite() || !identity.is_alive(pid) {
        return None;
    }
    let started = identity.start_upper_bound(pid)?;
    if started_at >= started {
        Some((pid, started_at))
    } else {
        None
    }
}

fn wire_of_session(session_id: &str, sessions: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(sessions).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(store) = name.to_str() else {
            continue;
        };
        if !store.starts_with("wd_") && !store.starts_with("wm_") {
            continue;
        }
        let path = sessions
            .join(store)
            .join(session_id)
            .join("agents")
            .join("main")
            .join("wire.jsonl");
        if fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            return Some(path);
        }
    }
    None
}

fn prove_wire(own: &HashSet<u64>, home: &Path, identity: &dyn ProcessIdentity) -> Proof {
    let sessions = home.join(".kimi-code").join("sessions");
    let locks = home.join(".kimi-code").join("locks").join("sessions");
    let mut locked: HashMap<String, (u64, f64)> = HashMap::new();
    if let Ok(entries) = fs::read_dir(&locks) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(session_id) = name_str.strip_suffix(".lock") else {
                continue;
            };
            if let Some(owner) = lock_owner(&locks.join(name_str), own, identity) {
                locked.insert(session_id.to_owned(), owner);
            }
        }
    }
    if locked.len() > 1 {
        return Proof::Ambiguous;
    }
    if let Some((session_id, (pid, since))) = locked.into_iter().next() {
        return match wire_of_session(&session_id, &sessions) {
            Some(path) => Proof::Found {
                path,
                pid,
                since: Some(since),
            },
            None => Proof::None,
        };
    }

    let Some(proc_root) = identity.proc_root() else {
        return Proof::None;
    };
    let Ok(root) = fs::canonicalize(&sessions) else {
        return Proof::None;
    };
    let mut held: HashMap<PathBuf, u64> = HashMap::new();
    for &pid in own {
        for path in wire_logs_held(proc_root, pid, &root) {
            held.insert(path, pid);
        }
    }
    if held.len() > 1 {
        return Proof::Ambiguous;
    }
    match held.into_iter().next() {
        Some((path, pid)) => Proof::Found {
            path,
            pid,
            since: None,
        },
        None => Proof::None,
    }
}

fn history_path(session_dir: &Path, home: &Path) -> Option<PathBuf> {
    let state_path = session_dir.join("state.json");
    let meta = fs::metadata(&state_path).ok()?;
    if meta.len() > HISTORY_BYTES {
        return None;
    }
    let raw = fs::read_to_string(&state_path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let cwd = parsed.as_object()?.get("cwd")?.as_str()?;
    if cwd.is_empty() {
        return None;
    }
    let digest = md5_hex(cwd.as_bytes());
    Some(
        home.join(".kimi-code")
            .join("user-history")
            .join(format!("{digest}.jsonl")),
    )
}

struct HistoryRead {
    end: i64,
    switched: bool,
    changed: f64,
}

fn read_history(path: &Path, from: i64) -> Option<HistoryRead> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            if from == 0 && e.kind() == std::io::ErrorKind::NotFound {
                return Some(HistoryRead {
                    end: 0,
                    switched: false,
                    changed: 0.0,
                });
            }
            return None;
        }
    };
    let meta = fs::metadata(path).ok()?;
    let size = meta.len();
    let changed = file_mtime_ms(path)?;
    if from < 0 {
        return None;
    }
    let from_u64 = u64::try_from(from).ok()?;
    if size < from_u64 || size - from_u64 > HISTORY_BYTES {
        return None;
    }
    let len = usize::try_from(size - from_u64).ok()?;
    let mut bytes = vec![0u8; len];
    if len > 0 {
        #[cfg(unix)]
        {
            let got = file.read_at(&mut bytes, from_u64).ok()?;
            if got != len {
                return None;
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek as _, SeekFrom};
            let mut f = file;
            f.seek(SeekFrom::Start(from_u64)).ok()?;
            f.read_exact(&mut bytes).ok()?;
        }
    }
    let whole = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(pos) => pos + 1,
        None => 0,
    };
    let text = String::from_utf8_lossy(&bytes[..whole]);
    let mut switched = false;
    let re = switch_command_re();
    for line in text.split('\n') {
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(content) = parsed
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(Value::as_str)
            && re.is_match(js_trim(content))
        {
            switched = true;
        }
    }
    Some(HistoryRead {
        end: from + i64::try_from(whole).ok()?,
        switched,
        changed,
    })
}

fn history_end(path: &Path) -> Option<i64> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Some(0);
            }
            return None;
        }
    };
    let size = fs::metadata(path).ok()?.len();
    let tail_len = usize::try_from(size.min(64 * 1024)).ok()?;
    let mut tail = vec![0u8; tail_len];
    let offset = size - tail_len as u64;
    if tail_len > 0 {
        #[cfg(unix)]
        {
            let got = file.read_at(&mut tail, offset).ok()?;
            if got != tail_len {
                return None;
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek as _, SeekFrom};
            let mut f = file;
            f.seek(SeekFrom::Start(offset)).ok()?;
            f.read_exact(&mut tail).ok()?;
        }
    }
    let last_nl = match tail.iter().rposition(|&b| b == b'\n') {
        Some(pos) => pos as i64 + 1,
        None => 0,
    };
    Some(i64::try_from(offset).ok()? + last_nl)
}

fn history_after_proof(
    path: Option<PathBuf>,
    previous: Option<&HistoryCursor>,
    since: Option<f64>,
    since_before: Option<f64>,
    wire: &Path,
) -> (Option<HistoryCursor>, bool) {
    let Some(path) = path else {
        return (None, false);
    };
    if let Some(prev) = previous
        && prev.path == path
    {
        let read = read_history(&path, prev.size);
        if let Some(ref r) = read
            && !r.switched
        {
            return (Some(HistoryCursor { path, size: r.end }), false);
        }
        let changed = read.map(|r| r.changed).or_else(|| file_mtime_ms(&path));
        let written = file_mtime_ms(wire).unwrap_or(f64::NEG_INFINITY);
        let postdated = match (since, changed) {
            (Some(s), Some(c)) if Some(s) != since_before => s + PROMPT_WRITE_MS >= c,
            _ => false,
        };
        let wire_newer = changed.is_some_and(|c| written > c);
        if !postdated && !wire_newer {
            return (Some(prev.clone()), true);
        }
    }
    let end = history_end(&path).unwrap_or(-1);
    (Some(HistoryCursor { path, size: end }), false)
}

/// Stateful Kimi pane-to-session binder (`proven` map in `server/kimi.ts`).
#[derive(Debug, Default)]
pub struct KimiStore {
    proven: HashMap<String, ProvenSession>,
}

impl KimiStore {
    /// Create a fresh Kimi session store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            proven: HashMap::new(),
        }
    }

    /// Resolves and tracks the proven `wire.jsonl` path for `pane_id`.
    pub fn kimi_wire_for_pane(
        &mut self,
        pane_id: &str,
        pids: &[u64],
        home: &Path,
        identity: &dyn ProcessIdentity,
        preserve_on_miss: bool,
        probe_seq: Option<u64>,
    ) -> Option<PathBuf> {
        let stale_probe = match (self.proven.get(pane_id), probe_seq) {
            (Some(existing), Some(seq)) => existing.probe_seq.is_some_and(|prev| seq < prev),
            _ => false,
        };
        let own: HashSet<u64> = pids
            .iter()
            .copied()
            .filter(|&pid| pid > 1 && pid <= 9_007_199_254_740_991)
            .collect();
        let proof = prove_wire(&own, home, identity);
        if let Proof::Found { path, pid, since } = proof {
            if stale_probe {
                return Some(path);
            }
            let program = match identity.program(pid) {
                ProgramLookup::Known(p) => Some(p),
                ProgramLookup::Gone | ProgramLookup::Omitted => None,
            };
            // dirname^4(wire.jsonl) = wd_<dir>_<hash>
            let store_dir = path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::parent);
            let store_mtime = store_dir.and_then(file_mtime_ms);
            if let (Some(program), Some(store_mtime_ms)) = (program, store_mtime) {
                let previous = self.proven.get(pane_id);
                let prev_hist = previous.and_then(|p| {
                    if p.path == path {
                        p.history.as_ref()
                    } else {
                        None
                    }
                });
                let prev_since = previous.and_then(|p| p.since);
                let session_dir = path.parent().and_then(Path::parent).and_then(Path::parent);
                let hist_path = session_dir.and_then(|d| history_path(d, home));
                let (history, stale) =
                    history_after_proof(hist_path, prev_hist, since, prev_since, &path);
                let started = identity.start_upper_bound(pid);
                self.proven.insert(
                    pane_id.to_owned(),
                    ProvenSession {
                        path: path.clone(),
                        pid,
                        since,
                        started,
                        program,
                        store_mtime_ms,
                        history,
                        probe_seq,
                    },
                );
                if stale {
                    return None;
                }
            } else {
                self.proven.remove(pane_id);
            }
            return Some(path);
        }

        if stale_probe {
            return None;
        }
        let last = self.proven.remove(pane_id);
        let restore_if_preserve = |proven: &mut HashMap<String, ProvenSession>,
                                   last: Option<ProvenSession>|
         -> Option<PathBuf> {
            if preserve_on_miss && let Some(entry) = last {
                proven.insert(pane_id.to_owned(), entry);
            }
            None
        };

        let mut last = last?;
        if !matches!(proof, Proof::None) || !identity.is_alive(last.pid) {
            return restore_if_preserve(&mut self.proven, Some(last));
        }
        if identity.inconclusive(last.pid, &last.program) {
            self.proven.insert(pane_id.to_owned(), last);
            return None;
        }
        if !own.contains(&last.pid) {
            return restore_if_preserve(&mut self.proven, Some(last));
        }
        match identity.program(last.pid) {
            ProgramLookup::Omitted => {
                self.proven.insert(pane_id.to_owned(), last);
                return None;
            }
            ProgramLookup::Gone => return restore_if_preserve(&mut self.proven, Some(last)),
            ProgramLookup::Known(current) if current != last.program => {
                return restore_if_preserve(&mut self.proven, Some(last));
            }
            ProgramLookup::Known(_) => {}
        }

        // A lock on this session now is another process's.
        let Some(session_dir) = last
            .path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
        else {
            return restore_if_preserve(&mut self.proven, Some(last));
        };
        if let Some(session_name) = session_dir.file_name().and_then(|s| s.to_str()) {
            let lock_file = home
                .join(".kimi-code")
                .join("locks")
                .join("sessions")
                .join(format!("{session_name}.lock"));
            if fs::metadata(lock_file).is_ok() {
                return restore_if_preserve(&mut self.proven, Some(last));
            }
        }
        let Some(store_dir) = session_dir.parent() else {
            return restore_if_preserve(&mut self.proven, Some(last));
        };
        let Some(current_store_mtime) = file_mtime_ms(store_dir) else {
            return restore_if_preserve(&mut self.proven, Some(last));
        };
        if (current_store_mtime - last.store_mtime_ms).abs() > f64::EPSILON {
            return restore_if_preserve(&mut self.proven, Some(last));
        }
        if let Some(ref hist) = last.history {
            let Some(read) = read_history(&hist.path, hist.size) else {
                return restore_if_preserve(&mut self.proven, Some(last));
            };
            if read.switched {
                return restore_if_preserve(&mut self.proven, Some(last));
            }
            last.history = Some(HistoryCursor {
                path: hist.path.clone(),
                size: read.end,
            });
        }
        let path = last.path.clone();
        if let Some(seq) = probe_seq {
            last.probe_seq = Some(seq);
        }
        self.proven.insert(pane_id.to_owned(), last);
        Some(path)
    }

    /// Windows process-table variant of [`KimiStore::kimi_wire_for_pane`].
    #[allow(clippy::too_many_arguments)]
    pub fn kimi_wire_for_windows_processes(
        &mut self,
        pane_id: &str,
        shell_pid: u64,
        rows: Option<&[ProcessRow]>,
        home: &Path,
        preserve_on_miss: bool,
        probe_seq: Option<u64>,
        alive_override: Option<&dyn Fn(u64) -> bool>,
    ) -> Option<PathBuf> {
        let rows = rows?;
        let started_of: HashMap<u64, Option<i64>> = rows
            .iter()
            .filter_map(|r| u64::try_from(r.pid).ok().map(|p| (p, r.started)))
            .collect();
        let parent_of: HashMap<u64, u64> = rows
            .iter()
            .filter_map(|r| {
                Some((u64::try_from(r.pid).ok()?, u64::try_from(r.parent).ok()?))
            })
            .collect();
        let row_by_pid: HashMap<u64, &ProcessRow> = rows
            .iter()
            .filter_map(|r| u64::try_from(r.pid).ok().map(|p| (p, r)))
            .collect();

        let ch_re = console_host_re();
        let own_console: HashSet<u64> = rows
            .iter()
            .filter_map(|row| {
                let parent = u64::try_from(row.parent).ok()?;
                let candidate = console_executable(row);
                if !ch_re.is_match(&candidate) {
                    return None;
                }
                let parent_started = started_of.get(&parent).copied().flatten();
                let ok = match (row.started, parent_started) {
                    (Some(rs), Some(ps)) => rs >= ps,
                    _ => true,
                };
                ok.then_some(parent)
            })
            .collect();

        let in_pane_console = |pid: u64| -> bool {
            if own_console.contains(&pid) {
                return false;
            }
            let mut at = parent_of.get(&pid).copied();
            let mut steps = 0usize;
            while at != Some(shell_pid) {
                let Some(curr) = at else {
                    return false;
                };
                if steps > rows.len() || own_console.contains(&curr) {
                    return false;
                }
                at = parent_of.get(&curr).copied();
                steps += 1;
            }
            true
        };

        let in_pane_descendants: Vec<(u64, Vec<String>)> = descendant_processes(rows, shell_pid)
            .into_iter()
            .filter(|(pid, _)| in_pane_console(*pid))
            .collect();
        let in_pane_descendant_pids: HashSet<u64> =
            in_pane_descendants.iter().map(|(pid, _)| *pid).collect();

        let kimi_re = kimi_executable_re();
        let mut pids = vec![shell_pid];
        for (pid, argv) in &in_pane_descendants {
            if runs_agent(argv, kimi_re) {
                pids.push(*pid);
            }
        }

        let starts: HashMap<u64, f64> = rows
            .iter()
            .filter_map(|r| {
                let p = u64::try_from(r.pid).ok()?;
                r.started.map(|s| (p, s as f64))
            })
            .collect();

        struct WinIdentity<'a> {
            shell_pid: u64,
            starts: HashMap<u64, f64>,
            row_by_pid: HashMap<u64, &'a ProcessRow>,
            in_pane_descendant_pids: HashSet<u64>,
            alive_override: Option<&'a dyn Fn(u64) -> bool>,
        }

        impl ProcessIdentity for WinIdentity<'_> {
            fn start_upper_bound(&self, pid: u64) -> Option<f64> {
                self.starts.get(&pid).copied()
            }

            fn program(&self, pid: u64) -> ProgramLookup {
                if let Some(&started) = self.starts.get(&pid) {
                    return ProgramLookup::Known((started as i64).to_string());
                }
                if self.row_by_pid.contains_key(&pid) {
                    ProgramLookup::Omitted
                } else {
                    ProgramLookup::Gone
                }
            }

            fn inconclusive(&self, pid: u64, expected_program: &str) -> bool {
                if pid != self.shell_pid && !self.in_pane_descendant_pids.contains(&pid) {
                    return false;
                }
                let Some(row) = self.row_by_pid.get(&pid) else {
                    return false;
                };
                let Some(started) = row.started else {
                    return true;
                };
                let missing_script = row.command_line.is_none()
                    && row
                        .path
                        .as_deref()
                        .is_none_or(|p| js_runtime_re().is_match(p));
                missing_script && started.to_string() == expected_program
            }

            fn is_alive(&self, pid: u64) -> bool {
                match self.alive_override {
                    Some(f) => f(pid),
                    None => linux_process_alive(Path::new("/proc"), pid),
                }
            }

            fn proc_root(&self) -> Option<&Path> {
                None
            }
        }

        let identity = WinIdentity {
            shell_pid,
            starts,
            row_by_pid,
            in_pane_descendant_pids,
            alive_override,
        };
        self.kimi_wire_for_pane(pane_id, &pids, home, &identity, preserve_on_miss, probe_seq)
    }

    /// Returns `"<pid>:<program>"` for the currently proven owner of `pane_id`.
    #[must_use]
    pub fn kimi_wire_owner(&self, pane_id: &str) -> Option<String> {
        let entry = self.proven.get(pane_id)?;
        Some(format!("{}:{}", entry.pid, entry.program))
    }

    /// Returns the proven process start upper bound for `pane_id`.
    #[must_use]
    pub fn proven_started(&self, pane_id: &str) -> Option<f64> {
        self.proven.get(pane_id)?.started
    }

    /// Forgets any cached proof for `pane_id`. Returns `true` if one existed.
    pub fn forget_kimi_pane(&mut self, pane_id: &str) -> bool {
        self.proven.remove(pane_id).is_some()
    }

    /// Clears all cached pane proofs.
    pub fn clear(&mut self) {
        self.proven.clear();
    }
}

/// Extracts user prompt text from a Kimi message's `content` (string or array of
/// `{ type: "text", text }` parts).
fn kimi_user_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(s) = val.as_str() {
        return Some(s.to_owned());
    }
    let arr = val.as_array()?;
    let texts: Vec<&str> = arr
        .iter()
        .filter_map(|part| {
            let obj = part.as_object()?;
            if obj.get("type").and_then(Value::as_str) == Some("text") {
                obj.get("text").and_then(Value::as_str)
            } else {
                None
            }
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join("\n"))
    }
}

/// Returns `Some(parts)` when `record` is a genuine user prompt in a Kimi wire
/// log (filtering out non-user origins like injections, task notifications, and
/// cron jobs; older records without `origin` still count).
#[must_use]
pub fn kimi_prompt(record: &Value) -> Option<Vec<ConversationPart>> {
    let obj = record.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("context.append_message") {
        return None;
    }
    let message = obj.get("message").and_then(Value::as_object)?;
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if let Some(origin_kind) = message
        .get("origin")
        .and_then(Value::as_object)
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        && origin_kind != "user"
    {
        return None;
    }
    match kimi_user_text(message.get("content")) {
        Some(text) => Some(vec![ConversationPart::Text {
            text,
            phase: None,
            failed: None,
        }]),
        None => Some(Vec::new()),
    }
}

/// Tracks prompt anchors and undone `[start, end)` byte intervals across a Kimi
/// wire log (`server/kimi.ts` `KimiUndo`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KimiUndo {
    pub anchors: Vec<usize>,
    pub undone: Vec<(usize, usize)>,
}

const KIMI_UNDO_MARKS: [&[u8]; 4] = [
    b"\"context.append_message\"",
    b"\"context.undo\"",
    b"\"context.apply_compaction\"",
    b"\"context.clear\"",
];

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Updates `undo` state from a single JSONL line covering `[start, end)`.
pub fn follow_kimi_undo(undo: &mut KimiUndo, line: &[u8], start: usize, end: usize) {
    if !KIMI_UNDO_MARKS
        .iter()
        .any(|mark| contains_subslice(line, mark))
    {
        return;
    }
    let Ok(record) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let Some(obj) = record.as_object() else {
        return;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("context.apply_compaction" | "context.clear") => {
            undo.anchors.clear();
        }
        Some("context.undo") => {
            let count_u64 = obj.get("count").and_then(|v| {
                if let Some(u) = v.as_u64() {
                    (u <= 9_007_199_254_740_991).then_some(u)
                } else if let Some(f) = v.as_f64() {
                    if f.is_finite()
                        && f.fract() == 0.0
                        && (1.0..=9_007_199_254_740_991.0).contains(&f)
                    {
                        Some(f as u64)
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            let Some(count_u64) = count_u64 else {
                return;
            };
            let Ok(count) = usize::try_from(count_u64) else {
                return;
            };
            if count < 1 || count > undo.anchors.len() {
                return;
            }
            let anchor_idx = undo.anchors.len() - count;
            let mut merged_start = undo.anchors[anchor_idx];
            undo.anchors.truncate(anchor_idx);
            while let Some(&last) = undo.undone.last() {
                if last.1 >= merged_start {
                    merged_start = merged_start.min(last.0);
                    undo.undone.pop();
                } else {
                    break;
                }
            }
            undo.undone.push((merged_start, end));
        }
        _ => {
            let in_turn = obj
                .get("message")
                .and_then(Value::as_object)
                .and_then(|m| m.get("origin"))
                .and_then(Value::as_object)
                .and_then(|o| o.get("inTurn"))
                == Some(&Value::Bool(true));
            if kimi_prompt(&record).is_some() && !in_turn {
                undo.anchors.push(start);
            }
        }
    }
}

fn kimi_wire_ts(time: Option<&Value>) -> Option<String> {
    let val = time?;
    let ms = if let Some(i) = val.as_i64() {
        if (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&i) {
            i
        } else {
            return None;
        }
    } else if let Some(f) = val.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f.abs() <= 8_640_000_000_000_000.0 {
            f as i64
        } else {
            return None;
        }
    } else {
        return None;
    };
    format_iso_ms(ms)
}

fn kimi_tool_summary(event: &serde_json::Map<String, Value>) -> String {
    if let Some(display) = event.get("display").and_then(Value::as_object)
        && display.get("kind").and_then(Value::as_str) == Some("command")
        && let Some(cmd) = display.get("command").and_then(Value::as_str)
        && !cmd.is_empty()
    {
        return cmd.to_owned();
    }
    event
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned()
}

fn is_js_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// Parses a Kimi `wire.jsonl` transcript into structured [`ConversationTurn`]s.
#[must_use]
pub fn parse_kimi_transcript(text: &str) -> Vec<ConversationTurn> {
    let mut turns: Vec<ConversationTurn> = Vec::new();
    // Maps toolCallId -> (Some(turn_index) if flushed or None if in `current`, part_index).
    let mut pending: HashMap<String, (Option<usize>, usize)> = HashMap::new();
    let mut current: Option<ConversationTurn> = None;

    let flush = |turns: &mut Vec<ConversationTurn>,
                 current: &mut Option<ConversationTurn>,
                 pending: &mut HashMap<String, (Option<usize>, usize)>| {
        if let Some(turn) = current.take()
            && !turn.parts.is_empty()
        {
            let pushed_idx = turns.len();
            turns.push(turn);
            for (turn_idx, _) in pending.values_mut() {
                if turn_idx.is_none() {
                    *turn_idx = Some(pushed_idx);
                }
            }
        }
    };

    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = record.as_object() else {
            continue;
        };
        let ts = kimi_wire_ts(obj.get("time"));
        if let Some(prompt) = kimi_prompt(&record) {
            flush(&mut turns, &mut current, &mut pending);
            turns.push(ConversationTurn {
                role: "user".to_owned(),
                ts,
                end_ts: None,
                parts: prompt,
            });
            continue;
        }
        if obj.get("type").and_then(Value::as_str) == Some("context.undo") {
            flush(&mut turns, &mut current, &mut pending);
            if let Some(count) = obj.get("count").and_then(Value::as_f64) {
                let mut undone = 0usize;
                while (undone as f64) < count {
                    let Some(popped) = turns.pop() else {
                        break;
                    };
                    if popped.role == "user" {
                        undone += 1;
                    }
                }
            }
            pending.clear();
            continue;
        }
        if obj.get("type").and_then(Value::as_str) != Some("context.append_loop_event") {
            continue;
        }
        let Some(event) = obj.get("event").and_then(Value::as_object) else {
            continue;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("content.part") => {
                let Some(part) = event.get("part").and_then(Value::as_object) else {
                    continue;
                };
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = part.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            let assist = current.get_or_insert_with(|| ConversationTurn {
                                role: "assistant".to_owned(),
                                ts: ts.clone(),
                                end_ts: None,
                                parts: Vec::new(),
                            });
                            if assist.ts.is_none() && ts.is_some() {
                                assist.ts = ts;
                            }
                            assist.parts.push(ConversationPart::Text {
                                text: t.to_owned(),
                                phase: None,
                                failed: None,
                            });
                        }
                    }
                    Some("think") => {
                        if let Some(t) = part.get("think").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            let assist = current.get_or_insert_with(|| ConversationTurn {
                                role: "assistant".to_owned(),
                                ts: ts.clone(),
                                end_ts: None,
                                parts: Vec::new(),
                            });
                            if assist.ts.is_none() && ts.is_some() {
                                assist.ts = ts;
                            }
                            assist
                                .parts
                                .push(ConversationPart::Thinking { text: t.to_owned() });
                        }
                    }
                    _ => {}
                }
            }
            Some("tool.call") => {
                let name = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let summary = kimi_tool_summary(event);
                let input = match event.get("args") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_owned()),
                    None => "{}".to_owned(),
                };
                let call_id = event
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let assist = current.get_or_insert_with(|| ConversationTurn {
                    role: "assistant".to_owned(),
                    ts: ts.clone(),
                    end_ts: None,
                    parts: Vec::new(),
                });
                if assist.ts.is_none() && ts.is_some() {
                    assist.ts = ts;
                }
                let part_idx = assist.parts.len();
                assist.parts.push(ConversationPart::Tool {
                    name,
                    summary,
                    input,
                    output: String::new(),
                    error: None,
                    edits: None,
                    skill: None,
                    output_ref: None,
                    output_size: None,
                    images: None,
                    call_id: call_id.clone(),
                    state: Some("pending".to_owned()),
                });
                if let Some(cid) = call_id {
                    pending.insert(cid, (None, part_idx));
                }
            }
            Some("tool.result") => {
                let Some(call_id) = event.get("toolCallId").and_then(Value::as_str) else {
                    continue;
                };
                let Some((turn_idx_opt, part_idx)) = pending.remove(call_id) else {
                    continue;
                };
                let result_obj = event.get("result").and_then(Value::as_object);
                let raw_output = match result_obj.and_then(|r| r.get("output")) {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_owned()),
                    None => "\"\"".to_owned(),
                };
                let is_err = result_obj.is_some_and(|r| {
                    r.get("isError") == Some(&Value::Bool(true)) || is_js_truthy(r.get("error"))
                });
                let target_part = match turn_idx_opt {
                    Some(ti) => turns.get_mut(ti).and_then(|t| t.parts.get_mut(part_idx)),
                    None => current.as_mut().and_then(|t| t.parts.get_mut(part_idx)),
                };
                if let Some(ConversationPart::Tool {
                    name,
                    output,
                    error,
                    output_ref,
                    output_size,
                    state,
                    ..
                }) = target_part
                {
                    let (trimmed, oref, osize) =
                        trim_output(name, &raw_output, call_id.to_owned(), None);
                    *output = trimmed;
                    *output_ref = oref;
                    *output_size = osize;
                    if is_err {
                        *state = Some("error".to_owned());
                        *error = Some(true);
                    } else {
                        *state = Some("ok".to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    flush(&mut turns, &mut current, &mut pending);
    turns
}

/// Streams a bound Kimi `wire.jsonl` file and returns the tool output for
/// `tool_ref`, truncated to `max_chars` UTF-16 code units if necessary.
///
/// Uses [`ovis_conversation_and_ledgers::conversation_shared::open_bound`] so a
/// directory swap around `open` is rejected with [`StoreError::OpenBound`].
///
/// # Errors
/// Returns [`StoreError::OpenBound`] if bound-file verification fails or the file
/// cannot be opened, or [`StoreError::Io`] on read errors.
pub fn kimi_tool_output(
    path: &Path,
    tool_ref: &str,
    max_chars: usize,
) -> Result<Option<String>, StoreError> {
    let id_bytes = serde_json::to_string(tool_ref)
        .map_err(|e| StoreError::InvalidArgument(format!("failed to encode tool_ref: {e}")))?
        .into_bytes();
    let file = open_bound(path)?;

    let read_result = |start: u64, end: u64| -> Option<String> {
        let len = usize::try_from(end.checked_sub(start)?).ok()?;
        if len > RECORD_BYTES {
            return None;
        }
        let mut bytes = vec![0u8; len];
        #[cfg(unix)]
        {
            let got = file.read_at(&mut bytes, start).ok()?;
            if got != len {
                return None;
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek as _, SeekFrom};
            let mut f = file.try_clone().ok()?;
            f.seek(SeekFrom::Start(start)).ok()?;
            f.read_exact(&mut bytes).ok()?;
        }
        let record: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = record.as_object()?;
        if obj.get("type").and_then(Value::as_str) != Some("context.append_loop_event") {
            return None;
        }
        let event = obj.get("event").and_then(Value::as_object)?;
        if event.get("type").and_then(Value::as_str) != Some("tool.result")
            || event.get("toolCallId").and_then(Value::as_str) != Some(tool_ref)
        {
            return None;
        }
        let output_val = event
            .get("result")
            .and_then(Value::as_object)
            .and_then(|r| r.get("output"));
        let text = match output_val {
            Some(Value::String(s)) => s.clone(),
            Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_owned()),
            None => "\"\"".to_owned(),
        };
        let utf16_len: usize = text.chars().map(char::len_utf16).sum();
        if utf16_len > max_chars {
            let prefix = slice_utf16_prefix(&text, max_chars);
            Some(format!("{prefix}\n… trimmed"))
        } else {
            Some(text)
        }
    };

    let mut chunk = vec![0u8; 1024 * 1024];
    let mut line_start: u64 = 0;
    let mut hit = false;
    let mut tail: Vec<u8> = Vec::new();
    let mut position: u64 = 0;

    loop {
        #[cfg(unix)]
        let got = file
            .read_at(&mut chunk, position)
            .map_err(|e| StoreError::io(path, e))?;
        #[cfg(not(unix))]
        let got = {
            use std::io::{Seek as _, SeekFrom};
            let mut f = file.try_clone().map_err(|e| StoreError::io(path, e))?;
            f.seek(SeekFrom::Start(position))
                .map_err(|e| StoreError::io(path, e))?;
            f.read(&mut chunk).map_err(|e| StoreError::io(path, e))?
        };
        if got == 0 {
            break;
        }
        let bytes = &chunk[..got];
        let mut from = 0usize;
        loop {
            let newline = bytes[from..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| from + i);
            let end = newline.unwrap_or(got);
            if !hit {
                if from == 0 && !tail.is_empty() {
                    let mut combined = Vec::with_capacity(tail.len() + end);
                    combined.extend_from_slice(&tail);
                    combined.extend_from_slice(&bytes[..end]);
                    hit = contains_subslice(&combined, &id_bytes);
                } else {
                    hit = contains_subslice(&bytes[from..end], &id_bytes);
                }
            }
            let Some(nl) = newline else {
                let keep_from = from.max(got.saturating_sub(id_bytes.len().saturating_sub(1)));
                tail.clear();
                tail.extend_from_slice(&bytes[keep_from..got]);
                break;
            };
            if hit && let Some(found) = read_result(line_start, position + nl as u64) {
                return Ok(Some(found));
            }
            line_start = position + nl as u64 + 1;
            hit = false;
            tail.clear();
            from = nl + 1;
        }
        position += got as u64;
    }

    if hit {
        Ok(read_result(line_start, position))
    } else {
        Ok(None)
    }
}
