use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use indexmap::IndexMap;
use js_blank::{is_js_blank, is_js_whitespace};
use ovis_file_reader::user_home::EnvLookup;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::cli::{
    claude_attach_args, config_dir_in_ps_line, descendant_processes, file_time_ms,
    is_claude_cli_script, is_claude_executable, is_claude_process, is_node_executable,
};
use crate::error::{
    ClaudeStoreError, is_absent_io_error, is_soft_record_io_error, is_unreadable_job_state_io_error,
};
use crate::paths::{
    claude_project_dir, claude_project_dir_name, claude_store_key,
    default_claude_config_dir_with_env, is_absolute_path, is_job_id, is_job_id_start,
    is_session_id, join_native, normalize_posix_path, parse_iso_timestamp_ms,
};
use crate::runtime::{ClaudeStoreRuntime, FileMeta, LocalRuntime};
use crate::types::{
    AttachSession, ClaudeAttach, ClaudeLaunchEnv, ClaudeSource, ClaudeStoreInfo, HintedSource,
    HintedSourceOptions, JobProcess, LaunchedProcess, PaneProcess, PathFlavor, ProcessCandidate,
    ProcessRecord, ProcessRow, RecordKind, SourceRead, UnreadablePolicy,
};

const PROCESS_DIR_TTL_MS: i64 = 30_000;
const PROCESS_MISS_TTL_MS: i64 = 2_000;
const CONTINUED_TAIL_BYTES: usize = 64 * 1024;
const BRANCH_HEAD_BYTES: usize = 1024 * 1024;
const MAX_BRANCH_DEPTH: usize = 8;
const MAX_BRANCH_PARENTS: usize = 256;
const MAX_JOB_STATE_BYTES: usize = 256 * 1024;
const MAX_ATTACHED_JOBS: usize = 256;
const SAME_START_MS: i64 = 2_000;
const ATTACH_MISS_MS: i64 = 10_000;
const HISTORY_TAIL_BYTES: usize = 256 * 1024;
const PASTE_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const TRANSCRIPT_TAIL_BYTES: usize = 1024 * 1024;
const ENTRYPOINT_TAIL_BYTES: usize = 256 * 1024;
const PID_RECORD_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
struct ProcessDirEntry {
    read: SourceRead,
    at: i64,
}

#[derive(Debug, Clone)]
struct LaunchSourceEntry {
    inodes: String,
    source: ClaudeSource,
}

#[derive(Debug, Clone)]
struct BranchParentEntry {
    dev: u64,
    ino: u64,
    length: usize,
    digest: String,
    parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachedJobEntry {
    pid: i64,
    started: i64,
    job: Option<String>,
    at: i64,
}

#[derive(Debug, Default)]
struct StoreCaches {
    found: HashMap<String, String>,
    branch_parents: IndexMap<String, BranchParentEntry>,
    attached_jobs: HashMap<String, AttachedJobEntry>,
    process_dirs: IndexMap<String, ProcessDirEntry>,
    launch_sources: HashMap<String, LaunchSourceEntry>,
}

#[derive(Debug)]
enum JobState {
    Valid(serde_json::Map<String, Value>),
    Invalid,
    Unreadable,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordState {
    Holds,
    Absent,
    Unknown,
}

fn trim_js(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

fn strip_js_whitespace(s: &str) -> String {
    s.chars().filter(|&c| !is_js_whitespace(c)).collect()
}

fn collapse_js_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if is_js_whitespace(ch) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    trim_js(&out).to_string()
}

fn split_js_whitespace(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if is_js_whitespace(ch) {
            if let Some(st) = start.take() {
                parts.push(&s[st..idx]);
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(st) = start {
        parts.push(&s[st..]);
    }
    parts
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn missed(read: &SourceRead) -> bool {
    matches!(
        read.source,
        ClaudeSource::Unreadable | ClaudeSource::Ambiguous
    )
}

fn normalize_lf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push('\n');
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn file_uid(file: &File) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        None
    }
}

fn file_meta_from_handle(file: &File) -> io::Result<FileMeta> {
    let m = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(FileMeta {
            is_file: m.file_type().is_file(),
            is_dir: m.file_type().is_dir(),
            is_symlink: m.file_type().is_symlink(),
            uid: Some(m.uid()),
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(FileMeta {
            is_file: m.file_type().is_file(),
            is_dir: m.file_type().is_dir(),
            is_symlink: m.file_type().is_symlink(),
            uid: None,
            dev: 0,
            ino: 0,
            size: m.len(),
        })
    }
}

struct RuntimeEnvRef<'a, R: ClaudeStoreRuntime>(&'a R);

impl<R: ClaudeStoreRuntime> EnvLookup for RuntimeEnvRef<'_, R> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.0.env_var(key)
    }
}

/// Stateful Claude local session store indexer, path validator, and process-store resolver.
pub struct ClaudeStore<R: ClaudeStoreRuntime = LocalRuntime> {
    runtime: R,
    caches: Mutex<StoreCaches>,
}

impl Default for ClaudeStore<LocalRuntime> {
    fn default() -> Self {
        Self::new(LocalRuntime::new())
    }
}

impl<R: ClaudeStoreRuntime> ClaudeStore<R> {
    /// Creates a new `ClaudeStore` backed by the given runtime abstraction.
    pub fn new(runtime: R) -> Self {
        Self {
            runtime,
            caches: Mutex::new(StoreCaches::default()),
        }
    }

    /// Returns a reference to the underlying runtime.
    pub fn runtime(&self) -> &R {
        &self.runtime
    }

    /// Clears all internal session, branch, attach-job, process-source, and launch-source caches.
    pub fn forget_claude_sessions(&self) {
        let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        guard.found.clear();
        guard.branch_parents.clear();
        guard.attached_jobs.clear();
        guard.process_dirs.clear();
        guard.launch_sources.clear();
    }

    /// Evicts cached transcript and branch-parent entries referring to `path`.
    pub fn forget_claude_session_file(&self, path: &str) {
        let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        guard.branch_parents.shift_remove(path);
        guard.found.retain(|_, v| v != path);
    }

    /// Returns the server's default Claude config dir (`CLAUDE_CONFIG_DIR` or `<home>/.claude`).
    pub fn default_claude_config_dir(&self, home: &str) -> String {
        default_claude_config_dir_with_env(home, &RuntimeEnvRef(&self.runtime))
    }

    fn own_uid(&self, uid: Option<u32>) -> bool {
        match self.runtime.current_uid() {
            None => true,
            Some(own) => uid == Some(own),
        }
    }

    fn owned_claude_directory(&self, path: &Path) -> io::Result<bool> {
        let info = self.runtime.lstat_meta(path)?;
        Ok(info.is_dir && self.own_uid(info.uid))
    }

    fn owned_claude_store(&self, path: &Path) -> io::Result<bool> {
        let info = self.runtime.lstat_meta(path)?;
        if !info.is_symlink {
            return Ok(info.is_dir && self.own_uid(info.uid));
        }
        if !self.own_uid(info.uid) {
            return Ok(false);
        }
        let real = fs::canonicalize(path)?;
        self.owned_claude_directory(&real)
    }

