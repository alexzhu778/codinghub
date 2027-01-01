use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

use js_blank::is_js_blank;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::StorePrimitivesError;

const HOMEBREW_PREFIXES: &[&str] = &["/opt/homebrew", "/usr/local"];
const LOCAL_SOURCES: &[&str] = &["files", "systemd"];

static TEMP_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Result of a private state write or directory sync operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PrivateStateWrite {
    /// `false` when the parent-directory fsync after the rename failed or was not attempted (Windows).
    #[serde(rename = "directorySynced")]
    pub directory_synced: bool,
}

/// Generates 12 lowercase hex characters (6 random bytes from OS CSPRNG via `getrandom`).
pub(crate) fn random_hex_6_bytes(salt: &str) -> String {
    let mut bytes = [0u8; 6];
    if getrandom::fill(&mut bytes).is_err() {
        let seq = TEMP_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        let pid = std::process::id();
        let mut hasher = Sha256::new();
        hasher.update(pid.to_le_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(nanos.to_le_bytes());
        hasher.update(salt.as_bytes());
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest[..6]);
    }
    let mut out = String::with_capacity(12);
    for byte in &bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Formats an `io::Error` into a POSIX-style errno name (e.g. `ENOENT`, `EACCES`, `EIO`) when known.
pub(crate) fn io_error_code(err: &io::Error) -> String {
    match err.raw_os_error() {
        Some(1) => "EPERM".to_string(),
        Some(2) => "ENOENT".to_string(),
        Some(5) => "EIO".to_string(),
        Some(13) => "EACCES".to_string(),
        Some(16) => "EBUSY".to_string(),
        Some(17) => "EEXIST".to_string(),
        Some(20) => "ENOTDIR".to_string(),
        Some(21) => "EISDIR".to_string(),
        Some(22) => "EINVAL".to_string(),
        Some(28) => "ENOSPC".to_string(),
        Some(30) => "EROFS".to_string(),
        Some(40) => "ELOOP".to_string(),
        _ => match err.kind() {
            ErrorKind::NotFound => "ENOENT".to_string(),
            ErrorKind::PermissionDenied => "EACCES".to_string(),
            ErrorKind::AlreadyExists => "EEXIST".to_string(),
            ErrorKind::InvalidInput => "EINVAL".to_string(),
            ErrorKind::IsADirectory => "EISDIR".to_string(),
            ErrorKind::NotADirectory => "ENOTDIR".to_string(),
            ErrorKind::ResourceBusy => "EBUSY".to_string(),
            ErrorKind::StorageFull => "ENOSPC".to_string(),
            _ => err.to_string(),
        },
    }
}

/// Returns `Some(gid)` when `gid` is `user`'s private group according to `/etc/group`,
/// `/etc/passwd`, and `/etc/nsswitch.conf`, or `None` otherwise.
///
/// Mirrors `privateGroup` from `server/herdr-core/discovery.ts`.
pub fn private_group(
    user: &str,
    gid: u32,
    groups: &str,
    passwd: &str,
    nsswitch: &str,
) -> Option<u32> {
    let mut databases = HashSet::new();
    for line in nsswitch.split('\n') {
        let trimmed = trim_js(line);
        let Some((db_part, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let db = trim_js(db_part);
        if db != "passwd" && db != "group" && db != "initgroups" {
            continue;
        }
        databases.insert(db);
        for source in rest.split(js_blank::is_js_whitespace) {
            if !source.is_empty() && !source.starts_with('[') && !LOCAL_SOURCES.contains(&source) {
                return None;
            }
        }
    }
    if !databases.contains("passwd") || !databases.contains("group") {
        return None;
    }
    if is_js_blank(passwd) {
        return None;
    }

    let mut named_count = 0usize;
    for line in groups.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 4 {
            continue;
        }
        let gid_str = trim_js(fields[2]);
        if gid_str.is_empty() || !gid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(parsed_gid) = gid_str.parse::<u32>() else {
            continue;
        };
        if parsed_gid != gid {
            continue;
        }
        named_count += 1;
        if fields[0] != user {
            return None;
        }
        for member in fields[3].split(',') {
            let trimmed_member = trim_js(member);
            if !trimmed_member.is_empty() && trimmed_member != user {
                return None;
            }
        }
    }
    if named_count == 0 {
        return None;
    }

    for line in passwd.split('\n') {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() < 4 || fields[0] == user {
            continue;
        }
        let gid_str = trim_js(fields[3]);
        if !gid_str.is_empty()
            && gid_str.bytes().all(|b| b.is_ascii_digit())
            && gid_str.parse::<u32>().ok() == Some(gid)
        {
            return None;
        }
    }
    Some(gid)
}

fn trim_js(s: &str) -> &str {
    s.trim_matches(js_blank::is_js_whitespace)
}

/// Checks whether a group ID is considered harmless for group-write bits at `path`.
pub fn is_harmless_group(
    platform: &str,
    gid: u32,
    path: &str,
    own_private_gid: Option<u32>,
) -> bool {
    if platform == "darwin" && gid == 80 {
        return HOMEBREW_PREFIXES
            .iter()
            .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")));
    }
    own_private_gid == Some(gid)
}

#[cfg(unix)]
fn current_process_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(not(unix))]
fn current_process_uid() -> Option<u32> {
    None
}

#[cfg(unix)]
fn detect_own_private_group() -> Option<u32> {
    let meta = fs::metadata("/proc/self").ok()?;
    let uid = meta.uid();
    let gid = meta.gid();
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let groups = fs::read_to_string("/etc/group").unwrap_or_default();
    let nsswitch = fs::read_to_string("/etc/nsswitch.conf").unwrap_or_default();
    let username = passwd.split('\n').find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 4 && fields[2].parse::<u32>().ok() == Some(uid) {
            Some(fields[0].to_string())
        } else {
            None
        }
    })?;
    private_group(&username, gid, &groups, &passwd, &nsswitch)
}

