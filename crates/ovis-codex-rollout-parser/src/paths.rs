//! Path parsing, stored Windows/POSIX prefix/drive normalization, CWD matching,
//! and symlink-safe rollout boundary checks.
//!
//! Port of `ovis/server/codex.ts` lines 426–788.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexSet;
use js_blank::is_js_whitespace;
use ovis_conversation_and_ledgers::conversation_shared::open_bound;
use ovis_pane_state::HerdrPane;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{CodexRolloutError, Result};
use crate::turn_end::read_at_exact_or_eof;

const HEADER_READ_CAP: usize = 256 * 1024;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// Path normalization style for [`rollout_inside_store_with_style`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathStyle {
    Posix,
    Windows,
}

impl PathStyle {
    /// Returns the host platform's default path style.
    #[must_use]
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix
        }
    }

    const fn sep(self) -> char {
        match self {
            Self::Posix => '/',
            Self::Windows => '\\',
        }
    }
}

/// Returns the default Codex home directory (`CODEX_HOME` env var if non-empty, else `$HOME/.codex`).
#[must_use]
pub fn default_codex_home() -> PathBuf {
    let env_home = std::env::var("CODEX_HOME").ok();
    let user_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    default_codex_home_with(env_home.as_deref(), user_home.as_deref())
}

/// Deterministic helper for [`default_codex_home`] accepting explicit environment values.
#[must_use]
pub fn default_codex_home_with(codex_home_env: Option<&str>, home_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = codex_home_env.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    match home_dir {
        Some(home) => home.join(".codex"),
        None => PathBuf::from(".codex"),
    }
}

/// Extracts the last `CODEX_HOME=<value>` assignment from a `ps -E -o command=` line.
///
/// Mirrors `codexHomeInPsLine` in `ovis/server/codex.ts`.
#[must_use]
pub fn codex_home_in_ps_line(text: &str) -> Option<String> {
    const NEEDLE: &str = "CODEX_HOME=";
    let mut last: Option<String> = None;
    let mut search = 0usize;

    while let Some(rel) = text[search..].find(NEEDLE) {
        let start = search + rel;
        let preceded_by_boundary = if start == 0 {
            true
        } else {
            text[..start]
                .chars()
                .next_back()
                .is_some_and(is_js_whitespace)
        };
        if preceded_by_boundary {
            let val_start = start + NEEDLE.len();
            let val_end = find_ps_env_value_end(text, val_start);
            let value = &text[val_start..val_end];
            last = (!value.is_empty()).then(|| value.to_string());
        }
        search = start + NEEDLE.len();
    }
    last
}

fn find_ps_env_value_end(text: &str, from: usize) -> usize {
    let mut pos = from;
    while pos < text.len() {
        if let Some(ch) = text[pos..].chars().next()
            && is_js_whitespace(ch)
        {
            let ws_start = pos;
            while let Some(wch) = text[pos..].chars().next() {
                if is_js_whitespace(wch) {
                    pos += wch.len_utf8();
                } else {
                    break;
                }
            }
            if pos >= text.len() || starts_with_env_assignment(&text[pos..]) {
                return ws_start;
            }
        } else if let Some(ch) = text[pos..].chars().next() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    text.len()
}

fn starts_with_env_assignment(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    bytes.get(i) == Some(&b'=')
}

pub(crate) fn uuid_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
    })
    .as_ref()
}

fn rollout_name_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^rollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})?\.jsonl$",
        )
        .ok()
    })
    .as_ref()
}

/// Extracts basename matching Node.js `path.basename` on the current platform.
fn platform_basename(path: &str) -> &str {
    if cfg!(windows) {
        let trimmed = path.trim_end_matches(['/', '\\']);
        match trimmed.rfind(['/', '\\']) {
            Some(idx) => &trimmed[idx + 1..],
            None => trimmed,
        }
    } else {
        let trimmed = path.trim_end_matches('/');
        match trimmed.rfind('/') {
            Some(idx) => &trimmed[idx + 1..],
            None => trimmed,
        }
    }
}

