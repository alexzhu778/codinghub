//! Filesystem trust checks and injectable FS abstraction for Codex app-server sockets
//! and launch folders (1:1 port of `serverSocket`, `privateChain`, `launchFolder`,
//! `privateFolder` in `server/approvals/codex.ts`).

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CodexApprovalsError;
use crate::protocol::LAUNCH_PREFIX;

/// Minimal Unix ownership and mode metadata for one directory or entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderStat {
    pub uid: u32,
    pub mode: u32,
}

/// File kind + ownership/mode metadata returned by [`CodexFs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMeta {
    pub uid: u32,
    pub mode: u32,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub is_socket: bool,
}

/// Injectable filesystem operations for deterministic testing without live OS side effects.
pub trait CodexFs: Send + Sync {
    /// Returns the current account's numeric UID, if available.
    fn current_uid(&self) -> Option<u32>;
    /// `lstat(path)` without following symlinks.
    fn lstat(&self, path: &Path) -> Result<EntryMeta, CodexApprovalsError>;
    /// `stat(path)` following symlinks.
    fn stat(&self, path: &Path) -> Result<EntryMeta, CodexApprovalsError>;
    /// `readlink(path)`.
    fn readlink(&self, path: &Path) -> Result<PathBuf, CodexApprovalsError>;
    /// `realpath(path)`.
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, CodexApprovalsError>;
    /// Creates a unique `0700` directory under `parent` whose name starts with `prefix`.
    fn mkdtemp(&self, parent: &Path, prefix: &str) -> Result<PathBuf, CodexApprovalsError>;
    /// Writes `content` to `path` with Unix mode `mode` (e.g. `0o700`).
    fn write_file(&self, path: &Path, content: &str, mode: u32) -> Result<(), CodexApprovalsError>;
    /// Recursively removes `path`, ignoring `NotFound`.
    fn remove_dir_all(&self, path: &Path) -> Result<(), CodexApprovalsError>;
    /// Default temporary directory.
    fn temp_dir(&self) -> PathBuf;
}

/// Default OS-backed [`CodexFs`] implementation (uses safe Rust + `/proc/self` for UID).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsCodexFs;

#[cfg(unix)]
fn meta_from_std(meta: &fs::Metadata) -> EntryMeta {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let ft = meta.file_type();
    EntryMeta {
        uid: meta.uid(),
        mode: meta.mode(),
        is_dir: ft.is_dir(),
        is_file: ft.is_file(),
        is_symlink: ft.is_symlink(),
        is_socket: ft.is_socket(),
    }
}

#[cfg(not(unix))]
fn meta_from_std(meta: &fs::Metadata) -> EntryMeta {
    let ft = meta.file_type();
    EntryMeta {
        uid: 0,
        mode: 0o700,
        is_dir: ft.is_dir(),
        is_file: ft.is_file(),
        is_symlink: ft.is_symlink(),
        is_socket: false,
    }
}

impl CodexFs for OsCodexFs {
    fn current_uid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::sync::OnceLock;
            // Parse effective UID (2nd field of `Uid:` in `/proc/self/status`) on Linux;
            // works both on bare metal and inside user namespaces where `/proc/self` is nobody.
            if let Ok(status) = fs::read_to_string("/proc/self/status") {
                for line in status.lines() {
                    if let Some(rest) = line.strip_prefix("Uid:") {
                        if let Some(euid) = rest.split_whitespace().nth(1) {
                            if let Ok(uid) = euid.parse::<u32>() {
                                return Some(uid);
                            }
                        }
                    }
                }
            }
            static FALLBACK_UID: OnceLock<Option<u32>> = OnceLock::new();
            *FALLBACK_UID.get_or_init(|| {
                let out = std::process::Command::new("id").arg("-u").output().ok()?;
                if !out.status.success() {
                    return None;
                }
                String::from_utf8_lossy(&out.stdout).trim().parse::<u32>().ok()
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn lstat(&self, path: &Path) -> Result<EntryMeta, CodexApprovalsError> {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))?;
        Ok(meta_from_std(&meta))
    }

    fn stat(&self, path: &Path) -> Result<EntryMeta, CodexApprovalsError> {
        let meta = fs::metadata(path)
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))?;
        Ok(meta_from_std(&meta))
    }

    fn readlink(&self, path: &Path) -> Result<PathBuf, CodexApprovalsError> {
        fs::read_link(path)
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))
    }

    fn canonicalize(&self, path: &Path) -> Result<PathBuf, CodexApprovalsError> {
        fs::canonicalize(path)
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))
    }

    fn mkdtemp(&self, parent: &Path, prefix: &str) -> Result<PathBuf, CodexApprovalsError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for attempt in 0u64..64 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut hasher = Sha256::new();
            hasher.update(pid.to_le_bytes());
            hasher.update(now.to_le_bytes());
            hasher.update(seq.to_le_bytes());
            hasher.update(attempt.to_le_bytes());
            let digest = hasher.finalize();
            let suffix = hex_prefix(&digest, 6);
            let candidate = parent.join(format!("{prefix}{suffix}"));
            let res = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new().mode(0o700).create(&candidate)
                }
                #[cfg(not(unix))]
                {
                    fs::create_dir(&candidate)
                }
            };
            match res {
                Ok(()) => return Ok(candidate),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(CodexApprovalsError::io(
                        Some(candidate.display().to_string()),
                        err,
                    ));
                }
            }
        }
        Err(CodexApprovalsError::io(
            Some(parent.display().to_string()),
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "failed to create unique launch directory",
            ),
        ))
    }

    fn write_file(&self, path: &Path, content: &str, mode: u32) -> Result<(), CodexApprovalsError> {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts
            .open(path)
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))?;
        file.write_all(content.as_bytes())
            .map_err(|e| CodexApprovalsError::io(Some(path.display().to_string()), e))?;
        Ok(())
    }

    fn remove_dir_all(&self, path: &Path) -> Result<(), CodexApprovalsError> {
        match fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CodexApprovalsError::io(
                Some(path.display().to_string()),
                err,
            )),
        }
    }

    fn temp_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_prefix(bytes: &[u8], len: usize) -> String {
    let take = len.min(bytes.len());
    hex_encode(&bytes[..take])
}

