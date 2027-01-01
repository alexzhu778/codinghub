use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use js_blank::is_js_whitespace;
use ovis_grok_omp_acp_readers::protocol::SupportedEngine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, StoreError};

/// Trims leading and trailing ECMAScript whitespace (`js_blank::is_js_whitespace`).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// Trims leading ECMAScript whitespace (`js_blank::is_js_whitespace`).
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// Resolves a herdr agent label to the canonical Ovis agent name.
///
/// Maps custom launcher names (`"gentle-shell"` -> `"pi"`), matching `shared/supported-agents.ts`.
pub fn labelled_agent(label: Option<&str>) -> Option<&str> {
    match label {
        Some("gentle-shell") => Some("pi"),
        other => other,
    }
}

/// Validates that `name` (after launcher aliasing) is one of the 9 supported Ovis engines:
/// `agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`.
pub fn parse_supported_engine(name: &str) -> Result<SupportedEngine> {
    let resolved = labelled_agent(Some(name)).unwrap_or(name);
    SupportedEngine::from_name(resolved)
        .map_err(|_| StoreError::UnsupportedEngine(name.to_string()))
}

/// Returns `true` if `argv` runs an agent binary directly or via `bun`/`node`.
pub fn runs_agent(argv: &[String], executable: &Regex) -> bool {
    let first = argv.first().map(String::as_str).unwrap_or("");
    if executable.is_match(first) {
        return true;
    }
    let is_runtime = is_js_runtime(first);
    let second = argv.get(1).map(String::as_str).unwrap_or("");
    is_runtime && executable.is_match(second)
}

/// Returns `true` if `arg0` is a `bun` or `node` executable (with optional `.exe`).
pub fn is_js_runtime(arg0: &str) -> bool {
    let base = arg0.rsplit(['/', '\\']).next().unwrap_or("");
    let lower = base.to_ascii_lowercase();
    matches!(lower.as_str(), "bun" | "bun.exe" | "node" | "node.exe")
}

/// Lexically normalizes a POSIX path like Node.js `path.posix.resolve` (without touching disk).
pub fn normalize_posix_path(raw: &str) -> String {
    let is_abs = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last()
                && last != ".."
            {
                parts.pop();
                continue;
            }
            if !is_abs {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Joins a base directory and relative path, then lexically normalizes like Node `path.resolve`.
pub fn resolve_posix(base: &str, raw: &str) -> String {
    if raw.starts_with('/') {
        normalize_posix_path(raw)
    } else {
        let joined = if base.ends_with('/') {
            format!("{base}{raw}")
        } else {
            format!("{base}/{raw}")
        };
        normalize_posix_path(&joined)
    }
}

/// Joins two POSIX path segments (like Node `path.posix.join`).
pub fn join_posix(a: &str, b: &str) -> String {
    if a.is_empty() {
        return normalize_posix_path(b);
    }
    if b.is_empty() {
        return normalize_posix_path(a);
    }
    let combined = format!("{a}/{b}");
    normalize_posix_path(&combined)
}

/// Decodes a `file://` URL to a local path (matching Node's `fileURLToPath` for POSIX paths).
pub fn file_url_to_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // Non-empty non-localhost hostname is invalid on POSIX
        return None;
    };
    percent_decode_utf8(&path_part)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            let byte = (hi << 4) | lo;
            // Node's fileURLToPath rejects encoded '/' (%2F)
            if byte == b'/' {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Returns `true` if `path` lies strictly inside `root` (delegated to `ovis-conversation-and-ledgers`).
pub use ovis_conversation_and_ledgers::transcript_store::is_path_inside;

/// Computes the path segments of `file` relative to `root`, returning `None` if `file` is not
/// strictly inside `root` (matching `gjc-runtime.ts:storeRelative`).
pub fn store_relative(root: &str, file: &str) -> Option<Vec<String>> {
    let norm_root = normalize_posix_path(root);
    let norm_file = normalize_posix_path(file);
    let root_path = Path::new(&norm_root);
    let file_path = Path::new(&norm_file);
    if !root_path.is_absolute() || !file_path.is_absolute() {
        return None;
    }
    let rel = file_path.strip_prefix(root_path).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() { None } else { Some(parts) }
}

/// Result of authorizing an existing transcript file inside a session store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedTranscript {
    pub path: String,
    pub root: String,
    pub identity: String,
}

/// Returns the canonical path, canonical store root, and `dev:ino` identity of `path`
/// if it is a regular `.jsonl` file strictly inside `session_dir` (delegated to `ovis-conversation-and-ledgers`).
pub fn authorized_transcript(path: &Path, session_dir: &Path) -> Option<AuthorizedTranscript> {
    let auth = ovis_conversation_and_ledgers::transcript_store::authorized_transcript(
        path,
        session_dir,
    )?;
    Some(AuthorizedTranscript {
        path: auth.path.to_string_lossy().into_owned(),
        root: auth.root.to_string_lossy().into_owned(),
        identity: auth.identity,
    })
}

/// Opens a file read-only with `O_NONBLOCK | O_NOFOLLOW` on Unix so FIFOs cannot stall the caller
/// and symlinks are never followed (no silent fallback to unflagged `File::open`).
pub fn open_nonblock_readonly(path: &Path) -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)
            .ok()
    }
    #[cfg(not(unix))]
    {
        File::open(path).ok()
    }
}