/// Returns the thread UUID carried by a canonical rollout filename, lowercased, or `None`.
///
/// Mirrors `rolloutThread` in `ovis/server/codex.ts`.
#[must_use]
pub fn rollout_thread(path: &str) -> Option<String> {
    let base = platform_basename(path);
    let caps = rollout_name_regex()?.captures(base)?;
    Some(caps.get(1)?.as_str().to_ascii_lowercase())
}

/// Whether a rollout's `session_meta` payload represents an interactive user conversation.
///
/// Mirrors `interactiveCodexRollout` in `ovis/server/codex.ts`.
#[must_use]
pub fn interactive_codex_rollout(payload: &Value, file_name: &str) -> bool {
    let Some(meta) = payload.as_object() else {
        return false;
    };
    let present = |key: &str| meta.get(key).is_some_and(|v| !v.is_null());
    if present("source") {
        let src = meta.get("source").and_then(Value::as_str);
        if !matches!(src, Some("cli" | "vscode")) {
            return false;
        }
    }
    if present("thread_source") && meta.get("thread_source").and_then(Value::as_str) != Some("user")
    {
        return false;
    }
    if present("parent_thread_id") || present("agent_role") {
        return false;
    }

    let mut ids: Vec<&Value> = Vec::new();
    if let Some(id) = meta.get("id") {
        ids.push(id);
    }
    if let Some(sid) = meta.get("session_id") {
        ids.push(sid);
    }
    let mut str_ids: Vec<&str> = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(s) = id.as_str() else {
            return false;
        };
        str_ids.push(s);
    }

    let key = |id: &str| -> String {
        if uuid_regex().is_some_and(|re| re.is_match(id)) {
            id.to_ascii_lowercase()
        } else {
            id.to_string()
        }
    };
    let named = rollout_name_regex()
        .and_then(|re| re.captures(file_name))
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_ascii_lowercase());

    let expected = match named {
        Some(n) => n,
        None => match str_ids.first() {
            Some(first) => key(first),
            None => return true,
        },
    };
    str_ids.iter().all(|id| key(id) == expected)
}

fn starts_with_drive_backslash(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// Strips the Windows `\\?\` verbatim prefix from drive and UNC paths while leaving
/// volume GUID paths (`\\?\Volume{...}\`) and POSIX paths untouched.
///
/// Mirrors `withoutVerbatimPrefix` in `ovis/server/codex.ts`.
#[must_use]
pub fn without_verbatim_prefix(path: &str) -> String {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return path.to_string();
    };
    if rest
        .as_bytes()
        .get(..4)
        .is_some_and(|b| b.eq_ignore_ascii_case(br"UNC\"))
    {
        return format!(r"\\{}", &rest[4..]);
    }
    if starts_with_drive_backslash(rest) {
        return rest.to_string();
    }
    path.to_string()
}

/// Returns the pair of `cwd` spellings Codex may have stored for a directory
/// (plain and `\\?\`-prefixed on Windows; `[cwd, cwd]` otherwise).
///
/// Mirrors `storedCwds` in `ovis/server/codex.ts`.
#[must_use]
pub fn stored_cwds(cwd: &str) -> [String; 2] {
    let plain = without_verbatim_prefix(cwd);
    if starts_with_drive_backslash(&plain) {
        let prefixed = format!(r"\\?\{plain}");
        return [plain, prefixed];
    }
    let bytes = plain.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'\\'
        && bytes[1] == b'\\'
        && !matches!(bytes[2], b'\\' | b'?' | b'.')
    {
        let prefixed = format!(r"\\?\UNC\{}", &plain[2..]);
        return [plain, prefixed];
    }
    [cwd.to_string(), cwd.to_string()]
}

/// Canonicalizes a directory spelling by stripping `\\?\` and uppercasing any Windows drive letter.
///
/// Mirrors `directoryKey` in `ovis/server/codex.ts`.
#[must_use]
pub fn directory_key(cwd: &str) -> String {
    let plain = without_verbatim_prefix(cwd);
    let b = plain.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_lowercase() && b[1] == b':' && b[2] == b'\\' {
        let mut out = String::with_capacity(plain.len());
        out.push((b[0] as char).to_ascii_uppercase());
        out.push_str(&plain[1..]);
        out
    } else {
        plain
    }
}

/// Returns whether `left` and `right` refer to the same directory.
///
/// Mirrors `sameDirectory` in `ovis/server/codex.ts`.
#[must_use]
pub fn same_directory(left: &str, right: &str) -> bool {
    if directory_key(left) == directory_key(right) {
        return true;
    }
    #[cfg(windows)]
    {
        if let (Ok(a), Ok(b)) = (fs::canonicalize(left), fs::canonicalize(right)) {
            return a.is_dir() && b.is_dir() && a == b;
        }
    }
    false
}

fn labelled_agent(label: Option<&str>) -> Option<&str> {
    match label {
        Some("gentle-shell") => Some("pi"),
        other => other,
    }
}

/// Filters peer panes running Codex in the same directory as `cwd` (excluding `pane_id`).
///
/// Mirrors `codexPeersIn` in `ovis/server/codex.ts`.
#[must_use]
pub fn codex_peers_in(panes: &[HerdrPane], pane_id: &str, cwd: &str) -> Vec<HerdrPane> {
    panes
        .iter()
        .filter(|pane| {
            let label = pane
                .agent
                .as_deref()
                .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.as_str()));
            pane.pane_id != pane_id
                && labelled_agent(label) == Some("codex")
                && pane.cwd.as_deref().is_some_and(|c| same_directory(c, cwd))
        })
        .cloned()
        .collect()
}

