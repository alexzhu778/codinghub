//! Adapter socket and Windows named pipe address helpers.
//!
//! Ported from `server/herdr-core/pipe.ts`.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Windows named pipe address prefix (`\\.\pipe\`).
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// Target platform selector (injectable so Windows and Unix paths can be tested anywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Darwin,
    Win32,
}

impl Platform {
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Win32
        }
        #[cfg(target_os = "macos")]
        {
            Self::Darwin
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    #[must_use]
    pub fn from_node_name(name: &str) -> Self {
        match name {
            "win32" => Self::Win32,
            "darwin" => Self::Darwin,
            _ => Self::Linux,
        }
    }

    #[must_use]
    pub const fn is_win32(self) -> bool {
        matches!(self, Self::Win32)
    }
}

/// POSIX `basename` matching Node's `path.posix.basename(p)`.
///
/// Only splits on `/`, strips trailing `/` characters, and returns `""` for root `"/"` or `""`.
#[must_use]
pub fn posix_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "";
    }
    match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

/// POSIX `join` matching Node's `path.posix.join(parts...)`.
#[must_use]
pub fn posix_join(parts: &[&str]) -> String {
    let mut joined = String::new();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push('/');
        }
        joined.push_str(part);
    }
    if joined.is_empty() {
        return ".".to_owned();
    }
    posix_normalize(&joined)
}

/// POSIX `normalize` matching Node's `path.posix.normalize(p)`.
#[must_use]
pub fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let is_abs = path.starts_with('/');
    let trailing_slash = path.ends_with('/');
    let mut stack: Vec<&str> = Vec::new();

    for seg in path.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = stack.last() {
                if last != ".." {
                    stack.pop();
                } else if !is_abs {
                    stack.push("..");
                }
            } else if !is_abs {
                stack.push("..");
            }
        } else {
            stack.push(seg);
        }
    }

    let mut out = String::new();
    if is_abs {
        out.push('/');
    }
    out.push_str(&stack.join("/"));
    if out.is_empty() {
        return if trailing_slash {
            "./".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Win32 `normalize` matching Node's `path.win32.normalize(p)`.
#[must_use]
pub fn win32_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let bytes = path.as_bytes();
    let is_sep = |b: u8| b == b'\\' || b == b'/';
    let trailing_sep = is_sep(bytes[bytes.len() - 1]);

    // Detect device root (UNC `\\server\share`, device `\\.\...`, drive `C:\` or `C:`, or root `\`).
    let mut device = String::new();
    let mut is_abs = false;
    let mut rest_start = 0usize;

    if bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1]) {
        // UNC or device path: \\server\share or \\.\...
        let mut i = 2usize;
        while i < bytes.len() && is_sep(bytes[i]) {
            i += 1;
        }
        let host_start = i;
        while i < bytes.len() && !is_sep(bytes[i]) {
            i += 1;
        }
        let host_end = i;
        if host_end > host_start && i < bytes.len() {
            while i < bytes.len() && is_sep(bytes[i]) {
                i += 1;
            }
            let share_start = i;
            while i < bytes.len() && !is_sep(bytes[i]) {
                i += 1;
            }
            let share_end = i;
            if share_end > share_start {
                device.push_str(r"\\");
                device.push_str(&path[host_start..host_end]);
                device.push('\\');
                device.push_str(&path[share_start..share_end]);
                is_abs = true;
                rest_start = share_end;
            } else {
                device.push_str(r"\\");
                device.push_str(&path[host_start..host_end]);
                is_abs = true;
                rest_start = host_end;
            }
        } else {
            is_abs = true;
            rest_start = 1;
        }
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        device.push_str(&path[..2]);
        rest_start = 2;
        if bytes.len() > 2 && is_sep(bytes[2]) {
            is_abs = true;
            rest_start = 3;
        }
    } else if is_sep(bytes[0]) {
        is_abs = true;
        rest_start = 1;
    }

    let mut stack: Vec<&str> = Vec::new();
    for seg in path[rest_start..].split(['\\', '/']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = stack.last() {
                if last != ".." {
                    stack.pop();
                } else if !is_abs {
                    stack.push("..");
                }
            } else if !is_abs {
                stack.push("..");
            }
        } else {
            stack.push(seg);
        }
    }

    let mut out = device;
    if is_abs {
        out.push('\\');
    }
    out.push_str(&stack.join(r"\"));
    if out.is_empty() {
        return if trailing_sep {
            r".\".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if trailing_sep && !out.ends_with('\\') && !out.ends_with(':') {
        out.push('\\');
    }
    out
}

/// Win32 `resolve` for a single path against an explicit `cwd`, matching Node's `path.win32.resolve`.
#[must_use]
pub fn win32_resolve(path: &str, cwd: &str) -> String {
    let bytes = path.as_bytes();
    let is_sep = |b: u8| b == b'\\' || b == b'/';

    let is_unc = bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1]);
    let is_drive_abs =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && is_sep(bytes[2]);

    let raw = if is_unc || is_drive_abs {
        path.to_owned()
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // Drive-relative like "C:foo" -> treat relative to drive root or cwd if same drive
        let cwd_bytes = cwd.as_bytes();
        if cwd_bytes.len() >= 2
            && cwd_bytes[0].eq_ignore_ascii_case(&bytes[0])
            && cwd_bytes[1] == b':'
        {
            format!("{}\\{}", cwd, &path[2..])
        } else {
            format!("{}\\{}", &path[..2], &path[2..])
        }
    } else if !bytes.is_empty() && is_sep(bytes[0]) {
        // Root-relative like "\foo" -> prepend drive from cwd if present
        let cwd_bytes = cwd.as_bytes();
        if cwd_bytes.len() >= 2 && cwd_bytes[0].is_ascii_alphabetic() && cwd_bytes[1] == b':' {
            format!("{}{}", &cwd[..2], path)
        } else {
            path.to_owned()
        }
    } else if path.is_empty() {
        cwd.to_owned()
    } else {
        format!("{cwd}\\{path}")
    };

    let normalized = win32_normalize(&raw);
    // Node's win32.resolve strips trailing backslash unless it's a root like `C:\` or `\`.
    let is_drive_root = normalized.len() == 3
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':'
        && normalized.as_bytes()[2] == b'\\';
    if normalized.len() > 1 && normalized.ends_with('\\') && !is_drive_root {
        normalized[..normalized.len() - 1].to_owned()
    } else {
        normalized
    }
}

