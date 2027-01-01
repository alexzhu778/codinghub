//! Port of `ovis/server/transcript-store.ts`.

use std::fs::{self, OpenOptions};
use std::hash::Hash;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Lexical POSIX `path.relative(from, to)` matching Node.js `node:path` semantics.
fn normalize_posix_components(path: &str) -> (bool, Vec<&str>) {
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(last) = parts.last()
                && *last != ".."
            {
                parts.pop();
            } else if !is_abs {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    (is_abs, parts)
}

#[must_use]
fn posix_relative(from: &str, to: &str) -> String {
    let (from_abs, from_parts) = normalize_posix_components(from);
    let (to_abs, to_parts) = normalize_posix_components(to);
    if from_abs != to_abs {
        return to.to_string();
    }
    let mut common = 0usize;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut out: Vec<&str> = vec![".."; from_parts.len() - common];
    for part in &to_parts[common..] {
        out.push(part);
    }
    out.join("/")
}

/// Whether `path` lies strictly inside `root` (or equals `root` when `allow_equal` is true).
#[must_use]
pub fn is_path_inside(root: &Path, path: &Path, allow_equal: bool) -> bool {
    let root_s = root.to_string_lossy();
    let path_s = path.to_string_lossy();
    let child = posix_relative(&root_s, &path_s);
    (allow_equal || !child.is_empty())
        && child != ".."
        && !child.starts_with("../")
        && !child.starts_with('/')
}

/// Parses fields of Linux `/proc/<pid>/stat` after `(comm)`, or `None` if malformed.
#[must_use]
pub fn parse_proc_stat_fields(text: &str) -> Option<Vec<String>> {
    let close = text.rfind(") ")?;
    Some(
        text[close + 2..]
            .split(' ')
            .map(ToString::to_string)
            .collect(),
    )
}

/// Reads fields of `/proc/<pid>/stat` after `(comm)`, or `None` when unreadable.
#[must_use]
pub fn read_proc_stat_fields(pid: u32) -> Option<Vec<String>> {
    read_proc_stat_fields_from(Path::new("/proc"), pid)
}

/// Reads fields of `<proc_root>/<pid>/stat` after `(comm)`, injectable for testing.
#[must_use]
pub fn read_proc_stat_fields_from(proc_root: &Path, pid: u32) -> Option<Vec<String>> {
    let text = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    parse_proc_stat_fields(&text)
}

/// Inserts or refreshes `key` in a bounded insertion-ordered map, evicting the oldest entry past `max`.
pub fn lru_set<K: Eq + Hash, V>(map: &mut IndexMap<K, V>, key: K, value: V, max: usize) {
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > max {
        map.shift_remove_index(0);
    }
}

/// All values passed to `--name value` or `--name=value` in `argv` (starting at index 1) before `--`.
#[must_use]
pub fn flag_values(argv: &[String], name: &str) -> Vec<String> {
    let mut values = Vec::new();
    let prefix = format!("{name}=");
    let mut i = 1usize;
    while i < argv.len() {
        let word = &argv[i];
        if word == "--" {
            break;
        }
        if word == name {
            i += 1;
            values.push(argv.get(i).cloned().unwrap_or_default());
        } else if let Some(rest) = word.strip_prefix(&prefix) {
            values.push(rest.to_string());
        }
        i += 1;
    }
    values
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedTranscript {
    pub path: PathBuf,
    pub root: PathBuf,
    pub identity: String,
}

/// A canonical regular JSONL file inside the canonical session store, never a link out or FIFO.
#[must_use]
pub fn transcript_in_store(path: &Path, session_dir: &Path) -> Option<PathBuf> {
    authorized_transcript(path, session_dir).map(|auth| auth.path)
}

/// Like `transcript_in_store`, also returning the canonical store root and `dev:ino` identity.
#[cfg(unix)]
#[must_use]
pub fn authorized_transcript(path: &Path, session_dir: &Path) -> Option<AuthorizedTranscript> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let canonical = fs::canonicalize(path).ok()?;
    let root = fs::canonicalize(session_dir).ok()?;
    if !is_path_inside(&root, &canonical, false) {
        return None;
    }
    if !canonical.to_string_lossy().ends_with(".jsonl") {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&canonical)
        .ok()?;
    let meta = file.metadata().ok()?;
    if meta.is_file() {
        Some(AuthorizedTranscript {
            path: canonical,
            root,
            identity: format!("{}:{}", meta.dev(), meta.ino()),
        })
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwrittenSession {
    pub id: String,
    pub path: PathBuf,
}

/// A reported session not written yet. Only an absent JSONL file whose nearest existing ancestor
/// is a directory inside the resolved store counts; dangling links never do.
#[must_use]
pub fn unwritten_session(path: &Path, session_dir: &Path) -> Option<UnwrittenSession> {
    let path_str = path.to_string_lossy();
    if !path.is_absolute() || !path_str.ends_with(".jsonl") {
        return None;
    }
    let root = fs::canonicalize(session_dir).ok()?;
    match fs::symlink_metadata(path) {
        Ok(_) => return None,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }

    let mut dir = path.parent()?.to_path_buf();
    loop {
        match fs::canonicalize(&dir) {
            Ok(real) => {
                let meta = fs::metadata(&real).ok()?;
                if !meta.is_dir() {
                    return None;
                }
                if !is_path_inside(&root, &real, true) {
                    return None;
                }
                let file_name = path.file_name()?.to_string_lossy();
                let id = file_name.strip_suffix(".jsonl")?.to_string();
                let rel = posix_relative(&dir.to_string_lossy(), &path_str);
                let joined = if rel.is_empty() { real } else { real.join(rel) };
                return Some(UnwrittenSession { id, path: joined });
            }
            Err(err) => {
                if err.kind() != ErrorKind::NotFound {
                    return None;
                }
                let parent = dir.parent()?;
                if parent == dir {
                    return None;
                }
                // A dangling link is not a directory still to come.
                match fs::symlink_metadata(&dir) {
                    Ok(_) => return None,
                    Err(missing) if missing.kind() == ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
                dir = parent.to_path_buf();
            }
        }
    }
}
