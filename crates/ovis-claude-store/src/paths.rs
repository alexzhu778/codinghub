use std::path::{Path, PathBuf};

use ovis_file_reader::user_home::EnvLookup;

use crate::types::{FileId, PathFlavor};

const MAX_PROJECT_NAME: usize = 200;

/// Returns `true` if `s` is a valid Claude session UUID (`8-4-4-4-12` hex digits, case-insensitive).
pub fn is_session_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Returns `true` if `s` is an 8-character lowercase hex job ID (`^[0-9a-f]{8}$`).
pub fn is_job_id(s: &str) -> bool {
    s.len() == 8
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Returns `true` if `s` matches `^[a-f0-9]{1,8}$`.
pub fn is_job_id_start(s: &str) -> bool {
    (1..=8).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Strips the Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) when applicable.
pub fn without_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.len() >= 4
            && rest.as_bytes()[0].eq_ignore_ascii_case(&b'u')
            && rest.as_bytes()[1].eq_ignore_ascii_case(&b'n')
            && rest.as_bytes()[2].eq_ignore_ascii_case(&b'c')
            && rest.as_bytes()[3] == b'\\'
        {
            return format!(r"\\{}", &rest[4..]);
        }
        let rb = rest.as_bytes();
        if rb.len() >= 3 && rb[0].is_ascii_alphabetic() && rb[1] == b':' && rb[2] == b'\\' {
            return rest.to_string();
        }
    }
    path.to_string()
}

/// Normalizes a Windows directory path without `\\?\` and with an uppercase drive letter.
pub fn directory_key(cwd: &str) -> String {
    let plain = without_verbatim_prefix(cwd);
    let b = plain.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_lowercase() && b[1] == b':' && b[2] == b'\\' {
        let mut out = String::with_capacity(plain.len());
        out.push((b[0] - b'a' + b'A') as char);
        out.push_str(&plain[1..]);
        out
    } else {
        plain
    }
}

/// Java's `String.hashCode`, computed over UTF-16 code units as in JavaScript.
pub(crate) fn string_hash(text: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in text.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(unit));
    }
    hash
}

fn to_base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

/// Encodes a working directory path into Claude Code's project folder name.
pub fn claude_project_dir(cwd: &str) -> String {
    let mut name = String::new();
    for unit in cwd.encode_utf16() {
        if unit < 128 && (unit as u8).is_ascii_alphanumeric() {
            name.push(unit as u8 as char);
        } else {
            name.push('-');
        }
    }
    if name.len() <= MAX_PROJECT_NAME {
        return name;
    }
    let suffix = to_base36(string_hash(cwd).unsigned_abs());
    format!("{}-{}", &name[..MAX_PROJECT_NAME], suffix)
}

fn is_windows_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "con" | "prn" | "aux" | "nul")
        || (lower.len() == 4
            && (lower.starts_with("com") || lower.starts_with("lpt"))
            && lower.as_bytes()[3].is_ascii_digit())
}

/// Extracts `CLAUDE_CODE_PROJECT_DIR_NAME` when paired with a single non-empty `CLAUDE_CONFIG_DIR`.
pub fn claude_project_dir_name(entries: &[String]) -> Option<String> {
    let configs: Vec<&str> = entries
        .iter()
        .filter_map(|e| e.strip_prefix("CLAUDE_CONFIG_DIR="))
        .collect();
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|e| e.strip_prefix("CLAUDE_CODE_PROJECT_DIR_NAME="))
        .collect();
    if configs.len() != 1 || configs[0].is_empty() || names.len() != 1 {
        return None;
    }
    let name = names[0];
    if (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !is_windows_device_name(name)
    {
        Some(name.to_string())
    } else {
        None
    }
}

/// Returns `CLAUDE_CONFIG_DIR` from `env` if non-empty, otherwise `<home>/.claude`.
pub fn default_claude_config_dir_with_env<E: EnvLookup + ?Sized>(home: &str, env: &E) -> String {
    if let Some(dir) = env.get_var("CLAUDE_CONFIG_DIR")
        && !dir.is_empty()
    {
        return dir;
    }
    join_native(home, ".claude")
}

/// Joins two path segments using the host platform separator, matching Node's `path.join` for
/// empty bases (e.g. `join("", ".claude") == ".claude"`).
pub(crate) fn join_native(base: &str, child: &str) -> String {
    if base.is_empty() {
        return child.to_string();
    }
    Path::new(base).join(child).to_string_lossy().into_owned()
}

/// Normalizes a path string in POSIX style (collapsing `.`, `..`, repeated `/`).
pub(crate) fn normalize_posix_path(input: &str) -> String {
    if input.is_empty() {
        return ".".to_string();
    }
    let is_abs = input.starts_with('/');
    let trailing_slash = input.ends_with('/') && input.len() > 1;
    let mut parts: Vec<&str> = Vec::new();
    for seg in input.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = parts.last()
                && last != ".."
            {
                parts.pop();
            } else if !is_abs {
                parts.push("..");
            }
        } else {
            parts.push(seg);
        }
    }
    let mut out = String::new();
    if is_abs {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        return if is_abs {
            "/".to_string()
        } else {
            ".".to_string()
        };
    }
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Normalizes a path string in Win32 style (`path.win32.resolve` for absolute/UNC/drive paths).
fn resolve_win32_path(input: &str) -> String {
    let replaced = input.replace('/', "\\");
    // UNC path: \\host\share\...
    if let Some(rest) = replaced.strip_prefix(r"\\") {
        let mut iter = rest.split('\\').filter(|s| !s.is_empty());
        let host = iter.next().unwrap_or("");
        let share = iter.next().unwrap_or("");
        let mut stack: Vec<&str> = Vec::new();
        for seg in iter {
            if seg == "." {
                continue;
            }
            if seg == ".." {
                stack.pop();
            } else {
                stack.push(seg);
            }
        }
        if stack.is_empty() {
            return format!(r"\\{host}\{share}\");
        }
        return format!(r"\\{host}\{share}\{}", stack.join("\\"));
    }
    // Drive-rooted path: C:\...
    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &replaced[..2];
        let after = &replaced[2..];
        let mut stack: Vec<&str> = Vec::new();
        for seg in after.split('\\') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                stack.pop();
            } else {
                stack.push(seg);
            }
        }
        if stack.is_empty() {
            return format!(r"{drive}\");
        }
        return format!(r"{drive}\{}", stack.join("\\"));
    }
    // Relative path fallback: join with cwd
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .to_string_lossy()
        .replace('/', "\\");
    resolve_win32_path(&format!(r"{cwd}\{replaced}"))
}

