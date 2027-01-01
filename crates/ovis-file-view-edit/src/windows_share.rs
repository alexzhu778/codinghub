//! Windows network share detection and Win32 path resolution helpers (1:1 port of `windows-share.ts`).

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use regex::Regex;

/// The host names Windows serves WSL's own files under: this PC, and no other host.
const WSL_HOSTS: [&str; 2] = ["wsl$", "wsl.localhost"];

static LONG_DRIVE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^\\\\\?\\[a-z]:(?:\\|$)").ok());

static UNC_HOST_SHARE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^\\\\(?:\?\\UNC\\)?([^\\]*)\\?([^\\]*)").ok());

static GLOBAL_PANE_SHARES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Classification of a resolved Windows path's share component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareKind {
    /// Local drive path (including `\\?\C:\...`).
    Drive,
    /// Device namespace path (`\\.\...`, `\\?\GLOBALROOT\...`), refused as ambiguous.
    DevicePath,
    /// UNC network share in lowercase `host\share` form.
    Unc(String),
}

/// Extracts the host and share of a Windows-resolved path (`\\host\share\...` or `\\?\UNC\host\share\...`).
#[must_use]
pub fn share_of(path: &str) -> ShareKind {
    if !path.starts_with("\\\\") {
        return ShareKind::Drive;
    }
    if LONG_DRIVE_RE.as_ref().is_some_and(|re| re.is_match(path)) {
        return ShareKind::Drive;
    }
    let Some(caps) = UNC_HOST_SHARE_RE.as_ref().and_then(|re| re.captures(path)) else {
        return ShareKind::Unc("\\".to_owned());
    };
    let host = caps.get(1).map_or("", |m| m.as_str());
    let share = caps.get(2).map_or("", |m| m.as_str());
    if host == "?" || host == "." {
        return ShareKind::DevicePath;
    }
    ShareKind::Unc(format!("{host}\\{share}").to_ascii_lowercase())
}

/// Records the network shares that active panes work on (global state, mirroring `notePaneFolders`).
pub fn note_pane_folders<'a>(folders: impl IntoIterator<Item = Option<&'a str>>) {
    let mut shares = HashSet::new();
    for folder in folders.into_iter().flatten() {
        let normalized = folder.replace('/', "\\");
        if let ShareKind::Unc(share) = share_of(&normalized)
            && !share.is_empty()
        {
            shares.insert(share);
        }
    }
    if let Ok(mut guard) = GLOBAL_PANE_SHARES.lock() {
        *guard = shares;
    }
}

/// Returns whether `path` (as resolved on Windows) lies on a network share other than WSL's,
/// `pane_shares` (or global pane shares when `None`), or any share in `own`.
#[must_use]
pub fn other_hosts_share(
    path: &str,
    own: &[Option<&str>],
    pane_shares: Option<&HashSet<String>>,
) -> bool {
    let share = match share_of(path) {
        ShareKind::Drive => return false,
        ShareKind::DevicePath => return true,
        ShareKind::Unc(s) => s,
    };
    let host = share.split_once('\\').map_or(share.as_str(), |(h, _)| h);
    if WSL_HOSTS.contains(&host) {
        return false;
    }
    let in_pane_shares = match pane_shares {
        Some(set) => set.contains(&share),
        None => GLOBAL_PANE_SHARES
            .lock()
            .ok()
            .is_some_and(|guard| guard.contains(&share)),
    };
    if in_pane_shares {
        return false;
    }
    !own.iter().flatten().any(|folder| match share_of(folder) {
        ShareKind::Unc(ref s) => s == &share,
        ShareKind::Drive | ShareKind::DevicePath => false,
    })
}

/// Returns whether `path` is absolute according to Node.js `path.win32.isAbsolute`.
#[must_use]
pub fn win32_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn is_win_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Parses a Win32 path into `(device, is_absolute, tail)` following Node.js `path.win32.resolve`.
fn parse_win32_device(path: &str) -> (&str, bool, &str) {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return ("", false, "");
    }
    if is_win_sep(bytes[0]) {
        // UNC / device root: starts with two separators
        if len > 1 && is_win_sep(bytes[1]) {
            let mut j = 2;
            let mut last = j;
            // Match 1 or more non-path-separators (host)
            while j < len && !is_win_sep(bytes[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part = &path[last..j];
                last = j;
                while j < len && is_win_sep(bytes[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_win_sep(bytes[j]) {
                        j += 1;
                    }
                    if j == len {
                        // Pure UNC root without trailing separator
                        let _ = first_part;
                        return (path, true, "");
                    }
                    if j != last {
                        // Include share in device
                        return (&path[..j], true, &path[j..]);
                    }
                }
            }
        }
        return ("", true, path);
    }
    if len >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let is_abs = len > 2 && is_win_sep(bytes[2]);
        return (&path[..2], is_abs, &path[2..]);
    }
    ("", false, path)
}