    fn trusted_claude_home_ancestors(&self, home: &Path) -> io::Result<bool> {
        let mut ancestors: Vec<PathBuf> = Vec::new();
        let mut cur = home.parent().map(Path::to_path_buf);
        while let Some(dir) = cur {
            let next = dir.parent().map(Path::to_path_buf);
            let at_root = next.as_deref() == Some(dir.as_path()) || next.is_none();
            ancestors.push(dir);
            if at_root {
                break;
            }
            cur = next;
        }
        ancestors.reverse();
        for dir in ancestors {
            let info = self.runtime.lstat_meta(&dir)?;
            if info.is_symlink && info.uid != Some(0) && !self.own_uid(info.uid) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn owned_claude_file(&self, path: &Path) -> io::Result<bool> {
        let mut parents: Vec<PathBuf> = Vec::new();
        let mut cur = path.parent().map(Path::to_path_buf);
        while let Some(parent) = cur {
            let next = parent.parent().map(Path::to_path_buf);
            if next.as_deref() == Some(parent.as_path()) || next.is_none() {
                break;
            }
            parents.push(parent.clone());
            if parent.file_name().and_then(|n| n.to_str()) == Some(".claude") {
                parents.reverse();
                for (idx, dir) in parents.iter().enumerate() {
                    let ok = if idx == 0 {
                        self.owned_claude_store(dir)?
                    } else {
                        self.owned_claude_directory(dir)?
                    };
                    if !ok {
                        return Ok(false);
                    }
                }
                break;
            }
            cur = next;
        }
        let info = self.runtime.lstat_meta(path)?;
        Ok(info.is_file && self.own_uid(info.uid))
    }

    fn is_file(&self, path: &Path) -> Result<bool, ClaudeStoreError> {
        match self.owned_claude_file(path) {
            Ok(v) => Ok(v),
            Err(err) if is_absent_io_error(&err) => Ok(false),
            Err(err) => Err(ClaudeStoreError::io(path.to_string_lossy(), err)),
        }
    }

    fn folder_identity(&self, path: &str) -> String {
        let id = self
            .runtime
            .stat_meta(Path::new(path))
            .ok()
            .map(|m| m.file_id());
        claude_store_key(path, id, PathFlavor::Native)
    }

    fn known_claude_stores(&self, home: &str) -> Vec<String> {
        let mut siblings: Vec<String> = Vec::new();
        if let Ok(entries) = fs::read_dir(home) {
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type()
                    && ft.is_dir()
                    && let Some(name) = entry.file_name().to_str()
                    && name.to_ascii_lowercase().starts_with(".claude-")
                {
                    siblings.push(join_native(home, name));
                }
            }
            siblings.sort();
        }
        let mut stores: IndexMap<String, String> = IndexMap::new();
        let candidates = std::iter::once(self.default_claude_config_dir(home))
            .chain(std::iter::once(join_native(home, ".claude")))
            .chain(siblings);
        for store in candidates {
            let id = self
                .runtime
                .stat_meta(Path::new(&store))
                .ok()
                .map(|m| m.file_id());
            let key = claude_store_key(&store, id, PathFlavor::Native);
            stores.entry(key).or_insert(store);
        }
        stores.into_values().collect()
    }

    fn has_record_file(&self, home: &str, pid: i64) -> bool {
        for store in self.known_claude_stores(home) {
            let path = Path::new(&store)
                .join("sessions")
                .join(format!("{pid}.json"));
            match self.runtime.lstat_meta(&path) {
                Ok(_) => return true,
                Err(err) if is_absent_io_error(&err) => continue,
                Err(_) => return true,
            }
        }
        false
    }

    fn nearest_of<T>(rows: &[ProcessRow], claude: Vec<T>, get_pid: impl Fn(&T) -> i64) -> Vec<T> {
        let Some(first) = claude.first() else {
            return Vec::new();
        };
        let first_pid = get_pid(first);
        let below: HashSet<i64> = descendant_processes(rows, first_pid)
            .into_iter()
            .map(|e| e.pid)
            .collect();
        let mut out = Vec::new();
        for (idx, entry) in claude.into_iter().enumerate() {
            if idx == 0 || !below.contains(&get_pid(&entry)) {
                out.push(entry);
            }
        }
        out
    }

    fn windows_launched_claude(
        &self,
        entry: LaunchedProcess,
        rows: &[ProcessRow],
        home: &str,
    ) -> Vec<LaunchedProcess> {
        let inner: Vec<LaunchedProcess> = descendant_processes(rows, entry.pid)
            .into_iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    argv: Some(e.argv.clone()),
                    ..Default::default()
                })
            })
            .collect();
        let is_named = |c: &LaunchedProcess| {
            claude_attach_args(Some(&c.argv)).is_some() || self.has_record_file(home, c.pid)
        };
        if inner.is_empty() || is_named(&entry) {
            return vec![entry];
        }
        let holders: Vec<LaunchedProcess> = inner.into_iter().filter(is_named).collect();
        if holders.is_empty() {
            vec![entry]
        } else {
            Self::nearest_of(rows, holders, |e| e.pid)
        }
    }

    /// Finds the Claude process(es) running under a Windows pane's shell.
    pub fn windows_shell_claude(
        &self,
        shell_pid: i64,
        rows_override: Option<&[ProcessRow]>,
        home: Option<&str>,
    ) -> Option<Vec<LaunchedProcess>> {
        let owned_rows;
        let rows: &[ProcessRow] = match rows_override {
            Some(r) => r,
            None => {
                owned_rows = self.runtime.process_table();
                &owned_rows
            }
        };
        if rows.is_empty() {
            return None;
        }
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let claude_descendants: Vec<LaunchedProcess> = descendant_processes(rows, shell_pid)
            .into_iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    argv: Some(e.argv.clone()),
                    ..Default::default()
                })
            })
            .collect();
        let nearest = Self::nearest_of(rows, claude_descendants, |e| e.pid);
        let mut out = Vec::new();
        for entry in nearest {
            out.extend(self.windows_launched_claude(entry, rows, home_dir));
        }
        Some(out)
    }

    /// Returns the single Claude process in the foreground job below `pid`, or `None` if unreadable.
    pub fn job_claude(&self, pid: i64) -> Option<Vec<JobProcess>> {
        let job = self.runtime.job_processes_below(pid)?;
        let claude: Vec<JobProcess> = job
            .into_iter()
            .filter(|entry| {
                is_claude_process(&ProcessCandidate {
                    name: Some(entry.name.clone()),
                    argv0: entry.argv.first().cloned(),
                    argv: Some(entry.argv.clone()),
                })
            })
            .collect();
        if claude.len() == 1 {
            Some(claude)
        } else {
            Some(Vec::new())
        }
    }

    fn named_directory(&self, dir: Option<&str>) -> Option<String> {
        let dir = dir?;
        if !is_absolute_path(dir) {
            return None;
        }
        match self.runtime.stat_meta(Path::new(dir)) {
            Ok(m) if m.is_dir => Some(dir.to_string()),
            _ => None,
        }
    }

    fn override_source(&self, value: &str) -> ClaudeSource {
        if value.is_empty() {
            return ClaudeSource::Override {
                dir: String::new(),
                project: None,
            };
        }
        match self.named_directory(Some(value)) {
            Some(dir) => ClaudeSource::Override { dir, project: None },
            None => ClaudeSource::Unreadable,
        }
    }

    fn environ_source(&self, environ: &str, cwd: Option<&str>) -> SourceRead {
        let entries: Vec<String> = environ
            .split('\0')
            .filter(|e| !e.is_empty())
            .map(ToString::to_string)
            .collect();
        if entries.is_empty() {
            return SourceRead {
                source: ClaudeSource::Unreadable,
                legacy: None,
                home: None,
            };
        }
        let named: Vec<String> = entries
            .iter()
            .filter_map(|e| e.strip_prefix("CLAUDE_CONFIG_DIR="))
            .map(|dir| {
                if dir.is_empty() || is_absolute_path(dir) {
                    dir.to_string()
                } else if let Some(c) = cwd {
                    join_native(c, dir)
                } else {
                    dir.to_string()
                }
            })
            .collect();
        let legacy =
            self.named_directory(named.first().filter(|s| !s.is_empty()).map(String::as_str));
        if named.len() > 1 {
            return SourceRead {
                source: ClaudeSource::Unreadable,
                legacy,
                home: None,
            };
        }
        if let Some(override_val) = named.first()
            && !override_val.is_empty()
        {
            let mut source = self.override_source(override_val);
            let project = claude_project_dir_name(&entries);
            if let ClaudeSource::Override {
                project: ref mut p, ..
            } = source
                && project.is_some()
            {
                *p = project;
            }
            return SourceRead {
                source,
                legacy,
                home: None,
            };
        }
        let homes: Vec<&str> = entries
            .iter()
            .filter_map(|e| e.strip_prefix("HOME="))
            .collect();
        let home = if homes.len() == 1 && is_absolute_path(homes[0]) {
            Some(homes[0].to_string())
        } else {
            None
        };
        let source = if named.first().is_some_and(String::is_empty) {
            ClaudeSource::Override {
                dir: String::new(),
                project: None,
            }
        } else {
            ClaudeSource::Absent
        };
        SourceRead {
            source,
            legacy,
            home,
        }
    }

    fn record_state(
        &self,
        home: &str,
        pid: i64,
        store: &str,
        platform: &str,
        rows_override: Option<&[ProcessRow]>,
    ) -> RecordState {
        match self.claude_process_session_full(
            home,
            pid,
            Some(store),
            Some(platform),
            rows_override,
            UnreadablePolicy::Throw,
        ) {
            Ok(Some(_)) => RecordState::Holds,
            Ok(None) => RecordState::Absent,
            Err(_) => RecordState::Unknown,
        }
    }

    fn windows_process_store(
        &self,
        home: &str,
        pid: i64,
        rows_override: Option<&[ProcessRow]>,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let stores = self.known_claude_stores(home);
        let mut owners = Vec::new();
        let mut has_unknown = false;
        for store in stores {
            match self.record_state(home, pid, &store, "win32", rows_override) {
                RecordState::Holds => owners.push(store),
                RecordState::Unknown => has_unknown = true,
                RecordState::Absent => {}
            }
        }
        if owners.len() > 1 || has_unknown {
            return Err(ClaudeStoreError::AmbiguousStore { pid });
        }
        Ok(owners.into_iter().next())
    }

    /// Returns `true` if `dir` is the sole store holding a live PID record of `pid`.
    pub fn claude_record_only_in(
        &self,
        home: &str,
        pid: i64,
        dir: &str,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
    ) -> bool {
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        let wanted = self.folder_identity(dir);
        let mut stores: IndexMap<String, String> = IndexMap::new();
        stores.insert(wanted.clone(), dir.to_string());
        for store in self.known_claude_stores(home) {
            let key = self.folder_identity(&store);
            stores.entry(key).or_insert(store);
        }
        let mut holders = Vec::new();
        for (key, store) in stores {
            match self.record_state(home, pid, &store, plat, rows_override) {
                RecordState::Unknown => return false,
                RecordState::Holds => holders.push(key),
                RecordState::Absent => {}
            }
        }
        holders.len() == 1 && holders[0] == wanted
    }

    fn read_claude_source(
        &self,
        pid: i64,
        home: &str,
        platform: &str,
        rows_override: Option<&[ProcessRow]>,
    ) -> SourceRead {
        let unreadable = SourceRead {
            source: ClaudeSource::Unreadable,
            legacy: None,
            home: None,
        };
        match platform {
            "win32" => match self.windows_process_store(home, pid, rows_override) {
                Ok(Some(owner)) => {
                    let implicit = claude_store_key(&owner, None, PathFlavor::Native)
                        == claude_store_key(
                            &join_native(home, ".claude"),
                            None,
                            PathFlavor::Native,
                        );
                    let source = if implicit {
                        ClaudeSource::Store { dir: owner.clone() }
                    } else {
                        ClaudeSource::Override {
                            dir: owner.clone(),
                            project: None,
                        }
                    };
                    let legacy = self.named_directory(Some(&owner));
                    SourceRead {
                        source,
                        legacy,
                        home: None,
                    }
                }
                Ok(None) => unreadable,
                Err(ClaudeStoreError::AmbiguousStore { .. }) => SourceRead {
                    source: ClaudeSource::Ambiguous,
                    legacy: None,
                    home: None,
                },
                Err(_) => unreadable,
            },
            "linux" => {
                let proc_root = self.runtime.proc_root();
                let Ok(environ) = self.runtime.read_proc_environ(proc_root, pid) else {
                    return unreadable;
                };
                let cwd = self.runtime.read_proc_cwd(proc_root, pid).ok();
                self.environ_source(&environ, cwd.as_deref())
            }
            "darwin" => {
                let read = match self.runtime.darwin_environment(pid) {
                    Some(environ) => self.environ_source(&environ, None),
                    None => unreadable,
                };
                let ps_text = self.runtime.darwin_ps_env_line(pid).unwrap_or_default();
                let ps_dir = config_dir_in_ps_line(&ps_text);
                let legacy = self.named_directory(ps_dir.as_deref());
                SourceRead { legacy, ..read }
            }
            _ => unreadable,
        }
    }

    fn process_read(
        &self,
        pid: i64,
        argv: &[String],
        home: &str,
        platform: &str,
        rows_override: Option<&[ProcessRow]>,
    ) -> SourceRead {
        let key = format!("{pid}\0{}", argv.join("\0"));
        let now = self.runtime.now_ms();
        {
            let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(known) = guard.process_dirs.get(&key) {
                let ttl = if missed(&known.read) {
                    PROCESS_MISS_TTL_MS
                } else {
                    PROCESS_DIR_TTL_MS
                };
                if now - known.at < ttl {
                    return known.read.clone();
                }
            }
        }
        let read = self.read_claude_source(pid, home, platform, rows_override);
        let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        guard.process_dirs.shift_remove(&key);
        if platform == "win32" && missed(&read) {
            return read;
        }
        guard.process_dirs.insert(
            key,
            ProcessDirEntry {
                read: read.clone(),
                at: self.runtime.now_ms(),
            },
        );
        if guard.process_dirs.len() > 256 {
            guard.process_dirs.shift_remove_index(0);
        }
        read
    }

    /// Reads the [`ClaudeSource`] for a running Claude process (cached for 30s / 2s on miss).
    pub fn process_claude_source(
        &self,
        pid: i64,
        argv: &[String],
        home: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
    ) -> ClaudeSource {
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        self.process_read(pid, argv, home_dir, plat, rows_override)
            .source
    }

    /// Reads the store source inherited by a herdr-core terminal from its core process's environment.
    pub fn process_launch_source<E: EnvLookup + ?Sized>(
        &self,
        pid: i64,
        platform: Option<&str>,
        proc_dir: Option<&str>,
        env: &E,
    ) -> ClaudeSource {
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        if plat != "linux" && plat != "darwin" {
            return match env.get_var("CLAUDE_CONFIG_DIR") {
                None => ClaudeSource::Absent,
                Some(val) => self.override_source(&val),
            };
        }
        let proc_root = proc_dir.unwrap_or_else(|| self.runtime.proc_root());
        let environ = if plat == "linux" {
            self.runtime.read_proc_environ(proc_root, pid).ok()
        } else {
            self.runtime.darwin_environment(pid)
        };
        let Some(environ) = environ else {
            return ClaudeSource::Unreadable;
        };
        if environ.is_empty() {
            return ClaudeSource::Unreadable;
        }
        self.environ_source(&environ, None).source
    }

    /// Reads the store source inherited by a new herdr tab from the herdr server listening on `socket`.
    pub fn herdr_launch_source<E: EnvLookup + ?Sized>(
        &self,
        socket: &str,
        platform: Option<&str>,
        proc_dir: Option<&str>,
        env: &E,
    ) -> ClaudeSource {
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        if plat != "linux" {
            return match env.get_var("CLAUDE_CONFIG_DIR") {
                None => ClaudeSource::Absent,
                Some(val) => self.override_source(&val),
            };
        }
        let proc_root = proc_dir.unwrap_or_else(|| self.runtime.proc_root());
        let Ok(unix_table) = fs::read_to_string(Path::new(proc_root).join("net").join("unix"))
        else {
            return ClaudeSource::Unreadable;
        };
        let mut inodes: HashSet<String> = HashSet::new();
        for line in unix_table.split('\n').skip(1) {
            let fields = split_js_whitespace(trim_js(line));
            if fields.len() >= 8 && fields[3] == "00010000" && fields[7..].join(" ") == socket {
                inodes.insert(format!("socket:[{}]", fields[6]));
            }
        }
        if inodes.is_empty() {
            return ClaudeSource::Unreadable;
        }
        let cache_key = format!("{proc_root}\0{socket}");
        let mut sorted_inodes: Vec<String> = inodes.iter().cloned().collect();
        sorted_inodes.sort();
        let inode_key = sorted_inodes.join(",");
        {
            let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(known) = guard.launch_sources.get(&cache_key)
                && known.inodes == inode_key
            {
                return known.source.clone();
            }
        }
        let Ok(proc_entries) = fs::read_dir(proc_root) else {
            return ClaudeSource::Unreadable;
        };
        let mut sources: Vec<ClaudeSource> = Vec::new();
        for entry in proc_entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let fd_dir = Path::new(proc_root).join(name_str).join("fd");
            let Ok(fds) = fs::read_dir(&fd_dir) else {
                continue;
            };
            for fd in fds.flatten() {
                let Ok(target) = fs::read_link(fd.path()) else {
                    continue;
                };
                let target_str = target.to_string_lossy();
                if !inodes.contains(target_str.as_ref()) {
                    continue;
                }
                let environ =
                    fs::read_to_string(Path::new(proc_root).join(name_str).join("environ"))
                        .unwrap_or_default();
                sources.push(self.environ_source(&environ, None).source);
                break;
            }
        }
        let Some(first) = sources.first() else {
            return ClaudeSource::Unreadable;
        };
        if sources.iter().any(|s| s != first) {
            return ClaudeSource::Unreadable;
        }
        if *first != ClaudeSource::Unreadable {
            let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            guard.launch_sources.insert(
                cache_key,
                LaunchSourceEntry {
                    inodes: inode_key,
                    source: first.clone(),
                },
            );
        }
        first.clone()
    }

    /// Resolves the [`ClaudeSource`] for a pane's foreground processes (`None` when no Claude runs).
    pub fn pane_claude_source(
        &self,
        processes: &[PaneProcess],
        home: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
    ) -> Option<ClaudeSource> {
        let claude: Vec<&PaneProcess> = processes
            .iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    name: e.name.clone(),
                    argv0: e.argv0.clone(),
                    argv: e.argv.clone(),
                })
            })
            .collect();
        if claude.is_empty() {
            return None;
        }
        if claude.len() > 1 {
            return Some(ClaudeSource::Ambiguous);
        }
        let only = claude[0];
        let fallback_argv = vec![
            only.argv0
                .clone()
                .or_else(|| only.name.clone())
                .unwrap_or_default(),
        ];
        let argv = only.argv.as_deref().unwrap_or(&fallback_argv);
        Some(self.process_claude_source(only.pid, argv, home, platform, rows_override))
    }

    /// Resolves a [`ClaudeSource`] (or server default when `None`) into a [`ClaudeStoreInfo`].
    pub fn claude_store_of<E: EnvLookup + ?Sized>(
        &self,
        source: Option<&ClaudeSource>,
        home: Option<&str>,
        env: &E,
    ) -> Option<ClaudeStoreInfo> {
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let chosen: ClaudeSource = match source {
            Some(s) => s.clone(),
            None => match env.get_var("CLAUDE_CONFIG_DIR") {
                None => ClaudeSource::Absent,
                Some(val) => ClaudeSource::Override {
                    dir: val,
                    project: None,
                },
            },
        };
        let (dir, launch, how, project): (String, Option<ClaudeLaunchEnv>, &str, Option<String>) =
            match chosen {
                ClaudeSource::Override { dir, project } => {
                    let resolved = if dir.is_empty() {
                        join_native(home_dir, ".claude")
                    } else {
                        dir.clone()
                    };
                    let how = if dir.is_empty() { "empty" } else { "explicit" };
                    (
                        resolved,
                        Some(ClaudeLaunchEnv {
                            claude_config_dir: dir,
                        }),
                        how,
                        project,
                    )
                }
                ClaudeSource::Absent => (join_native(home_dir, ".claude"), None, "implicit", None),
                ClaudeSource::Store { dir } => (dir, None, "unknown", None),
                ClaudeSource::Unreadable | ClaudeSource::Ambiguous => return None,
            };
        let id = self
            .runtime
            .stat_meta(Path::new(&dir))
            .ok()
            .map(|m| m.file_id());
        let identity = claude_store_key(&dir, id, PathFlavor::Native);
        let key_hash = sha256_hex(format!("{how}\0{identity}").as_bytes());
        let place_hash = sha256_hex(format!("place\0{identity}").as_bytes());
        Some(ClaudeStoreInfo {
            dir,
            env: launch,
            key: key_hash[..24].to_string(),
            place: place_hash[..24].to_string(),
            chosen: how != "unknown",
            project,
        })
    }

    /// Resolves the config directory for a Claude process, throwing `AmbiguousStore` on conflict.
    pub fn process_claude_config_dir(
        &self,
        pid: i64,
        argv: &[String],
        home: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        let read = self.process_read(pid, argv, home_dir, plat, rows_override);
        if read.source == ClaudeSource::Ambiguous {
            return Err(ClaudeStoreError::AmbiguousStore { pid });
        }
        if read.source == ClaudeSource::Absent {
            let pane_home_raw = read.home.as_deref().unwrap_or(home_dir);
            let pane_home = normalize_posix_path(pane_home_raw);
            let store = join_native(&pane_home, ".claude");
            let trusted = (|| -> io::Result<bool> {
                Ok(self.trusted_claude_home_ancestors(Path::new(&pane_home))?
                    && self.owned_claude_directory(Path::new(&pane_home))?
                    && self.owned_claude_store(Path::new(&store))?)
            })()
            .unwrap_or(false);
            if trusted {
                return Ok(Some(store));
            }
            return Ok(Some(self.default_claude_config_dir(home_dir)));
        }
        Ok(read.legacy)
    }

    /// Returns the `CLAUDE_CODE_PROJECT_DIR_NAME` for a Claude process, if any.
    pub fn process_claude_project_name(
        &self,
        pid: i64,
        argv: &[String],
        home: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
    ) -> Option<String> {
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        match self
            .process_read(pid, argv, home_dir, plat, rows_override)
            .source
        {
            ClaudeSource::Override { project, .. } => project,
            _ => None,
        }
    }

    fn same_uid_hinted_child(&self, proc_dir: &str, pid: i64, hinted_pids: &HashSet<i64>) -> bool {
        let Some(uid) = self.runtime.current_uid() else {
            return false;
        };
        if hinted_pids.is_empty() {
            return false;
        }
        let Ok(status) = self.runtime.read_proc_status(proc_dir, pid) else {
            return false;
        };
        let mut ppid_val: Option<i64> = None;
        let mut uid_fields: Option<Vec<u32>> = None;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                let trimmed = rest.trim_matches([' ', '\t']);
                if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    ppid_val = trimmed.parse::<i64>().ok();
                }
            } else if let Some(rest) = line.strip_prefix("Uid:") {
                let fields: Vec<&str> = rest.split([' ', '\t']).filter(|s| !s.is_empty()).collect();
                if fields.len() == 4 && fields.iter().all(|f| f.bytes().all(|b| b.is_ascii_digit()))
                {
                    let parsed: Option<Vec<u32>> =
                        fields.iter().map(|f| f.parse::<u32>().ok()).collect();
                    uid_fields = parsed;
                }
            }
        }
        match (ppid_val, uid_fields) {
            (Some(ppid), Some(uids)) => {
                hinted_pids.contains(&ppid) && uids.iter().all(|&u| u == uid)
            }
            _ => false,
        }
    }

    /// Reads the store of a Claude process wrapped by a sandbox carrying `HERDR_AGENT=claude` (Linux only).
    pub fn hinted_claude_source(
        &self,
        pids: &[Option<i64>],
        options: &HintedSourceOptions,
    ) -> Result<Option<HintedSource>, ClaudeStoreError> {
        if self.runtime.platform() != "linux" {
            return Ok(None);
        }
        let mut reads: Vec<(i64, SourceRead)> = Vec::new();
        let mut unread: Vec<i64> = Vec::new();
        for &pid_opt in pids {
            let Some(pid) = pid_opt else { continue };
            let environ = self
                .runtime
                .read_proc_environ(&options.proc_dir, pid)
                .unwrap_or_default();
            if environ.is_empty() {
                if self.runtime.process_alive(pid) {
                    unread.push(pid);
                }
                continue;
            }
            if !environ.split('\0').any(|e| e == "HERDR_AGENT=claude") {
                continue;
            }
            let exe_raw = self
                .runtime
                .read_proc_exe(&options.proc_dir, pid)
                .unwrap_or_default();
            let executable = exe_raw.strip_suffix(" (deleted)").unwrap_or(&exe_raw);
            if is_claude_executable(executable) || is_versioned_claude_path(executable) {
                continue;
            }
            if is_node_executable(executable) {
                let cmdline = self
                    .runtime
                    .read_proc_cmdline(&options.proc_dir, pid)
                    .unwrap_or_default();
                let script = cmdline.split('\0').nth(1).unwrap_or("");
                if is_claude_cli_script(script) {
                    continue;
                }
            }
            reads.push((pid, self.environ_source(&environ, None)));
        }
        if !unread.is_empty() && (options.require_readable || !reads.is_empty()) {
            let hinted_pids: HashSet<i64> = reads.iter().map(|(pid, _)| *pid).collect();
            for pid in unread {
                if !self.same_uid_hinted_child(&options.proc_dir, pid, &hinted_pids) {
                    return Err(ClaudeStoreError::AmbiguousStore { pid });
                }
            }
        }
        let Some((_, first)) = reads.first() else {
            return Ok(None);
        };
        if let Some((pid, _)) = reads
            .iter()
            .find(|(_, r)| r.source == ClaudeSource::Unreadable || r != first)
        {
            return Err(ClaudeStoreError::AmbiguousStore { pid: *pid });
        }
        Ok(Some(HintedSource {
            source: first.source.clone(),
            legacy: first.legacy.clone(),
            home: first.home.clone(),
            pids: reads.into_iter().map(|(pid, _)| pid).collect(),
        }))
    }

    /// Convenience wrapper returning the legacy config dir from [`Self::hinted_claude_source`].
    pub fn hinted_claude_config_dir(
        &self,
        pids: &[Option<i64>],
        proc_dir: Option<&str>,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let opts = HintedSourceOptions {
            proc_dir: proc_dir
                .unwrap_or_else(|| self.runtime.proc_root())
                .to_string(),
            require_readable: true,
        };
        Ok(self
            .hinted_claude_source(pids, &opts)?
            .and_then(|h| h.legacy))
    }

    fn read_small_file(&self, path: &Path, max: usize) -> io::Result<Option<String>> {
        let perm_err =
            || io::Error::new(io::ErrorKind::PermissionDenied, "Unverified Claude record");
        if !self.owned_claude_file(path)? {
            return Err(perm_err());
        }
        let mut file = self.runtime.open_no_follow_nonblock(path)?;
        let meta = file_meta_from_handle(&file)?;
        if !meta.is_file || !self.own_uid(file_uid(&file)) {
            return Err(perm_err());
        }
        let mut buf = vec![0u8; max + 1];
        let mut length = 0usize;
        loop {
            let n = file.read(&mut buf[length..])?;
            if n == 0 {
                break;
            }
            length += n;
            if length == buf.len() {
                return Ok(None);
            }
        }
        Ok(Some(String::from_utf8_lossy(&buf[..length]).into_owned()))
    }

    fn read_claude_file_tail(&self, path: &Path, max: usize) -> io::Result<String> {
        let perm_err =
            || io::Error::new(io::ErrorKind::PermissionDenied, "Unverified Claude record");
        if !self.owned_claude_file(path)? {
            return Err(perm_err());
        }
        let mut file = self.runtime.open_no_follow_nonblock(path)?;
        let meta = file_meta_from_handle(&file)?;
        if !meta.is_file || !self.own_uid(file_uid(&file)) {
            return Err(perm_err());
        }
        let start = meta.size.saturating_sub(max as u64);
        let to_read = (meta.size - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; to_read];
        let mut length = 0usize;
        while length < buf.len() {
            let n = file.read(&mut buf[length..])?;
            if n == 0 {
                break;
            }
            length += n;
        }
        let text = String::from_utf8_lossy(&buf[..length]);
        if start == 0 {
            Ok(format!("\n{text}"))
        } else {
            Ok(text.into_owned())
        }
    }

    fn transcript_tail(&self, path: &Path) -> Option<(String, String)> {
        if !self.owned_claude_file(path).ok()? {
            return None;
        }
        let mut file = self.runtime.open_no_follow_nonblock(path).ok()?;
        let meta = file_meta_from_handle(&file).ok()?;
        if !meta.is_file || !self.own_uid(meta.uid) {
            return None;
        }
        let start = meta.size.saturating_sub(CONTINUED_TAIL_BYTES as u64);
        let to_read = (meta.size - start) as usize;
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = vec![0u8; to_read];
        let mut length = 0usize;
        while length < buf.len() {
            let n = file.read(&mut buf[length..]).ok()?;
            if n == 0 {
                break;
            }
            length += n;
        }
        let text = String::from_utf8_lossy(&buf[..length]).into_owned();
        let sliced = if start > 0 {
            match text.find('\n') {
                Some(idx) => text[idx + 1..].to_string(),
                None => text,
            }
        } else {
            text
        };
        Some((sliced, format!("{}:{}", meta.dev, meta.ino)))
    }

    fn continued_in_session(&self, path: &Path) -> (Option<String>, Option<String>) {
        let Some((text, identity)) = self.transcript_tail(path) else {
            return (None, None);
        };
        let mut continued: Option<String> = None;
        for line in text.split('\n') {
            if is_js_blank(line) {
                continue;
            }
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
                match map.get("type").and_then(Value::as_str) {
                    Some("user") | Some("assistant") => continued = None,
                    Some("continued-in") => {
                        if let Some(id) = map.get("continuedInSessionId").and_then(Value::as_str)
                            && is_session_id(id)
                        {
                            continued = Some(id.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        (continued, Some(identity))
    }

    fn background_job_transcript(&self, path: &Path, config_dir: &str) -> Option<String> {
        let (text, _) = self.transcript_tail(path)?;
        let bg_re = Regex::new(r"running in the background \(([0-9a-f]{8})\)").ok()?;
        let mut pending: Option<String> = None;
        let mut id: Option<String> = None;
        for line in text.split('\n') {
            let record_type = serde_json::from_str::<Value>(line).ok().and_then(|v| {
                v.get("type")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            });
            if record_type.as_deref() == Some("continued-in") {
                id = pending.take();
            } else if let Some(cap) = bg_re.captures_iter(line).last()
                && let Some(m) = cap.get(1)
            {
                pending = Some(m.as_str().to_string());
            }
        }
        let id = id?;
        let dir = path.parent()?;
        let entries = fs::read_dir(dir).ok()?;
        let prefix = format!("{id}-");
        let mut matches: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(&prefix)
                && name.ends_with(".jsonl")
            {
                matches.push(name.to_string());
            }
        }
        if matches.len() != 1 {
            return None;
        }
        let job = dir.join(&matches[0]).to_string_lossy().into_owned();
        let state_path = Path::new(config_dir)
            .join("jobs")
            .join(&id)
            .join("state.json");
        match self.read_small_file(&state_path, MAX_JOB_STATE_BYTES) {
            Ok(None) => return None,
            Ok(Some(raw)) => {
                if let Ok(Value::Object(state)) = serde_json::from_str::<Value>(&raw)
                    && let Some(link_scan) = state.get("linkScanPath").and_then(Value::as_str)
                    && link_scan != job
                {
                    return None;
                }
            }
            Err(err) if is_absent_io_error(&err) => {}
            Err(_) => return None,
        }
        if self.is_file(Path::new(&job)).ok() == Some(true) {
            Some(job)
        } else {
            None
        }
    }

    fn branched_from(&self, path: &Path) -> Option<String> {
        if !self.owned_claude_file(path).ok()? {
            return None;
        }
        let mut file = self.runtime.open_no_follow_nonblock(path).ok()?;
        let info = file_meta_from_handle(&file).ok()?;
        if !info.is_file || !self.own_uid(info.uid) {
            return None;
        }
        let path_str = path.to_string_lossy().into_owned();
        let cached = {
            let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            guard.branch_parents.get(&path_str).cloned()
        };
        if let Some(known) = cached
            && known.dev == info.dev
            && known.ino == info.ino
            && info.size >= known.length as u64
        {
            let mut head = vec![0u8; known.length];
            if file.seek(SeekFrom::Start(0)).is_ok() {
                let mut read = 0usize;
                while read < head.len() {
                    match file.read(&mut head[read..]) {
                        Ok(0) => break,
                        Ok(n) => read += n,
                        Err(_) => break,
                    }
                }
                if read == head.len() && sha256_hex(&head) == known.digest {
                    return known.parent;
                }
            }
        }
        let to_read = usize::try_from(info.size)
            .unwrap_or(BRANCH_HEAD_BYTES)
            .min(BRANCH_HEAD_BYTES);
        let mut bytes = vec![0u8; to_read];
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut length = 0usize;
        while length < bytes.len() {
            let n = file.read(&mut bytes[length..]).ok()?;
            if n == 0 {
                break;
            }
            length += n;
        }
        let own = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".jsonl"))
            .unwrap_or("");
        let mut end = 0usize;
        while let Some(rel_nl) = bytes[end..length].iter().position(|&b| b == b'\n') {
            let next = end + rel_nl;
            let line = String::from_utf8_lossy(&bytes[end..next]);
            if !is_js_blank(&line) {
                let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(&line) else {
                    return None;
                };
                let entry_type = entry.get("type").and_then(Value::as_str);
                if entry_type == Some("user") || entry_type == Some("assistant") {
                    let parent = entry
                        .get("forkedFrom")
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("sessionId"))
                        .and_then(Value::as_str);
                    let session_ok = entry.get("sessionId").and_then(Value::as_str) == Some(own);
                    let answer = if session_ok {
                        parent.filter(|p| is_session_id(p)).map(ToString::to_string)
                    } else {
                        None
                    };
                    let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.branch_parents.len() >= MAX_BRANCH_PARENTS {
                        guard.branch_parents.shift_remove_index(0);
                    }
                    guard.branch_parents.insert(
                        path_str,
                        BranchParentEntry {
                            dev: info.dev,
                            ino: info.ino,
                            length: next + 1,
                            digest: sha256_hex(&bytes[..next + 1]),
                            parent: answer.clone(),
                        },
                    );
                    return answer;
                }
            }
            end = next + 1;
        }
        None
    }

    fn last_entrypoint(&self, path: &Path) -> Option<String> {
        if !self.owned_claude_file(path).ok()? {
            return None;
        }
        let mut file = self.runtime.open_no_follow_nonblock(path).ok()?;
        let info = file_meta_from_handle(&file).ok()?;
        if !info.is_file || !self.own_uid(info.uid) {
            return None;
        }
        let length = usize::try_from(info.size)
            .unwrap_or(ENTRYPOINT_TAIL_BYTES)
            .min(ENTRYPOINT_TAIL_BYTES);
        let start = info.size.saturating_sub(length as u64);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = vec![0u8; length];
        let mut read = 0usize;
        while read < length {
            let n = file.read(&mut bytes[read..]).ok()?;
            if n == 0 {
                break;
            }
            read += n;
        }
        let text = String::from_utf8_lossy(&bytes[..read]);
        for raw_line in text.split('\n').rev() {
            let line = trim_js(raw_line);
            if line.is_empty() {
                continue;
            }
            if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line)
                && let Some(ep) = entry.get("entrypoint").and_then(Value::as_str)
            {
                return Some(ep.to_string());
            }
        }
        None
    }

    fn print_mode_transcript(&self, path: &Path) -> bool {
        self.last_entrypoint(path)
            .is_some_and(|ep| ep.starts_with("sdk"))
    }

    /// Reads a Claude process's live PID record from `<configDir>/sessions/<pid>.json`.
    #[allow(clippy::too_many_arguments)]
    pub fn claude_process_record(
        &self,
        home: &str,
        pid: i64,
        config_dir: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
        unreadable: UnreadablePolicy,
        kind: RecordKind,
    ) -> Result<Option<ProcessRecord>, ClaudeStoreError> {
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        if !matches!(plat, "linux" | "darwin" | "win32") || pid <= 0 {
            return Ok(None);
        }
        let owned_dir;
        let cfg = match config_dir {
            Some(d) => d,
            None => {
                owned_dir = join_native(home, ".claude");
                &owned_dir
            }
        };
        let path = Path::new(cfg).join("sessions").join(format!("{pid}.json"));
        let path_str = path.to_string_lossy().into_owned();
        let text = match self.read_small_file(&path, PID_RECORD_MAX_BYTES) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(None),
            Err(err) => {
                if unreadable == UnreadablePolicy::Throw && !is_absent_io_error(&err) {
                    return Err(ClaudeStoreError::UnreadableRecord {
                        path: path_str,
                        detail: err.to_string(),
                    });
                }
                if is_soft_record_io_error(&err) {
                    return Ok(None);
                }
                return Err(ClaudeStoreError::io(path_str, err));
            }
        };
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&text) else {
            return Ok(None);
        };
        let rec_pid = record.get("pid").and_then(Value::as_i64);
        let rec_kind = record.get("kind").and_then(Value::as_str);
        let session_id = record.get("sessionId").and_then(Value::as_str);
        let proc_start = record.get("procStart").and_then(Value::as_str);
        let (Some(rec_pid), Some(rec_kind), Some(session_id), Some(proc_start)) =
            (rec_pid, rec_kind, session_id, proc_start)
        else {
            return Ok(None);
        };
        if rec_pid != pid || rec_kind != kind.as_str() || !is_session_id(session_id) {
            return Ok(None);
        }
        match plat {
            "linux" => {
                if proc_start.is_empty() || !proc_start.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(None);
                }
                let stat_text = match self.runtime.read_proc_stat(self.runtime.proc_root(), pid) {
                    Ok(s) => s,
                    Err(err) if is_soft_record_io_error(&err) => return Ok(None),
                    Err(err) => {
                        return Err(ClaudeStoreError::io(format!("/proc/{pid}/stat"), err));
                    }
                };
                let Some(close) = stat_text.rfind(") ") else {
                    return Ok(None);
                };
                let fields: Vec<&str> = stat_text[close + 2..].split(' ').collect();
                if fields.get(19).copied() != Some(proc_start) {
                    return Ok(None);
                }
            }
            "win32" => {
                let Some(started) = file_time_ms(proc_start) else {
                    return Ok(None);
                };
                let owned_rows;
                let rows: &[ProcessRow] = match rows_override {
                    Some(r) => r,
                    None => {
                        owned_rows = self.runtime.process_table();
                        &owned_rows
                    }
                };
                let found_start = rows.iter().find(|r| r.pid == pid).and_then(|r| r.started);
                if found_start != Some(started) {
                    return Ok(None);
                }
            }
            "darwin" => {
                let actual = self.runtime.darwin_process_start(pid);
                if actual.as_deref() != Some(collapse_js_whitespace(proc_start).as_str()) {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
        let waiting_for = if record.get("status").and_then(Value::as_str) == Some("waiting") {
            record
                .get("waitingFor")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        } else {
            None
        };
        let job_id = record
            .get("jobId")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(Some(ProcessRecord {
            session_id: session_id.to_string(),
            waiting_for,
            job_id,
        }))
    }

    /// Reads the live session UUID from a Claude process's PID record.
    pub fn claude_process_session_full(
        &self,
        home: &str,
        pid: i64,
        config_dir: Option<&str>,
        platform: Option<&str>,
        rows_override: Option<&[ProcessRow]>,
        unreadable: UnreadablePolicy,
    ) -> Result<Option<String>, ClaudeStoreError> {
        Ok(self
            .claude_process_record(
                home,
                pid,
                config_dir,
                platform,
                rows_override,
                unreadable,
                RecordKind::Interactive,
            )?
            .map(|r| r.session_id))
    }

    /// Convenience wrapper for `claude_process_session_full` with `UnreadablePolicy::None`.
    pub fn claude_process_session(
        &self,
        home: &str,
        pid: i64,
        config_dir: Option<&str>,
    ) -> Result<Option<String>, ClaudeStoreError> {
        self.claude_process_session_full(home, pid, config_dir, None, None, UnreadablePolicy::None)
    }

    fn read_job_state(&self, jobs_dir: &Path, id: &str) -> Result<JobState, ClaudeStoreError> {
        let path = jobs_dir.join(id).join("state.json");
        match self.read_small_file(&path, MAX_JOB_STATE_BYTES) {
            Ok(None) => Ok(JobState::Unreadable),
            Ok(Some(raw)) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(map)) => Ok(JobState::Valid(map)),
                Ok(_) => Ok(JobState::Invalid),
                Err(_) => Ok(JobState::Unreadable),
            },
            Err(err) if is_absent_io_error(&err) => Ok(JobState::Absent),
            Err(err) if is_unreadable_job_state_io_error(&err) => Ok(JobState::Unreadable),
            Err(err) => Err(ClaudeStoreError::io(path.to_string_lossy(), err)),
        }
    }

    fn find_attached_job(
        &self,
        config_dir: &str,
        attach: &ClaudeAttach,
        started: i64,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let jobs = Path::new(config_dir).join("jobs");
        let entries = match fs::read_dir(&jobs) {
            Ok(rd) => rd,
            Err(err) if is_unreadable_job_state_io_error(&err) => return Ok(None),
            Err(err) => return Err(ClaudeStoreError::io(jobs.to_string_lossy(), err)),
        };
        let mut all_entries: Vec<(String, bool)> = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
                all_entries.push((name.to_string(), is_dir));
            }
        }
        let prefixed: Vec<String> = all_entries
            .iter()
            .filter(|(name, _)| is_job_id(name) && name.starts_with(&attach.r#ref))
            .map(|(name, _)| name.clone())
            .collect();
        if !prefixed.is_empty() {
            let mut older = Vec::new();
            for id in prefixed {
                let state = self.read_job_state(&jobs, &id)?;
                if !made_after(&state, started) {
                    older.push(id);
                }
            }
            return Ok(if older.len() == 1 {
                Some(older.remove(0))
            } else {
                None
            });
        }
        let text = trim_js(&attach.r#ref).to_lowercase();
        if !attach.by_name || text.is_empty() || is_job_id_start(&text) {
            return Ok(None);
        }
        let dir_ids: Vec<String> = all_entries
            .into_iter()
            .filter(|(name, is_dir)| *is_dir && is_job_id(name))
            .map(|(name, _)| name)
            .collect();
        let mut states: Vec<(String, JobState)> = Vec::with_capacity(dir_ids.len());
        for id in dir_ids {
            let state = self.read_job_state(&jobs, &id)?;
            states.push((id, state));
        }
        if states
            .iter()
            .any(|(_, s)| matches!(s, JobState::Unreadable))
        {
            return Ok(None);
        }
        let mut open: Vec<(String, u8)> = Vec::new();
        for (id, state) in states {
            if let JobState::Valid(ref map) = state
                && loads_as_job(map)
                && !made_after(&state, started)
            {
                let rank = name_rank(map, &text);
                if rank > 0 {
                    let over = job_over(map);
                    if rank != 1 || !over {
                        open.push((id, rank));
                    }
                }
            }
        }
        if open.len() == 1 && open[0].1 >= 2 {
            Ok(Some(open.remove(0).0))
        } else {
            Ok(None)
        }
    }

    /// Resolves the job ID a `claude attach` client opened, using injectable `started_before` and `alive`.
    pub fn claude_attached_job_with<S, A>(
        &self,
        config_dir: &str,
        pid: i64,
        attach: &ClaudeAttach,
        mut started_before: S,
        mut alive: A,
    ) -> Result<Option<String>, ClaudeStoreError>
    where
        S: FnMut(i64) -> Option<i64>,
        A: FnMut(i64) -> bool,
    {
        if is_job_id(&attach.r#ref) {
            return Ok(Some(attach.r#ref.clone()));
        }
        let Some(started) = started_before(pid) else {
            return Ok(None);
        };
        let key = format!("{config_dir}\0{pid}\0{}\0{}", attach.by_name, attach.r#ref);
        let now = self.runtime.now_ms();
        let snapshot: Option<Vec<(String, AttachedJobEntry)>> = {
            let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(known) = guard.attached_jobs.get(&key)
                && (known.started - started).abs() <= SAME_START_MS
                && (known.job.is_some() || now - known.at < ATTACH_MISS_MS)
            {
                return Ok(known.job.clone());
            }
            if !guard.attached_jobs.contains_key(&key)
                && guard.attached_jobs.len() >= MAX_ATTACHED_JOBS
            {
                Some(
                    guard
                        .attached_jobs
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                )
            } else {
                None
            }
        };
        if let Some(entries) = snapshot {
            for (other, entry) in entries {
                let mut gone = !alive(entry.pid);
                if !gone && let Some(now_start) = started_before(entry.pid) {
                    gone = (now_start - entry.started).abs() > SAME_START_MS;
                }
                if gone {
                    let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.attached_jobs.get(&other) == Some(&entry) {
                        guard.attached_jobs.remove(&other);
                    }
                }
            }
            let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
            if guard.attached_jobs.len() >= MAX_ATTACHED_JOBS {
                return Ok(None);
            }
        }
        let job = self.find_attached_job(config_dir, attach, started)?;
        let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        guard.attached_jobs.insert(
            key,
            AttachedJobEntry {
                pid,
                started,
                job: job.clone(),
                at: self.runtime.now_ms(),
            },
        );
        Ok(job)
    }

    /// Resolves the job ID a `claude attach` client opened using the runtime's process probes.
    pub fn claude_attached_job(
        &self,
        config_dir: &str,
        pid: i64,
        attach: &ClaudeAttach,
    ) -> Result<Option<String>, ClaudeStoreError> {
        self.claude_attached_job_with(
            config_dir,
            pid,
            attach,
            |p| self.runtime.process_start_upper_bound(p),
            |p| self.runtime.process_alive(p),
        )
    }

    /// Reads the current session UUID of a background job from `<configDir>/jobs/<job>/state.json`.
    pub fn claude_job_session(
        &self,
        config_dir: &str,
        job: &str,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let path = Path::new(config_dir)
            .join("jobs")
            .join(job)
            .join("state.json");
        let raw = match self.read_small_file(&path, MAX_JOB_STATE_BYTES) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(None),
            Err(err) if is_unreadable_job_state_io_error(&err) => return Ok(None),
            Err(err) => return Err(ClaudeStoreError::io(path.to_string_lossy(), err)),
        };
        let Ok(Value::Object(state)) = serde_json::from_str::<Value>(&raw) else {
            return Ok(None);
        };
        let session = match state.get("resumeSessionId") {
            Some(v) if !v.is_null() => Some(v),
            _ => state.get("sessionId"),
        };
        if let Some(s) = session.and_then(Value::as_str)
            && is_session_id(s)
        {
            Ok(Some(s.to_string()))
        } else {
            Ok(None)
        }
    }

    fn in_background_session(&self, pid: i64, platform: &str) -> Option<bool> {
        let environ = match platform {
            "linux" => self
                .runtime
                .read_proc_environ(self.runtime.proc_root(), pid)
                .ok(),
            "darwin" => self.runtime.darwin_environment(pid),
            _ => None,
        }?;
        let entries: Vec<&str> = environ.split('\0').filter(|e| !e.is_empty()).collect();
        if entries.is_empty() {
            return None;
        }
        let kinds: Vec<&str> = entries
            .into_iter()
            .filter(|e| e.starts_with("CLAUDE_CODE_SESSION_KIND="))
            .collect();
        if kinds.len() > 1 {
            None
        } else {
            Some(kinds.first().copied() == Some("CLAUDE_CODE_SESSION_KIND=bg"))
        }
    }

    fn attach_client_job(
        &self,
        config_dir: &str,
        pid: i64,
        argv: Option<&[String]>,
        platform: &str,
    ) -> Result<Option<Option<String>>, ClaudeStoreError> {
        let Some(attach) = claude_attach_args(argv) else {
            return Ok(None);
        };
        if attach.behind_options {
            match self.in_background_session(pid, platform) {
                Some(true) => return Ok(None),
                None => return Ok(Some(None)),
                Some(false) => {}
            }
        }
        Ok(Some(self.claude_attached_job(config_dir, pid, &attach)?))
    }

    /// Returns `Some(AttachSession)` when the process is a `claude attach` client, or `None` otherwise.
    pub fn claude_attach_session(
        &self,
        config_dir: &str,
        pid: i64,
        argv: Option<&[String]>,
        platform: Option<&str>,
    ) -> Result<Option<AttachSession>, ClaudeStoreError> {
        let plat = platform.unwrap_or_else(|| self.runtime.platform());
        let Some(job_opt) = self.attach_client_job(config_dir, pid, argv, plat)? else {
            return Ok(None);
        };
        let session = match job_opt {
            Some(job) => self.claude_job_session(config_dir, &job)?,
            None => None,
        };
        Ok(Some(AttachSession { session }))
    }

    /// Returns the session UUID named by the pane's single foreground Claude process (or attach job).
    pub fn claude_foreground_session(
        &self,
        processes: &[PaneProcess],
        home: Option<&str>,
    ) -> Option<String> {
        let claude: Vec<&PaneProcess> = processes
            .iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    name: e.name.clone(),
                    argv0: e.argv0.clone(),
                    argv: e.argv.clone(),
                })
            })
            .collect();
        if claude.len() != 1 {
            return None;
        }
        let only = claude[0];
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let fallback_argv = vec![
            only.argv0
                .clone()
                .or_else(|| only.name.clone())
                .unwrap_or_default(),
        ];
        let argv = only.argv.as_deref().unwrap_or(&fallback_argv);
        let dir = match self.process_claude_config_dir(only.pid, argv, Some(home_dir), None, None) {
            Ok(Some(d)) if !d.is_empty() => d,
            Ok(_) => self.default_claude_config_dir(home_dir),
            Err(_) => return None,
        };
        match self.claude_attach_session(&dir, only.pid, only.argv.as_deref(), None) {
            Ok(Some(attach)) => attach.session,
            Ok(None) => self
                .claude_process_session(home_dir, only.pid, Some(&dir))
                .ok()
                .flatten(),
            Err(_) => None,
        }
    }

    /// Returns what the pane's single Claude process reports waiting on in its PID record.
    pub fn claude_foreground_waiting(
        &self,
        processes: &[PaneProcess],
        home: Option<&str>,
    ) -> Option<String> {
        let claude: Vec<&PaneProcess> = processes
            .iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    name: e.name.clone(),
                    argv0: e.argv0.clone(),
                    argv: e.argv.clone(),
                })
            })
            .collect();
        if claude.len() != 1 {
            return None;
        }
        let only = claude[0];
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let fallback_argv = vec![
            only.argv0
                .clone()
                .or_else(|| only.name.clone())
                .unwrap_or_default(),
        ];
        let argv = only.argv.as_deref().unwrap_or(&fallback_argv);
        let dir = match self.process_claude_config_dir(only.pid, argv, Some(home_dir), None, None) {
            Ok(Some(d)) if !d.is_empty() => d,
            Ok(_) => self.default_claude_config_dir(home_dir),
            Err(_) => return None,
        };
        let plat = self.runtime.platform();
        let attach = self
            .attach_client_job(&dir, only.pid, only.argv.as_deref(), plat)
            .ok()?;
        let Some(job_opt) = attach else {
            return self
                .claude_process_record(
                    home_dir,
                    only.pid,
                    Some(&dir),
                    None,
                    None,
                    UnreadablePolicy::None,
                    RecordKind::Interactive,
                )
                .ok()
                .flatten()
                .and_then(|r| r.waiting_for);
        };
        let job = job_opt?;
        let entries = fs::read_dir(Path::new(&dir).join("sessions")).ok()?;
        let mut workers: Vec<ProcessRecord> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(stem) = name_str.strip_suffix(".json") else {
                continue;
            };
            if stem.is_empty() || stem.starts_with('0') || !stem.bytes().all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let Ok(worker_pid) = stem.parse::<i64>() else {
                continue;
            };
            if let Ok(Some(rec)) = self.claude_process_record(
                home_dir,
                worker_pid,
                Some(&dir),
                Some(plat),
                None,
                UnreadablePolicy::None,
                RecordKind::Bg,
            ) && rec.job_id.as_deref() == Some(job.as_str())
            {
                workers.push(rec);
            }
        }
        if workers.len() == 1 {
            workers.remove(0).waiting_for
        } else {
            None
        }
    }

    /// Checks whether a folded paste in Claude's input box is `sent` restored after a stopped turn.
    pub fn claude_restored_paste(
        &self,
        processes: &[PaneProcess],
        box_text: &str,
        sent: &str,
        home: Option<&str>,
    ) -> bool {
        let stripped_prompt = box_text.strip_prefix('❯').unwrap_or(box_text);
        let compact = strip_js_whitespace(stripped_prompt);
        let Some((shown_num, shown_suffix)) = parse_pasted_placeholder(&compact) else {
            return false;
        };
        let claude: Vec<&PaneProcess> = processes
            .iter()
            .filter(|e| {
                is_claude_process(&ProcessCandidate {
                    name: e.name.clone(),
                    argv0: e.argv0.clone(),
                    argv: e.argv.clone(),
                })
            })
            .collect();
        if claude.len() != 1 {
            return false;
        }
        let number = shown_num.saturating_sub(1);
        if shown_num == 0 {
            return false;
        }
        let only = claude[0];
        let owned_home;
        let home_dir = match home {
            Some(h) => h,
            None => {
                owned_home = self.runtime.default_home();
                &owned_home
            }
        };
        let fallback_argv = vec![
            only.argv0
                .clone()
                .or_else(|| only.name.clone())
                .unwrap_or_default(),
        ];
        let argv = only.argv.as_deref().unwrap_or(&fallback_argv);
        let dir = match self.process_claude_config_dir(only.pid, argv, Some(home_dir), None, None) {
            Ok(Some(d)) if !d.is_empty() => d,
            Ok(_) => self.default_claude_config_dir(home_dir),
            Err(_) => return false,
        };
        let Ok(Some(session)) = self.claude_process_session(home_dir, only.pid, Some(&dir)) else {
            return false;
        };
        let Ok(history_tail) =
            self.read_claude_file_tail(&Path::new(&dir).join("history.jsonl"), HISTORY_TAIL_BYTES)
        else {
            return false;
        };
        let lines: Vec<&str> = history_tail.split('\n').collect();
        let mut last: Option<serde_json::Map<String, Value>> = None;
        for index in (1..lines.len()).rev() {
            if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(lines[index])
                && entry.get("sessionId").and_then(Value::as_str) == Some(session.as_str())
            {
                last = Some(entry);
                break;
            }
        }
        let Some(last) = last else {
            return false;
        };
        let Some(display) = last.get("display").and_then(Value::as_str) else {
            return false;
        };
        if strip_js_whitespace(display) != format!("[Pastedtext#{number}{shown_suffix}]") {
            return false;
        }
        let pastes: Vec<&Value> = match last.get("pastedContents") {
            Some(Value::Object(map)) => map.values().collect(),
            _ => Vec::new(),
        };
        if pastes.len() != 1 {
            return false;
        }
        let Some(paste) = pastes[0].as_object() else {
            return false;
        };
        if paste.get("id").and_then(Value::as_u64) != Some(number)
            || paste.get("type").and_then(Value::as_str) != Some("text")
        {
            return false;
        }
        let content: Option<String> = if let Some(c) = paste.get("content").and_then(Value::as_str)
        {
            Some(c.to_string())
        } else if let Some(hash) = paste.get("contentHash").and_then(Value::as_str)
            && (8..=128).contains(&hash.len())
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            let cache_path = Path::new(&dir)
                .join("paste-cache")
                .join(format!("{hash}.txt"));
            self.read_small_file(&cache_path, PASTE_CACHE_MAX_BYTES)
                .ok()
                .flatten()
        } else {
            None
        };
        let Some(content) = content else {
            return false;
        };
        if normalize_lf(&content) != normalize_lf(sent).replace('\t', "    ") {
            return false;
        }
        let project = self.process_claude_project_name(only.pid, argv, Some(home_dir), None, None);
        let cwds = [only.cwd.as_deref()];
        let Ok(Some(transcript)) = self.claude_transcript_file(
            home_dir,
            &session,
            &cwds,
            Some(&dir),
            None,
            None,
            project.as_deref(),
        ) else {
            return false;
        };
        let Ok(transcript_tail) =
            self.read_claude_file_tail(Path::new(&transcript), TRANSCRIPT_TAIL_BYTES)
        else {
            return false;
        };
        let records: Vec<&str> = transcript_tail.split('\n').collect();
        for index in (1..records.len()).rev() {
            let line = records[index];
            let entry = match serde_json::from_str::<Value>(line) {
                Ok(v) => v,
                Err(_) => {
                    if is_js_blank(line) {
                        continue;
                    }
                    return false;
                }
            };
            let Some(obj) = entry.as_object() else {
                continue;
            };
            match obj.get("type").and_then(Value::as_str) {
                Some("assistant") => return false,
                Some("user") => {
                    if obj
                        .get("origin")
                        .and_then(Value::as_object)
                        .and_then(|o| o.get("kind"))
                        .and_then(Value::as_str)
                        == Some("human")
                    {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Locates the active transcript file for `session`, following `continued-in` chains,
    /// background job resumes, `/branch` lineage, and print-mode fallback.
    #[allow(clippy::too_many_arguments)]
    pub fn claude_transcript_file(
        &self,
        home: &str,
        session: &str,
        cwds: &[Option<&str>],
        config_dir: Option<&str>,
        live: Option<&str>,
        mut proofs: Option<&mut HashMap<String, String>>,
        project_name: Option<&str>,
    ) -> Result<Option<String>, ClaudeStoreError> {
        let owned_cfg;
        let cfg = match config_dir {
            Some(c) => c,
            None => {
                owned_cfg = join_native(home, ".claude");
                &owned_cfg
            }
        };
        let projects = join_native(cfg, "projects");
        let mut own_folders: Vec<String> = Vec::new();
        if let Some(pname) = project_name {
            own_folders.push(join_native(&projects, pname));
        }
        for cwd in cwds.iter().flatten() {
            if !cwd.is_empty() {
                own_folders.push(join_native(&projects, &claude_project_dir(cwd)));
            }
        }

        let locate = |id: &str| -> Result<Option<String>, ClaudeStoreError> {
            let file = format!("{id}.jsonl");
            for folder in &own_folders {
                let candidate = join_native(folder, &file);
                if self.is_file(Path::new(&candidate))? {
                    return Ok(Some(candidate));
                }
            }
            let key = format!("{projects}\0{id}");
            let known = {
                let guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                guard.found.get(&key).cloned()
            };
            if let Some(k) = known
                && self.is_file(Path::new(&k))?
            {
                return Ok(Some(k));
            }
            {
                let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                guard.found.remove(&key);
            }
            let entries = match fs::read_dir(&projects) {
                Ok(rd) => rd,
                Err(err) if is_absent_io_error(&err) => return Ok(None),
                Err(err) => return Err(ClaudeStoreError::io(&projects, err)),
            };
            let mut first_err: Option<ClaudeStoreError> = None;
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(ClaudeStoreError::io(&projects, err));
                        }
                        continue;
                    }
                };
                let candidate = entry.path().join(&file);
                match self.is_file(&candidate) {
                    Ok(true) => {
                        let found_str = candidate.to_string_lossy().into_owned();
                        let mut guard = self.caches.lock().unwrap_or_else(|e| e.into_inner());
                        guard.found.insert(key, found_str.clone());
                        return Ok(Some(found_str));
                    }
                    Ok(false) => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(None)
        };

        let follow = |start: &str,
                      seen: &mut HashSet<String>,
                      from: Option<&str>,
                      prove: bool,
                      proofs_ref: &mut Option<&mut HashMap<String, String>>|
         -> Result<Option<String>, ClaudeStoreError> {
            let mut walk: HashMap<String, String> = HashMap::new();
            let settle = |found_path: String,
                          walk: &HashMap<String, String>,
                          proofs_ref: &mut Option<&mut HashMap<String, String>>|
             -> String {
                if let Some(map) = proofs_ref.as_deref_mut() {
                    map.remove(&found_path);
                    if prove && let Some(identity) = walk.get(&found_path) {
                        map.insert(found_path.clone(), identity.clone());
                    }
                }
                found_path
            };
            seen.insert(start.to_string());
            let mut current = match from {
                Some(f) => Some(f.to_string()),
                None => locate(start)?,
            };
            while let Some(path) = current {
                let (next, identity) = self.continued_in_session(Path::new(&path));
                if let Some(id) = identity {
                    walk.insert(path.clone(), id);
                }
                let Some(next_id) = next else {
                    return Ok(Some(settle(path, &walk, proofs_ref)));
                };
                if seen.contains(&next_id) {
                    return Ok(Some(settle(path, &walk, proofs_ref)));
                }
                seen.insert(next_id.clone());
                let beside = Path::new(&path)
                    .parent()
                    .map(|p| p.join(format!("{next_id}.jsonl")))
                    .map(|p| p.to_string_lossy().into_owned());
                let mut next_path = if from.is_some()
                    && let Some(ref b) = beside
                    && self.is_file(Path::new(b))?
                {
                    Some(b.clone())
                } else {
                    locate(&next_id)?
                };
                if next_path.is_none() {
                    next_path = self.background_job_transcript(Path::new(&path), cfg);
                }
                match next_path {
                    Some(np) => current = Some(np),
                    None => return Ok(Some(settle(path, &walk, proofs_ref))),
                }
            }
            Ok(None)
        };

        let mut seen: HashSet<String> = HashSet::new();
        let path = follow(session, &mut seen, None, true, &mut proofs)?;
        let folders: Vec<String> = match path.as_deref() {
            Some(p) => Path::new(p)
                .parent()
                .map(|parent| vec![parent.to_string_lossy().into_owned()])
                .unwrap_or_default(),
            None => own_folders.clone(),
        };
        if let Some(own) =
            self.own_session_instead(path.as_deref(), live, &seen, &folders, |start, s, from| {
                follow(start, s, Some(from), true, &mut proofs)
            })?
        {
            return Ok(Some(own));
        }
        let Some(ref reported_path) = path else {
            return Ok(None);
        };
        let Some(live_id) = live else {
            return Ok(path);
        };
        if !is_session_id(live_id) || seen.contains(live_id) {
            return Ok(path);
        }
        let reported_dir = match Path::new(reported_path).parent() {
            Some(d) => d.to_path_buf(),
            None => return Ok(path),
        };
        let in_project = |id: &str| -> Option<String> {
            let candidate = reported_dir.join(format!("{id}.jsonl"));
            match self.is_file(&candidate) {
                Ok(true) => Some(candidate.to_string_lossy().into_owned()),
                _ => None,
            }
        };
        let live_path = in_project(live_id);
        let mut branch = live_path.clone();
        for _ in 0..MAX_BRANCH_DEPTH {
            let Some(ref b) = branch else {
                break;
            };
            let Some(parent) = self.branched_from(Path::new(b)) else {
                return Ok(path);
            };
            if seen.contains(&parent) {
                if let Some(ref lp) = live_path {
                    match follow(live_id, &mut seen, Some(lp), false, &mut proofs) {
                        Ok(Some(resolved)) => return Ok(Some(resolved)),
                        Ok(None) | Err(_) => return Ok(path),
                    }
                }
                return Ok(path);
            }
            branch = in_project(&parent);
        }
        Ok(path)
    }

    fn own_session_instead<F>(
        &self,
        reported: Option<&str>,
        live: Option<&str>,
        seen: &HashSet<String>,
        folders: &[String],
        mut follow: F,
    ) -> Result<Option<String>, ClaudeStoreError>
    where
        F: FnMut(&str, &mut HashSet<String>, &str) -> Result<Option<String>, ClaudeStoreError>,
    {
        let Some(live_id) = live else {
            return Ok(None);
        };
        if !is_session_id(live_id) || seen.contains(live_id) {
            return Ok(None);
        }
        if let Some(rep) = reported
            && !self.print_mode_transcript(Path::new(rep))
        {
            return Ok(None);
        }
        let mut found: Option<String> = None;
        for folder in folders {
            let candidate = Path::new(folder).join(format!("{live_id}.jsonl"));
            if let Ok(meta) = self.runtime.lstat_meta(&candidate)
                && meta.is_file
            {
                found = Some(candidate.to_string_lossy().into_owned());
                break;
            }
        }
        let Some(found_path) = found else {
            return Ok(None);
        };
        let mut local_seen = HashSet::new();
        let path = follow(live_id, &mut local_seen, &found_path)?;
        let Some(resolved) = path else {
            return Ok(None);
        };
        if reported.is_none() {
            return Ok(Some(resolved));
        }
        if self.print_mode_transcript(Path::new(&resolved)) {
            Ok(None)
        } else {
            Ok(Some(resolved))
        }
    }

    /// Locates `<tmp>/claude-<uid>/<project>/<session>/` owned by `uid`, or `None`.
    pub fn claude_session_temp_dir(
        &self,
        transcript: &str,
        roots: Option<&[String]>,
        uid: Option<u32>,
    ) -> Option<String> {
        let uid = uid?;
        if !transcript.ends_with(".jsonl") {
            return None;
        }
        let transcript_path = Path::new(transcript);
        let session = transcript_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".jsonl"))?;
        if !is_session_id(session) {
            return None;
        }
        let project = transcript_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())?;
        let owned_roots;
        let roots_slice: &[String] = match roots {
            Some(r) => r,
            None => {
                owned_roots = self.runtime.temp_roots();
                &owned_roots
            }
        };
        for root in roots_slice {
            let base = Path::new(root).join(format!("claude-{uid}"));
            let Ok(base_meta) = self.runtime.stat_meta(&base) else {
                continue;
            };
            if base_meta.uid != Some(uid) {
                continue;
            }
            let dir = base.join(project).join(session);
            if let Ok(dir_meta) = self.runtime.stat_meta(&dir)
                && dir_meta.is_dir
            {
                return Some(dir.to_string_lossy().into_owned());
            }
        }
        None
    }
}