/// Returns `dev:ino` string from file metadata.
pub fn file_identity_from_meta(meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        format!("0:{}", meta.len())
    }
}

/// Returns `dev:ino` for a path via `fs::metadata`.
pub fn file_id(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    Some(file_identity_from_meta(&meta))
}

/// Returns the canonical path of `path` if it is an authorized transcript in `session_dir`.
pub fn transcript_in_store(path: &Path, session_dir: &Path) -> Option<String> {
    authorized_transcript(path, session_dir).map(|a| a.path)
}

/// An unwritten session path authorized inside a session store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwrittenSession {
    pub id: String,
    pub path: String,
}

/// Checks whether `path` is an absent `.jsonl` file whose nearest existing ancestor is a
/// directory inside the canonical `session_dir` (delegated to `ovis-conversation-and-ledgers`).
pub fn unwritten_session(path: &Path, session_dir: &Path) -> Option<UnwrittenSession> {
    let u =
        ovis_conversation_and_ledgers::transcript_store::unwritten_session(path, session_dir)?;
    Some(UnwrittenSession {
        id: u.id,
        path: u.path.to_string_lossy().into_owned(),
    })
}

/// Parsed header of a GJC/OMP session JSONL file (`{"type":"session","cwd":...,"version":...}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptHeader {
    pub cwd: String,
    pub version: Option<Value>,
}

/// Reads the first 4096 bytes of `path` to extract a session header (skipping a leading `title`
/// record if present), matching `gjc-runtime.ts:transcriptHeader`.
pub fn transcript_header(path: &Path) -> Option<TranscriptHeader> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    let mut lines = text.split('\n');
    let first = lines.next()?;
    let mut header: Value = serde_json::from_str(first).ok()?;
    if header.get("type").and_then(Value::as_str) == Some("title") {
        let second = lines.next()?;
        header = serde_json::from_str(second).ok()?;
    }
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let cwd = header.get("cwd").and_then(Value::as_str)?.to_string();
    let version = header.get("version").cloned();
    Some(TranscriptHeader { cwd, version })
}

/// Where an OMP store keeps its sessions and terminal breadcrumbs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreRoots {
    pub sessions: String,
    pub terminal_sessions: String,
    pub depth: u8,
}

impl StoreRoots {
    /// Constructs default managed store roots (`depth = 2`) under `agent_dir`.
    pub fn default_for_agent_dir(agent_dir: &str) -> Self {
        Self {
            sessions: join_posix(agent_dir, "sessions"),
            terminal_sessions: join_posix(agent_dir, "terminal-sessions"),
            depth: 2,
        }
    }
}

/// Maps a session or subagent `.jsonl` path inside `root` to its parent session file
/// (matching `gjc-runtime.ts:gjcSessionFile`).
pub fn session_file_in_store(root: &str, path: &str, depth: u8) -> Option<String> {
    if !path.ends_with(".jsonl") {
        return None;
    }
    let parts = store_relative(root, path)?;
    let d = usize::from(depth);
    if parts.len() == d {
        return Some(path.to_string());
    }
    if parts.len() != d + 1 {
        return None;
    }
    let mut session = PathBuf::from(root);
    for seg in &parts[..d - 1] {
        session.push(seg);
    }
    session.push(format!("{}.jsonl", parts[d - 1]));
    let meta = fs::metadata(&session).ok()?;
    if !meta.is_file() {
        return None;
    }
    let real_root = fs::canonicalize(root).ok()?;
    let real_session = fs::canonicalize(&session).ok()?;
    let rel = store_relative(
        &real_root.to_string_lossy(),
        &real_session.to_string_lossy(),
    )?;
    if rel.len() == d {
        Some(session.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// Returns `true` if `a` and `b` are equal or canonicalize to the same path.
pub fn same_directory(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ra), Ok(rb)) => ra == rb,
        _ => false,
    }
}