/// SQLite `WHERE` fragment and bound parameters for looking up threads by `cwd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCwdCondition {
    #[serde(rename = "where")]
    pub where_clause: String,
    pub params: Vec<String>,
}

/// Builds the exact SQLite `cwd IN (?, ...)` condition and parameter list covering both
/// plain/`\\?\` spellings and both drive-letter cases without altering folder casing.
///
/// Mirrors `storedCwdCondition` in `ovis/server/codex.ts`.
#[must_use]
pub fn stored_cwd_condition(cwd: &str) -> StoredCwdCondition {
    #[cfg(windows)]
    let canonical = fs::canonicalize(cwd)
        .ok()
        .and_then(|p| p.to_str().map(ToString::to_string))
        .unwrap_or_else(|| cwd.to_string());
    #[cfg(not(windows))]
    let canonical = cwd.to_string();

    let mut params_set: IndexSet<String> = IndexSet::new();
    for path in [cwd, canonical.as_str()] {
        for spelling in stored_cwds(path) {
            if let Some((prefix, drive, rest)) = split_drive_spelling(&spelling) {
                params_set.insert(format!("{prefix}{}{rest}", drive.to_ascii_uppercase()));
                params_set.insert(format!("{prefix}{}{rest}", drive.to_ascii_lowercase()));
            } else {
                params_set.insert(spelling);
            }
        }
    }
    let params: Vec<String> = params_set.into_iter().collect();
    let placeholders = vec!["?"; params.len()].join(", ");
    StoredCwdCondition {
        where_clause: format!("cwd IN ({placeholders})"),
        params,
    }
}

fn split_drive_spelling(spelling: &str) -> Option<(&str, char, &str)> {
    let (prefix, tail) = if let Some(rest) = spelling.strip_prefix(r"\\?\") {
        (r"\\?\", rest)
    } else {
        ("", spelling)
    };
    let bytes = tail.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        Some((prefix, bytes[0] as char, &tail[1..]))
    } else {
        None
    }
}