fn is_versioned_claude_path(path: &str) -> bool {
    let Some(idx) = path.rfind("/claude/versions/") else {
        return false;
    };
    let ver = &path[idx + "/claude/versions/".len()..];
    let mut parts = ver.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(c), None) => {
            !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
        }
        _ => false,
    }
}

fn name_rank(state: &serde_json::Map<String, Value>, text: &str) -> u8 {
    let name = state
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_default();
    if name == text {
        return 3;
    }
    if name.contains(text) {
        return 2;
    }
    for field in ["displayIntent", "intent"] {
        if let Some(task) = state.get(field).and_then(Value::as_str)
            && task.to_lowercase().contains(text)
        {
            return 1;
        }
    }
    0
}

fn job_over(state: &serde_json::Map<String, Value>) -> bool {
    let end = state.get("state").and_then(Value::as_str);
    if !matches!(end, Some("done" | "failed" | "stopped"))
        || state.get("tempo").and_then(Value::as_str) == Some("active")
    {
        return false;
    }
    if end != Some("done") {
        return true;
    }
    let has_routine = state.get("routine").is_some_and(|v| !v.is_null());
    let self_wake = state.get("selfWake").and_then(Value::as_bool) == Some(true);
    let has_cron = state
        .get("inFlight")
        .and_then(Value::as_object)
        .and_then(|o| o.get("kinds"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|k| k.as_str() == Some("session_cron")));
    let is_loop = |field: &str| {
        state
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|s| trim_js(s).to_lowercase().starts_with("/loop"))
    };
    !(has_routine || self_wake || has_cron || is_loop("intent") || is_loop("initialPrompt"))
}