#[cfg(not(unix))]
fn detect_own_private_group() -> Option<u32> {
    None
}

/// Returns why the private record at `path` cannot be trusted, or `None` if it is safe.
///
/// Mirrors `privateStateRefusal(path, platform, uid, repair)` from `server/private-state.ts`.
pub fn private_state_refusal(
    path: &Path,
    platform: &str,
    uid: Option<u32>,
    repair: bool,
) -> Option<String> {
    private_state_refusal_with_group(path, platform, uid, repair, detect_own_private_group())
}

/// Like [`private_state_refusal`], with an explicitly injected `own_private_gid` for deterministic testing.
pub fn private_state_refusal_with_group(
    path: &Path,
    platform: &str,
    uid: Option<u32>,
    repair: bool,
    own_private_gid: Option<u32>,
) -> Option<String> {
    if platform == "win32" {
        return None;
    }
    let expected_uid = uid?;

    #[cfg(not(unix))]
    {
        let _ = (path, expected_uid, repair, own_private_gid);
        return None;
    }

    #[cfg(unix)]
    {
        let others_write = |meta: &fs::Metadata, at: &Path| -> bool {
            let mode = meta.mode();
            let at_str = at.to_string_lossy();
            (mode & 0o002) != 0
                || ((mode & 0o020) != 0
                    && !is_harmless_group(platform, meta.gid(), &at_str, own_private_gid))
        };

        let look = |at: &Path, follow: bool| -> Result<Option<fs::Metadata>, String> {
            let res = if follow {
                fs::metadata(at)
            } else {
                fs::symlink_metadata(at)
            };
            match res {
                Ok(meta) => Ok(Some(meta)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(format!(
                    "{} could not be checked ({})",
                    at.display(),
                    io_error_code(&err)
                )),
            }
        };

        let own = |meta: &fs::Metadata, at: &Path, root_may: bool| -> Option<String> {
            let owner = meta.uid();
            if owner != expected_uid && !(root_may && owner == 0) {
                return Some(format!(
                    "{} is owned by uid {}, not you",
                    at.display(),
                    owner
                ));
            }
            if !others_write(meta, at) {
                return None;
            }
            if owner != expected_uid || !repair {
                return Some(format!(
                    "{} can be written by another account",
                    at.display()
                ));
            }
            let next_mode = meta.mode() & 0o7755;
            if let Err(err) = fs::set_permissions(at, fs::Permissions::from_mode(next_mode)) {
                return Some(format!(
                    "{} can be written by another account and could not be made yours alone ({})",
                    at.display(),
                    io_error_code(&err)
                ));
            }
            None
        };

        let folder = |at: &Path| -> Option<String> {
            let meta = match look(at, true) {
                Ok(Some(m)) => m,
                Ok(None) => return None,
                Err(reason) => return Some(reason),
            };
            if !meta.is_dir() {
                return Some(format!("{} is not a folder", at.display()));
            }
            own(&meta, at, true)
        };

        let parent_dir = path.parent().unwrap_or_else(|| Path::new("."));
        if let Some(reason) = folder(parent_dir) {
            return Some(reason);
        }

        let entry = match look(path, false) {
            Ok(Some(m)) => m,
            Ok(None) => return None,
            Err(reason) => return Some(reason),
        };

        if entry.file_type().is_symlink() {
            if entry.uid() != expected_uid {
                return Some(format!(
                    "{} is a link owned by uid {}, not you",
                    path.display(),
                    entry.uid()
                ));
            }
            let target = match fs::canonicalize(path) {
                Ok(t) => t,
                Err(err) => {
                    return Some(format!(
                        "{} could not be followed ({})",
                        path.display(),
                        io_error_code(&err)
                    ));
                }
            };
            let target_parent = target.parent().unwrap_or_else(|| Path::new("."));
            if let Some(reason) = folder(target_parent) {
                return Some(reason);
            }
            let target_meta = match look(&target, false) {
                Ok(Some(m)) => m,
                Ok(None) => return Some(format!("{} points to nothing", path.display())),
                Err(reason) => return Some(reason),
            };
            if !target_meta.is_file() {
                return Some(format!("{} is not a regular file", target.display()));
            }
            return own(&target_meta, &target, false);
        }

        if !entry.is_file() {
            return Some(format!("{} is not a regular file", path.display()));
        }
        own(&entry, path, false)
    }
}

/// Validates private state trust and returns a typed `PermissionDenied` error on refusal.
pub fn check_private_state(
    path: &Path,
    platform: &str,
    uid: Option<u32>,
    repair: bool,
) -> Result<(), StorePrimitivesError> {
    let effective_uid = uid.or_else(current_process_uid);
    if let Some(reason) = private_state_refusal(path, platform, effective_uid, repair) {
        return Err(StorePrimitivesError::PermissionDenied(reason));
    }
    Ok(())
}

/// Creates a parent directory recursively with mode `0700` on Unix.
pub(crate) fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Writes the new JSON bytes of `path`, flushed, into a private temporary file beside `path`,
/// returning the temporary file path.
///
/// Mirrors `preparePrivateState(path, value, platform, preservePermissions)`.
pub fn prepare_private_state<T: Serialize>(
    path: &Path,
    value: &T,
    platform: &str,
    preserve_permissions: bool,
) -> Result<PathBuf, StorePrimitivesError> {
    if path.as_os_str().is_empty() {
        return Err(StorePrimitivesError::InvalidArgument(
            "private state path cannot be empty".to_string(),
        ));
    }
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    create_private_dir_all(directory)?;

    let serialized = serde_json::to_string_pretty(value)
        .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
    let bytes = format!("{serialized}\n");

    let temp_name = format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_hex_6_bytes(&path.to_string_lossy())
    );
    let temporary = PathBuf::from(temp_name);

    #[cfg(unix)]
    let existing = if platform == "win32" {
        None
    } else {
        match fs::metadata(path) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(StorePrimitivesError::Io(err)),
        }
    };

    #[cfg(unix)]
    let mode = existing.as_ref().map_or(0o600, |m| m.mode() & 0o600);

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(mode);

    let mut file = open_opts.open(&temporary)?;
    let write_res: Result<(), StorePrimitivesError> = (|| {
        file.write_all(bytes.as_bytes())?;
        #[cfg(unix)]
        if preserve_permissions && let Some(ref existing_meta) = existing {
            let created = file.metadata()?;
            if created.uid() != existing_meta.uid() || created.gid() != existing_meta.gid() {
                std::os::unix::fs::fchown(
                    &file,
                    Some(existing_meta.uid()),
                    Some(existing_meta.gid()),
                )?;
            }
            file.set_permissions(fs::Permissions::from_mode(existing_meta.mode() & 0o7777))?;
        }
        #[cfg(not(unix))]
        let _ = preserve_permissions;

        file.sync_all()?;
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }

    Ok(temporary)
}