fn normalize_win32_segments(path: &str, allow_above_root: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last() {
                if last != ".." {
                    parts.pop();
                } else if allow_above_root {
                    parts.push("..");
                }
            } else if allow_above_root {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    parts.join("\\")
}

/// Resolves a sequence of Win32 paths matching Node.js `path.win32.resolve`.
#[must_use]
pub fn win32_resolve(paths: &[&str]) -> String {
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_absolute = false;

    for &raw in paths.iter().rev() {
        if raw.is_empty() {
            continue;
        }
        let (device, is_abs, tail) = parse_win32_device(raw);

        let device_normalized = if device.starts_with(['/', '\\']) {
            // Normalize UNC device separators to `\\host\share`
            let trimmed = device.trim_start_matches(['/', '\\']);
            let mut segs = trimmed.split(['/', '\\']).filter(|s| !s.is_empty());
            match (segs.next(), segs.next()) {
                (Some(h), Some(s)) => format!("\\\\{h}\\{s}"),
                (Some(h), None) => format!("\\\\{h}"),
                _ => String::new(),
            }
        } else {
            device.to_owned()
        };

        if !device_normalized.is_empty() {
            if !resolved_device.is_empty() {
                if !device_normalized.eq_ignore_ascii_case(&resolved_device) {
                    continue;
                }
            } else {
                resolved_device = device_normalized;
            }
        }

        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            if resolved_tail.is_empty() {
                resolved_tail = tail.to_owned();
            } else {
                resolved_tail = format!("{tail}\\{resolved_tail}");
            }
            resolved_absolute = is_abs;
            if is_abs && !resolved_device.is_empty() {
                break;
            }
        }
    }

    // Check for special `\\?\...` or `\\.\...` device paths preserved verbatim
    if resolved_device.is_empty() && !resolved_tail.is_empty() {
        // Fallback default drive when no drive was provided (matches Node on Windows)
        if !resolved_absolute {
            resolved_device = "C:".to_owned();
            resolved_absolute = true;
        }
    }

    let normalized_tail = normalize_win32_segments(&resolved_tail, !resolved_absolute);
    if resolved_absolute {
        if normalized_tail.is_empty() {
            if resolved_device.is_empty() {
                "\\".to_owned()
            } else {
                format!("{resolved_device}\\")
            }
        } else if resolved_device.is_empty() {
            format!("\\{normalized_tail}")
        } else {
            format!("{resolved_device}\\{normalized_tail}")
        }
    } else if !resolved_device.is_empty() {
        if normalized_tail.is_empty() {
            resolved_device
        } else {
            format!("{resolved_device}{normalized_tail}")
        }
    } else if normalized_tail.is_empty() {
        ".".to_owned()
    } else {
        normalized_tail
    }
}

/// Resolves a sequence of POSIX paths matching Node.js `path.posix.resolve`.
#[must_use]
pub fn posix_resolve(paths: &[&str]) -> String {
    let mut resolved = String::new();
    let mut resolved_absolute = false;

    for &path in paths.iter().rev() {
        if path.is_empty() {
            continue;
        }
        if resolved.is_empty() {
            resolved = path.to_owned();
        } else {
            resolved = format!("{path}/{resolved}");
        }
        if path.starts_with('/') {
            resolved_absolute = true;
            break;
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    for seg in resolved.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last() {
                if last != ".." {
                    parts.pop();
                } else if !resolved_absolute {
                    parts.push("..");
                }
            } else if !resolved_absolute {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }

    let joined = parts.join("/");
    if resolved_absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// Computes `path.posix.relative(from, to)` matching Node.js `path.relative`.
#[must_use]
pub fn posix_relative(from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_abs = posix_resolve(&[from]);
    let to_abs = posix_resolve(&[to]);
    if from_abs == to_abs {
        return String::new();
    }
    let from_parts: Vec<&str> = from_abs.split('/').filter(|s| !s.is_empty()).collect();
    let to_parts: Vec<&str> = to_abs.split('/').filter(|s| !s.is_empty()).collect();

    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }

    let mut out: Vec<&str> = vec![".."; from_parts.len() - common];
    for &part in &to_parts[common..] {
        out.push(part);
    }
    out.join("/")
}