fn loads_as_job(state: &serde_json::Map<String, Value>) -> bool {
    if let Some(in_flight) = state.get("inFlight")
        && !in_flight.is_null()
    {
        let Some(obj) = in_flight.as_object() else {
            return false;
        };
        let tasks_ok = obj.get("tasks").is_some_and(Value::is_number);
        let queued_ok = obj.get("queued").is_some_and(Value::is_number);
        let kinds_ok = obj
            .get("kinds")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().all(Value::is_string));
        if !(tasks_ok && queued_ok && kinds_ok) {
            return false;
        }
    } else if state.contains_key("inFlight") {
        // `inFlight: null` is not undefined and fails `inFlight === null`
        return false;
    }
    let required = [
        "state",
        "detail",
        "template",
        "intent",
        "sessionId",
        "cwd",
        "createdAt",
        "updatedAt",
    ];
    if !required
        .iter()
        .all(|field| state.get(*field).is_some_and(Value::is_string))
    {
        return false;
    }
    let optional = ["name", "displayIntent", "initialPrompt", "routine"];
    optional.iter().all(|field| match state.get(*field) {
        None => true,
        Some(v) => v.is_string(),
    })
}

fn made_after(state: &JobState, started: i64) -> bool {
    match state {
        JobState::Valid(map) => map
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_ms)
            .is_some_and(|created| created > started),
        _ => false,
    }
}

fn parse_pasted_placeholder(compact: &str) -> Option<(u64, String)> {
    let rest = compact.strip_prefix("[Pastedtext#")?.strip_suffix(']')?;
    let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_end == 0 {
        return None;
    }
    let num: u64 = rest[..digits_end].parse().ok()?;
    let suffix = &rest[digits_end..];
    if suffix.is_empty() {
        return Some((num, String::new()));
    }
    let after_plus = suffix.strip_prefix('+')?;
    let line_digits = after_plus
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if line_digits == 0 {
        return None;
    }
    let tail = &after_plus[line_digits..];
    if tail == "line" || tail == "lines" {
        Some((num, suffix.to_string()))
    } else {
        None
    }
}