fn resolve_posix_path(input: &str) -> String {
    let combined = if input.starts_with('/') {
        input.to_string()
    } else {
        let cwd = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .to_string_lossy()
            .into_owned();
        if input.is_empty() {
            cwd
        } else {
            format!("{cwd}/{input}")
        }
    };
    let mut normalized = normalize_posix_path(&combined);
    if normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

/// Computes the canonical identity key of a Claude store directory.
pub fn claude_store_key(store: &str, id: Option<FileId>, flavor: PathFlavor) -> String {
    if let Some(fid) = id
        && fid.ino != 0
    {
        return format!("{}:{}", fid.dev, fid.ino);
    }
    let plain = without_verbatim_prefix(store);
    let resolved = match flavor {
        PathFlavor::Posix => resolve_posix_path(&plain),
        PathFlavor::Win32 => resolve_win32_path(&plain),
        PathFlavor::Native => {
            if cfg!(windows) {
                resolve_win32_path(&plain)
            } else {
                resolve_posix_path(&plain)
            }
        }
    };
    directory_key(&resolved)
}

/// Returns `true` if `path` is absolute on the host platform (matching Node's `path.isAbsolute`).
pub(crate) fn is_absolute_path(path: &str) -> bool {
    if cfg!(windows) {
        let b = path.as_bytes();
        path.starts_with('/')
            || path.starts_with('\\')
            || (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b[2] == b'\\' || b[2] == b'/'))
    } else {
        path.starts_with('/')
    }
}

/// Returns the `<root>/claude-<uid>` temp base directories for a user ID.
pub fn claude_temp_bases(uid: Option<u32>, roots: &[String]) -> Vec<String> {
    let Some(uid) = uid else {
        return Vec::new();
    };
    roots
        .iter()
        .map(|root| join_native(root, &format!("claude-{uid}")))
        .collect()
}

/// Default temp roots matching `[...new Set([tmpdir(), "/tmp"])]`.
pub fn default_claude_temp_roots() -> Vec<String> {
    let sys_tmp = std::env::temp_dir().to_string_lossy().into_owned();
    let trimmed = if sys_tmp.len() > 1 && sys_tmp.ends_with('/') {
        sys_tmp.trim_end_matches('/').to_string()
    } else {
        sys_tmp
    };
    if trimmed == "/tmp" {
        vec!["/tmp".to_string()]
    } else {
        vec![trimmed, "/tmp".to_string()]
    }
}

/// Parses an ISO-8601 date/time string into Unix epoch milliseconds (matching `Date.parse`).
pub(crate) fn parse_iso_timestamp_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if b.len() == 10 {
        return days.checked_mul(86_400_000);
    }
    if b[10] != b'T' && b[10] != b't' && b[10] != b' ' {
        return None;
    }
    let rest = &s[11..];
    let rb = rest.as_bytes();
    if rb.len() < 5 || rb[2] != b':' {
        return None;
    }
    let hour: i64 = rest[0..2].parse().ok()?;
    let minute: i64 = rest[3..5].parse().ok()?;
    let mut pos = 5;
    let second: i64 = if pos < rb.len() && rb[pos] == b':' {
        if pos + 3 > rb.len() {
            return None;
        }
        let sec: i64 = rest[pos + 1..pos + 3].parse().ok()?;
        pos += 3;
        sec
    } else {
        0
    };
    let mut millis: i64 = 0;
    if pos < rb.len() && rb[pos] == b'.' {
        pos += 1;
        let start = pos;
        while pos < rb.len() && rb[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == start {
            return None;
        }
        let frac = &rest[start..pos];
        let mut scale = 100i64;
        for ch in frac.bytes().take(3) {
            millis += i64::from(ch - b'0') * scale;
            scale /= 10;
        }
    }
    let tz_offset_ms: i64 = if pos == rb.len() {
        0
    } else if rb[pos] == b'Z' || rb[pos] == b'z' {
        if pos + 1 != rb.len() {
            return None;
        }
        0
    } else if rb[pos] == b'+' || rb[pos] == b'-' {
        let sign = if rb[pos] == b'+' { 1i64 } else { -1i64 };
        let tz = &rest[pos + 1..];
        let (th, tm): (i64, i64) = if tz.len() == 5 && tz.as_bytes()[2] == b':' {
            (tz[0..2].parse().ok()?, tz[3..5].parse().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse().ok()?, tz[2..4].parse().ok()?)
        } else {
            return None;
        };
        sign * (th * 3600 + tm * 60) * 1000
    } else {
        return None;
    };

    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }
    let total_sec = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    total_sec
        .checked_mul(1000)?
        .checked_add(millis)?
        .checked_sub(tz_offset_ms)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