/// Returns `true` when the POSIX basename of `path` is `"herdr-core.sock"`.
#[must_use]
pub fn is_core_adapter_socket(path: &str) -> bool {
    posix_basename(path) == "herdr-core.sock"
}

/// Computes the adapter listening address for `state_dir` on `platform`.
///
/// On non-Windows platforms, returns `<state_dir>/herdr-core.sock` (POSIX joined).
/// On Windows (`Platform::Win32`), returns `\\.\pipe\ovis-herdr-core-<sha256[..32]>`
/// hashed from `win32.resolve(state_dir).toLowerCase()`.
#[must_use]
pub fn adapter_address(state_dir: &str, platform: Platform) -> String {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".to_owned());
    adapter_address_with_cwd(state_dir, platform, &cwd)
}

/// Deterministic version of [`adapter_address`] with an explicit `cwd` for relative `state_dir`.
#[must_use]
pub fn adapter_address_with_cwd(state_dir: &str, platform: Platform, cwd: &str) -> String {
    if !platform.is_win32() {
        return posix_join(&[state_dir, "herdr-core.sock"]);
    }
    let resolved = win32_resolve(state_dir, cwd).to_lowercase();
    let digest = Sha256::digest(resolved.as_bytes());
    let hex = encode_hex_lower(&digest);
    format!("{PIPE_PREFIX}ovis-herdr-core-{}", &hex[..32])
}

/// Returns `true` when `path` is a Windows named pipe address (`\\.\pipe\...`).
#[must_use]
pub fn is_named_pipe(path: &str) -> bool {
    path.starts_with(PIPE_PREFIX)
}

static STARTED_ID: OnceLock<String> = OnceLock::new();

fn process_started_uuid() -> &'static str {
    STARTED_ID.get_or_init(generate_uuid_v4).as_str()
}

fn generate_uuid_v4() -> String {
    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let rs1 = RandomState::new();
    let rs2 = RandomState::new();
    hasher.update(rs1.build_hasher().finish().to_le_bytes());
    hasher.update(rs2.build_hasher().finish().to_le_bytes());
    let digest = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // RFC 4122 version 4 and variant 10xx
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Returns `<path>#<process_uuid>` identifying this process's pipe instance.
#[must_use]
pub fn pipe_identity(path: &str) -> String {
    pipe_identity_with_id(path, process_started_uuid())
}

/// Injectable variant of [`pipe_identity`] for deterministic tests.
#[must_use]
pub fn pipe_identity_with_id(path: &str, instance_id: &str) -> String {
    format!("{path}#{instance_id}")
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
