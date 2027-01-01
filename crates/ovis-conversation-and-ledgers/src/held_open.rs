//! Port of `ovis/server/held-open.ts`.
//!
//! Opens a directory without following links and holds its file descriptor, opening
//! entries through `/proc/self/fd/<fd>/<entry>` on Linux without ever re-walking the path.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeldKind {
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldStat {
    pub identity: String,
    pub file: bool,
    pub size: u64,
}

#[derive(Debug, Error)]
pub enum HeldOpenError {
    #[error("not an entry name: {0}")]
    InvalidEntryName(String),
    #[error("unsupported platform for held-open")]
    UnsupportedPlatform,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Returns whether the named NodeJS platform supports held-open directory descriptors.
#[must_use]
pub fn held_open_platform(platform: &str) -> bool {
    matches!(platform, "linux" | "darwin" | "win32")
}

/// Validates a single directory entry name: never empty, `.`, `..`, or containing path separators
/// (or `:` on Windows).
pub fn entry_name<'a>(name: &'a str, platform: &str) -> Result<&'a str, HeldOpenError> {
    let invalid = if platform == "win32" {
        name.is_empty()
            || name == "."
            || name == ".."
            || name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '\0'))
    } else {
        name.is_empty()
            || name == "."
            || name == ".."
            || name.chars().any(|c| matches!(c, '/' | '\0'))
    };
    if invalid {
        let quoted = serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""));
        return Err(HeldOpenError::InvalidEntryName(quoted));
    }
    Ok(name)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsPathParts {
    pub root: String,
    pub names: Vec<String>,
}

/// Splits an absolute Windows path into its root (`C:\` or `\\server\share\`) and the path
/// components below it, stripping any `\\?\` or `\\?\UNC\` prefix. Returns `None` for relative
/// paths, device paths (`\\.\`), or paths containing `/` or NUL.
#[must_use]
pub fn windows_path_parts(path: &str) -> Option<WindowsPathParts> {
    if path.contains('/') || path.contains('\0') {
        return None;
    }
    let plain: String = if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        path.to_string()
    };

    let bytes = plain.as_bytes();
    // Drive path: `^([A-Za-z]:)\\(.*)$`
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        let root = plain[..3].to_string();
        let rest = &plain[3..];
        let names = rest
            .split('\\')
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        return Some(WindowsPathParts { root, names });
    }

    // UNC share path: `^\\\\([^\\:*?"<>|.][^\\:*?"<>|]*)\\([^\\:*?"<>|]+)(?:\\(.*))?$`
    if let Some(after_slashes) = plain.strip_prefix("\\\\") {
        let forbidden = |c: char| matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        let (server, after_server) = after_slashes.split_once('\\')?;
        let first_char = server.chars().next()?;
        if first_char == '.' || forbidden(first_char) || server.chars().any(forbidden) {
            return None;
        }
        let (share, rest) = match after_server.split_once('\\') {
            Some((s, r)) => (s, r),
            None => (after_server, ""),
        };
        if share.is_empty() || share.chars().any(forbidden) {
            return None;
        }
        let root = format!("\\\\{server}\\{share}\\");
        let names = rest
            .split('\\')
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        return Some(WindowsPathParts { root, names });
    }

    None
}

/// Trait representing a held directory or file descriptor.
pub trait Held {
    fn stat(&self) -> Result<HeldStat, HeldOpenError>;
    fn path(&self) -> Option<PathBuf>;
    fn is_at(&self, path: &Path) -> bool {
        self.path().as_deref() == Some(path)
    }
    fn open(&self, name: &str, kind: HeldKind) -> Result<HeldFile, HeldOpenError>;
    fn read_at(&self, buf: &mut [u8], position: u64) -> Result<usize, HeldOpenError>;
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
const O_DIRECTORY: i32 = 0o200_000;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_DIRECTORY: i32 = 0o40_000;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;

#[cfg(target_os = "macos")]
const O_DIRECTORY: i32 = 0x10_0000;
#[cfg(target_os = "macos")]
const O_NOFOLLOW: i32 = 0x100;
#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x4;

#[cfg(unix)]
const FILE_FLAGS: i32 = O_NOFOLLOW | O_NONBLOCK;
#[cfg(unix)]
const DIRECTORY_FLAGS: i32 = O_DIRECTORY | O_NOFOLLOW;

/// A held OS file/directory descriptor (Linux `/proc/self/fd` implementation, 100% safe Rust).
#[derive(Debug)]
pub struct HeldFile {
    file: File,
}

#[cfg(target_os = "linux")]
impl Held for HeldFile {
    fn stat(&self) -> Result<HeldStat, HeldOpenError> {
        use std::os::unix::fs::MetadataExt;
        let meta = self.file.metadata()?;
        Ok(HeldStat {
            identity: format!("{}:{}", meta.dev(), meta.ino()),
            file: meta.is_file(),
            size: meta.len(),
        })
    }

    fn path(&self) -> Option<PathBuf> {
        use std::os::fd::AsRawFd;
        std::fs::read_link(format!("/proc/self/fd/{}", self.file.as_raw_fd())).ok()
    }

    fn open(&self, name: &str, kind: HeldKind) -> Result<HeldFile, HeldOpenError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let validated = entry_name(name, "linux")?;
        let flags = match kind {
            HeldKind::Directory => DIRECTORY_FLAGS,
            HeldKind::File => FILE_FLAGS,
        };
        let proc_path = format!("/proc/self/fd/{}/{validated}", self.file.as_raw_fd());
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(proc_path)?;
        Ok(HeldFile { file })
    }

    fn read_at(&self, buf: &mut [u8], position: u64) -> Result<usize, HeldOpenError> {
        use std::os::unix::fs::FileExt;
        Ok(self.file.read_at(buf, position)?)
    }
}

/// Opens `path` as a directory without following a symlink at its final component and holds it.
#[cfg(target_os = "linux")]
pub fn open_held_directory(path: &Path) -> Result<HeldFile, HeldOpenError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(path)?;
    Ok(HeldFile { file })
}