/// Returns `Some(true)` if both canonicalize to the same path, `Some(false)` if they differ,
/// or `None` if either cannot be canonicalized.
pub fn same_cwd_strict(a: &str, b: &str) -> Option<bool> {
    let ra = fs::canonicalize(a).ok()?;
    let rb = fs::canonicalize(b).ok()?;
    Some(ra == rb)
}

/// Validates a terminal breadcrumb ID (`pts-<n>`, `tty...`, or `tmux-%<n>`).
pub fn is_valid_terminal_id(id: &str) -> bool {
    if let Some(rest) = id.strip_prefix("pts-") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = id.strip_prefix("tmux-%") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = id.strip_prefix("tty") {
        return !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    }
    false
}

/// Reads a terminal breadcrumb for `terminal_id` inside `roots` (matching `terminalBreadcrumb`).
pub fn terminal_breadcrumb(
    roots: &StoreRoots,
    cwd: &str,
    terminal_id: &str,
    started_at_ms: f64,
) -> Option<String> {
    if !is_valid_terminal_id(terminal_id) || !started_at_ms.is_finite() {
        return None;
    }
    let marker = Path::new(&roots.terminal_sessions).join(terminal_id);
    let stat = fs::metadata(&marker).ok()?;
    if !stat.is_file() || stat.len() > 8192 {
        return None;
    }
    let mtime_ms = stat
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64()
        * 1000.0;
    if mtime_ms < started_at_ms - 1000.0 {
        return None;
    }
    let content = fs::read_to_string(&marker).ok()?;
    let mut lines = content.split('\n');
    let saved_cwd = lines.next()?;
    let saved_path = lines.next()?;
    if saved_cwd.is_empty() || saved_path.is_empty() {
        return None;
    }
    if fs::canonicalize(saved_cwd).ok()? != fs::canonicalize(cwd).ok()? {
        return None;
    }
    if !Path::new(saved_path).is_absolute() {
        return None;
    }
    let root = fs::canonicalize(&roots.sessions).ok()?;
    let saved = fs::canonicalize(saved_path).ok()?;
    if !fs::metadata(&saved).ok()?.is_file() {
        return None;
    }
    let path = session_file_in_store(
        &root.to_string_lossy(),
        &saved.to_string_lossy(),
        roots.depth,
    )?;
    let header = transcript_header(Path::new(&path))?;
    if fs::canonicalize(&header.cwd).ok()? == fs::canonicalize(cwd).ok()? {
        Some(path)
    } else {
        None
    }
}

/// Terminal identity for a process (from tmux env or TTY).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessTerminal {
    pub id: String,
    pub started_at_ms: f64,
}

/// Injectable probe for `held_transcript` (abstracts `/proc` and macOS `lsof` open-file lists).
pub trait HeldTranscriptProbe {
    /// Returns the terminal identity for `pid` if known.
    fn terminal_of(&self, pid: u64) -> Option<ProcessTerminal> {
        let _ = pid;
        None
    }

    /// If `Some`, open-file listings are the sole proof (macOS herdr-core / Windows).
    /// Returning `Some(None)` marks this process unreadable (fails closed).
    fn open_files_of(&self, pid: u64) -> Option<Option<Vec<String>>> {
        let _ = pid;
        None
    }

    /// On Linux when `open_files_of` is `None`, returns resolved open file paths (e.g. from `/proc/<pid>/fd`).
    fn proc_fd_targets(&self, pid: u64) -> Vec<String> {
        let _ = pid;
        Vec::new()
    }
}

/// Result of `held_transcript`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldTranscriptResult {
    pub path: Option<String>,
    pub found: usize,
}

enum ListedSession {
    None,
    Unproved,
    Found(String),
}