/// Lexically resolves `target` against `base` (equivalent to Node's `path.resolve(base, target)`).
#[must_use]
fn resolve_lexical(base: &Path, target: &Path) -> PathBuf {
    let combined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    let mut out = PathBuf::new();
    for comp in combined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Returns `true` if only `uid` can rename entries in the last folder of `folders`
/// (ordered from root down). Matches `privateChain` in `server/approvals/codex.ts`.
#[must_use]
pub fn private_chain(folders: &[FolderStat], uid: Option<u32>) -> bool {
    let mut reachable = true;
    for entry in folders {
        let owned = uid == Some(entry.uid) || entry.uid == 0;
        if !owned {
            return false;
        }
        if reachable && (entry.mode & 0o022) != 0 && (entry.mode & 0o1000) == 0 {
            return false;
        }
        reachable = reachable && (entry.mode & 0o011) != 0;
    }
    true
}

/// Checks whether `path` is a Codex app-server Unix socket owned by the current account
/// (either directly or via a symlink to `<0700 dir>/<sha256(path)>`), using `fs`.
#[must_use]
pub fn server_socket_with_fs(path: &Path, fs: &dyn CodexFs) -> bool {
    let Some(uid) = fs.current_uid() else {
        return false;
    };
    let Ok(mut entry) = fs.lstat(path) else {
        return false;
    };
    if entry.is_symlink {
        let Ok(link_target) = fs.readlink(path) else {
            return false;
        };
        let base = path.parent().unwrap_or_else(|| Path::new("/"));
        let target = resolve_lexical(base, &link_target);
        let Some(target_dir) = target.parent() else {
            return false;
        };
        let Ok(folder) = fs.lstat(target_dir) else {
            return false;
        };
        if !folder.is_dir || folder.uid != uid || (folder.mode & 0o777) != 0o700 {
            return false;
        }
        let Some(path_str) = path.to_str() else {
            return false;
        };
        let expected_name = hex_encode(&Sha256::digest(path_str.as_bytes()));
        let actual_name = target.file_name().and_then(|n| n.to_str());
        if actual_name != Some(expected_name.as_str()) {
            return false;
        }
        let Ok(target_entry) = fs.lstat(&target) else {
            return false;
        };
        entry = target_entry;
    }
    entry.is_socket && entry.uid == uid
}

/// OS-backed convenience wrapper for [`server_socket_with_fs`].
#[must_use]
pub fn server_socket(path: &Path) -> bool {
    server_socket_with_fs(path, &OsCodexFs)
}

/// Checks whether `dir` is a launch folder created by Ovis for the current account, using `fs`.
#[must_use]
pub fn launch_folder_with_fs(dir: &Path, fs: &dyn CodexFs) -> bool {
    let Some(uid) = fs.current_uid() else {
        return false;
    };
    let Ok(folder) = fs.lstat(dir) else {
        return false;
    };
    let Ok(program) = fs.lstat(&dir.join("launch")) else {
        return false;
    };
    let name_ok = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(LAUNCH_PREFIX));
    name_ok
        && folder.is_dir
        && folder.uid == uid
        && (folder.mode & 0o777) == 0o700
        && program.is_file
        && program.uid == uid
}

/// OS-backed convenience wrapper for [`launch_folder_with_fs`].
#[must_use]
pub fn launch_folder(dir: &Path) -> bool {
    launch_folder_with_fs(dir, &OsCodexFs)
}

/// Resolves `folder` via `canonicalize` and verifies every ancestor satisfies [`private_chain`],
/// returning the canonical path or `None`.
#[must_use]
pub fn private_folder_with_fs(folder: &Path, fs: &dyn CodexFs) -> Option<PathBuf> {
    let resolved = fs.canonicalize(folder).ok()?;
    let mut ancestors: Vec<PathBuf> = Vec::new();
    let mut current = resolved.as_path();
    loop {
        ancestors.push(current.to_path_buf());
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    ancestors.reverse();
    let mut chain = Vec::with_capacity(ancestors.len());
    for at in &ancestors {
        let meta = fs.stat(at).ok()?;
        chain.push(FolderStat {
            uid: meta.uid,
            mode: meta.mode,
        });
    }
    private_chain(&chain, fs.current_uid()).then_some(resolved)
}

/// OS-backed convenience wrapper for [`private_folder_with_fs`].
#[must_use]
pub fn private_folder(folder: &Path) -> Option<PathBuf> {
    private_folder_with_fs(folder, &OsCodexFs)
}