/// Atomically renames a prepared temporary file over `path` and best-effort fsyncs its parent directory.
pub fn publish_private_state(
    temporary: &Path,
    path: &Path,
    platform: &str,
) -> Result<PrivateStateWrite, StorePrimitivesError> {
    fs::rename(temporary, path)?;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    Ok(sync_directory(directory, platform))
}

/// Atomically replaces `path` with pretty-printed JSON bytes of `value`, flushed before rename.
pub fn write_private_state<T: Serialize>(
    path: &Path,
    value: &T,
    platform: &str,
    preserve_permissions: bool,
) -> Result<PrivateStateWrite, StorePrimitivesError> {
    let temporary = prepare_private_state(path, value, platform, preserve_permissions)?;
    if let Err(err) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(StorePrimitivesError::Io(err));
    }
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    Ok(sync_directory(directory, platform))
}

/// Best-effort fsync of a directory on POSIX platforms.
pub fn sync_directory(directory: &Path, platform: &str) -> PrivateStateWrite {
    if platform == "win32" {
        return PrivateStateWrite {
            directory_synced: false,
        };
    }
    let synced = File::open(directory)
        .and_then(|dir_file| dir_file.sync_all())
        .is_ok();
    PrivateStateWrite {
        directory_synced: synced,
    }
}