/// Normalizes a POSIX path matching Node.js `path.posix.normalize`.
fn normalize_posix(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let is_absolute = path.starts_with('/');
    let trailing_sep = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last()
                && last != ".."
            {
                parts.pop();
            } else if !is_absolute {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    let mut out = parts.join("/");
    if out.is_empty() && !is_absolute {
        out.push('.');
    }
    if !out.is_empty() && trailing_sep && !out.ends_with('/') {
        out.push('/');
    }
    if is_absolute { format!("/{out}") } else { out }
}

/// Normalizes a Windows path matching Node.js `path.win32.normalize` for drive, UNC, and relative paths.
fn normalize_windows(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let replaced = path.replace('/', "\\");
    let trailing_sep = replaced.ends_with('\\');
    let bytes = replaced.as_bytes();

    // Parse device root: UNC (`\\host\share\`), drive (`C:\` or `C:`), or rooted (`\`).
    let (root, rest, is_absolute) = if let Some(after) = replaced.strip_prefix(r"\\") {
        let mut iter = after.split('\\').filter(|s| !s.is_empty());
        if let (Some(host), Some(share)) = (iter.next(), iter.next()) {
            let prefix_len = 2 + after.find(host).unwrap_or(0) + host.len();
            let after_host = &replaced[prefix_len..];
            let share_offset = after_host.find(share).unwrap_or(0) + share.len();
            let tail = &after_host[share_offset..];
            (format!(r"\\{host}\{share}\"), tail, true)
        } else {
            (r"\\".to_string(), after, true)
        }
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes.get(2) == Some(&b'\\') {
            (format!("{}\\", &replaced[..2]), &replaced[3..], true)
        } else {
            (replaced[..2].to_string(), &replaced[2..], false)
        }
    } else if let Some(stripped) = replaced.strip_prefix('\\') {
        ("\\".to_string(), stripped, true)
    } else {
        (String::new(), replaced.as_str(), false)
    };

    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last()
                && last != ".."
            {
                parts.pop();
            } else if !is_absolute {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }

    let mut body = parts.join("\\");
    if body.is_empty() && !is_absolute && root.is_empty() {
        body.push('.');
    }
    if !body.is_empty() && trailing_sep {
        body.push('\\');
    }
    format!("{root}{body}")
}

/// Checks whether canonical `file` lies strictly inside canonical store `root` using the host path style.
///
/// Mirrors `rolloutInsideStore` in `ovis/server/codex.ts`.
#[must_use]
pub fn rollout_inside_store(root: &str, file: &str) -> bool {
    rollout_inside_store_with_style(root, file, PathStyle::native())
}

/// Checks whether `file` lies strictly inside `root` using an explicit [`PathStyle`].
#[must_use]
pub fn rollout_inside_store_with_style(root: &str, file: &str, style: PathStyle) -> bool {
    let normalize = |p: &str| match style {
        PathStyle::Posix => normalize_posix(p),
        PathStyle::Windows => normalize_windows(p),
    };
    let key = |p: &str| directory_key(&normalize(&without_verbatim_prefix(p)));
    let base = key(root);
    let sep = style.sep();
    let inside = if base.ends_with(sep) {
        base
    } else {
        format!("{base}{sep}")
    };
    let path = key(file);
    path.len() > inside.len() && path.starts_with(&inside)
}

/// Canonicalizes `path` and verifies it is a regular `.jsonl` file inside `<codex_home>/sessions`.
///
/// Mirrors `storeRolloutPath` in `ovis/server/codex.ts`.
#[must_use]
pub fn store_rollout_path(path: &Path, codex_home: &Path) -> Option<PathBuf> {
    let stripped = path
        .to_str()
        .map(without_verbatim_prefix)
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf());
    let canonical = fs::canonicalize(&stripped).ok()?;
    let sessions_root = fs::canonicalize(codex_home.join("sessions")).ok()?;
    let root_str = sessions_root.to_str()?;
    let file_str = canonical.to_str()?;
    if !rollout_inside_store(root_str, file_str) || !file_str.ends_with(".jsonl") {
        return None;
    }
    fs::metadata(&canonical)
        .ok()?
        .is_file()
        .then_some(canonical)
}

/// Checks whether a thread row points to a Codex zstd-compressed rollout (`.jsonl.zst`) inside the store.
///
/// Mirrors `compressedRollout` in `ovis/server/codex.ts`, using `O_NOFOLLOW | O_NONBLOCK` on Unix.
#[must_use]
pub fn compressed_rollout(path: &Path, codex_home: &Path) -> bool {
    let Some(path_str) = path.to_str() else {
        return false;
    };
    let stripped = without_verbatim_prefix(path_str);
    let plain_str = stripped.strip_suffix(".zst").unwrap_or(&stripped);
    if !plain_str.ends_with(".jsonl") {
        return false;
    }
    let plain = Path::new(plain_str);
    if plain.exists() {
        return false;
    }
    let Some(parent) = plain.parent() else {
        return false;
    };
    let Some(file_name) = plain.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(canonical_parent) = fs::canonicalize(parent) else {
        return false;
    };
    let Ok(sessions_root) = fs::canonicalize(codex_home.join("sessions")) else {
        return false;
    };
    let zst = canonical_parent.join(format!("{file_name}.zst"));
    let (Some(root_str), Some(zst_str)) = (sessions_root.to_str(), zst.to_str()) else {
        return false;
    };
    if !rollout_inside_store(root_str, zst_str) {
        return false;
    }
    let Ok(lmeta) = fs::symlink_metadata(&zst) else {
        return false;
    };
    if !lmeta.is_file() {
        return false;
    }
    let file = open_nofollow_nonblock(&zst);
    let Ok(file) = file else {
        return false;
    };
    let Ok(magic) = read_at_exact_or_eof(&file, &zst, 0, 4) else {
        return false;
    };
    magic == ZSTD_MAGIC && !plain.exists()
}

#[cfg(unix)]
fn open_nofollow_nonblock(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(not(unix))]
fn open_nofollow_nonblock(path: &Path) -> Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// Reads and parses the first line of a rollout file if it is a `session_meta` record.
///
/// Honors any active `read_bound` file identity binding via `open_bound`.
pub fn rollout_meta_line(path: &Path) -> Result<Option<Map<String, Value>>> {
    let file =
        open_bound(path).map_err(|e| CodexRolloutError::from_open_bound(path.to_path_buf(), e))?;
    let bytes = read_at_exact_or_eof(&file, path, 0, HEADER_READ_CAP)?;
    let newline_pos = bytes.iter().position(|&b| b == b'\n');
    if newline_pos.is_none() && bytes.len() == HEADER_READ_CAP {
        return Err(CodexRolloutError::HeaderTooLong {
            path: path.to_path_buf(),
            max_bytes: HEADER_READ_CAP,
        });
    }
    let line_bytes = match newline_pos {
        Some(end) => &bytes[..end],
        None => &bytes[..],
    };
    let line_text = String::from_utf8_lossy(line_bytes);
    let parsed: Value = serde_json::from_str(&line_text).map_err(|source| {
        CodexRolloutError::InvalidHeaderJson {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let obj = parsed.as_object().cloned().unwrap_or_default();
    if obj.get("type").and_then(Value::as_str) == Some("session_meta") {
        Ok(Some(obj))
    } else {
        Ok(None)
    }
}

/// Reads and returns the `payload` object from a rollout's `session_meta` header line.
pub fn rollout_header(path: &Path) -> Result<Option<Map<String, Value>>> {
    let Some(header) = rollout_meta_line(path)? else {
        return Ok(None);
    };
    let payload = header
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(Some(payload))
}

/// Validates that `path` resolves to an interactive rollout inside `<codex_home>/sessions`.
///
/// Returns `Err(CodexRolloutError::Pending)` if a bound file changed while reading;
/// returns `Ok(None)` for non-existent, out-of-store, or non-interactive rollouts.
///
/// Mirrors `codexRolloutPath` in `ovis/server/codex.ts`.
pub fn codex_rollout_path(path: &Path, codex_home: &Path) -> Result<Option<PathBuf>> {
    let Some(canonical) = store_rollout_path(path, codex_home) else {
        return Ok(None);
    };
    let header = match rollout_meta_line(&canonical) {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(None),
        Err(CodexRolloutError::Pending) => return Err(CodexRolloutError::Pending),
        Err(_) => return Ok(None),
    };
    let file_name = canonical.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let payload = header.get("payload").unwrap_or(&Value::Null);
    if !interactive_codex_rollout(payload, file_name) {
        return Ok(None);
    }
    Ok(Some(canonical))
}

/// Reads bytes `[start, end)` from `path` via `open_bound`, decoding UTF-8 lossily and
/// discarding the leading partial line when `start > 0`.
///
/// Mirrors `readRange` in `ovis/server/codex.ts`.
pub fn read_range(path: &Path, start: u64, end: u64) -> Result<String> {
    let file =
        open_bound(path).map_err(|e| CodexRolloutError::from_open_bound(path.to_path_buf(), e))?;
    let to_read = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
    let bytes = read_at_exact_or_eof(&file, path, start, to_read)?;
    let text = String::from_utf8_lossy(&bytes);
    if start > 0 {
        match text.find('\n') {
            Some(idx) => Ok(text[idx + 1..].to_string()),
            None => Ok(text.into_owned()),
        }
    } else {
        Ok(text.into_owned())
    }
}