fn listed_session(roots: &StoreRoots, canonical_root: &str, entry: &str) -> ListedSession {
    if !entry.ends_with(".jsonl") {
        return ListedSession::None;
    }
    let base = if store_relative(&roots.sessions, entry).is_some() {
        &roots.sessions
    } else if store_relative(canonical_root, entry).is_some() {
        canonical_root
    } else {
        return ListedSession::Unproved;
    };
    let Some(parts) = store_relative(base, entry) else {
        return ListedSession::Unproved;
    };
    let d = usize::from(roots.depth);
    if parts.len() != d && parts.len() != d + 1 {
        return ListedSession::None;
    }
    let mut cur = PathBuf::from(base);
    for seg in &parts[..parts.len() - 1] {
        cur.push(seg);
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            return ListedSession::Unproved;
        };
        if !meta.is_dir() {
            return ListedSession::Unproved;
        }
    }
    let Ok(entry_meta) = fs::symlink_metadata(entry) else {
        return ListedSession::Unproved;
    };
    if !entry_meta.is_file() {
        return ListedSession::Unproved;
    }
    if parts.len() == d + 1 {
        let mut parent = PathBuf::from(base);
        for seg in &parts[..parts.len() - 2] {
            parent.push(seg);
        }
        parent.push(format!("{}.jsonl", parts[parts.len() - 2]));
        let Ok(pmeta) = fs::symlink_metadata(&parent) else {
            return ListedSession::Unproved;
        };
        if !pmeta.is_file() {
            return ListedSession::Unproved;
        }
    }
    let mut target_in_root = PathBuf::from(canonical_root);
    for seg in &parts {
        target_in_root.push(seg);
    }
    match session_file_in_store(
        canonical_root,
        &target_in_root.to_string_lossy(),
        roots.depth,
    ) {
        Some(found) => ListedSession::Found(found),
        None => ListedSession::None,
    }
}

/// Finds the unique transcript held open or named by a terminal breadcrumb across `pids`
/// (matching `gjc-runtime.ts:heldTranscript`).
pub fn held_transcript(
    roots: &StoreRoots,
    cwd: &str,
    pids: &[u64],
    probe: &dyn HeldTranscriptProbe,
) -> HeldTranscriptResult {
    let Ok(root_buf) = fs::canonicalize(&roots.sessions) else {
        return HeldTranscriptResult {
            path: None,
            found: 0,
        };
    };
    let root = root_buf.to_string_lossy().into_owned();
    let mut open = HashSet::new();
    let mut breadcrumbs = HashSet::new();
    let mut unreadable = false;
    let mut uses_open_files_only = false;

    for &pid in pids {
        if let Some(term) = probe.terminal_of(pid)
            && let Some(path) = terminal_breadcrumb(roots, cwd, &term.id, term.started_at_ms)
        {
            breadcrumbs.insert(path);
        }
        if let Some(listed_opt) = probe.open_files_of(pid) {
            uses_open_files_only = true;
            let Some(listed) = listed_opt else {
                unreadable = true;
                continue;
            };
            for entry in listed {
                match listed_session(roots, &root, &entry) {
                    ListedSession::None => continue,
                    ListedSession::Unproved => {
                        unreadable = true;
                    }
                    ListedSession::Found(target) => {
                        let header_cwd = transcript_header(Path::new(&target)).map(|h| h.cwd);
                        match header_cwd.and_then(|h| same_cwd_strict(&h, cwd)) {
                            None => unreadable = true,
                            Some(true) => {
                                open.insert(target);
                            }
                            Some(false) => {}
                        }
                    }
                }
            }
        } else {
            for target_raw in probe.proc_fd_targets(pid) {
                let Ok(file) = fs::canonicalize(&target_raw) else {
                    continue;
                };
                let Ok(meta) = fs::metadata(&file) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                if let Some(target) =
                    session_file_in_store(&root, &file.to_string_lossy(), roots.depth)
                    && transcript_header(Path::new(&target)).map(|h| h.cwd) == Some(cwd.to_string())
                {
                    open.insert(target);
                }
            }
        }
    }

    if unreadable {
        return HeldTranscriptResult {
            path: None,
            found: 0,
        };
    }
    let candidates = if !open.is_empty() || uses_open_files_only {
        open
    } else {
        breadcrumbs
    };
    let found = candidates.len();
    let path = if found == 1 {
        candidates.into_iter().next()
    } else {
        None
    };
    HeldTranscriptResult { path, found }
}
