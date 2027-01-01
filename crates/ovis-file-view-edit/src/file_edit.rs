//! Atomic text-file reading and saving with SHA-256 revision conflict detection,
//! pane-folder confinement, and descriptor-anchored rename (1:1 port of `file-edit.ts`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::FileEditError;
use crate::file_view::{
    O_DIRECTORY_FLAG, O_NOFOLLOW_FLAG, O_NONBLOCK_FLAG, PageFileHooks, current_uid,
    format_iso_utc_ms, open_authorized_with_hooks, owned_folders, resolve_file_path,
};
use crate::windows_share::posix_relative;

/// Maximum editable text file size in bytes as stored on disk (1 MiB).
pub const MAX_EDITABLE_TEXT_BYTES: usize = 1024 * 1024;
/// Maximum HTTP JSON request body size for text saves (8 MiB).
pub const MAX_TEXT_SAVE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Access grant passed to `text_edit_allowed` (mirrors `Access` in `server/access.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "lowercase")]
pub enum Access {
    Full { via: String, role: String },
    None { reason: String },
}

/// Line-ending convention detected in an editable text file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineEndings {
    Lf,
    Crlf,
}

/// Payload returned by `read_editable_text` (mirrors `EditableText` in `shared/files.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditableText {
    pub path: String,
    pub text: String,
    pub revision: String,
    pub line_endings: LineEndings,
    pub size: usize,
    pub modified: String,
}

/// Payload returned by `save_editable_text` (mirrors `TextSaved` in `shared/files.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSaved {
    pub path: String,
    pub revision: String,
    pub size: usize,
    pub modified: String,
}

/// Callback signature for copying extended attributes / ACLs between open descriptors.
pub type CopyAttributesHook = Arc<dyn Fn(&File, &File, &str) -> bool + Send + Sync>;

/// Test/injection hooks mirroring `textSaveHooks` in `file-edit.ts`.
#[derive(Default, Clone)]
pub struct TextSaveHooks {
    pub platform: Option<String>,
    pub uid: Option<Option<u32>>,
    pub before_rename: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional extended-attribute & ACL copier callback `(from_file, to_file, platform) -> bool`.
    /// When `None`, defaults to `true` (preserving safe Rust `#![forbid(unsafe_code)]`).
    pub copy_attributes: Option<CopyAttributesHook>,
}

#[cfg(target_os = "linux")]
const fn host_platform() -> &'static str {
    "linux"
}

#[cfg(target_os = "macos")]
const fn host_platform() -> &'static str {
    "darwin"
}

#[cfg(target_os = "windows")]
const fn host_platform() -> &'static str {
    "win32"
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
const fn host_platform() -> &'static str {
    "other"
}

fn effective_platform(hooks: &TextSaveHooks) -> &str {
    hooks.platform.as_deref().unwrap_or(host_platform())
}

/// Returns whether a caller with `access` may read/save editable text files (`textEditAllowed`).
#[must_use]
pub fn text_edit_allowed(access: &Access, bridge_authorized: bool, proxied: bool) -> bool {
    match access {
        Access::Full { via, role } => role == "drive" && via != "portal" && via != "open",
        Access::None { .. } => bridge_authorized && !proxied,
    }
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(hex_lower(b >> 4));
        out.push(hex_lower(b & 0x0f));
    }
    out
}

const fn hex_lower(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'a' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn is_git_segment(segment: &str, platform: &str) -> bool {
    if platform == "linux" {
        segment == ".git"
    } else {
        segment.eq_ignore_ascii_case(".git")
    }
}

fn inside(root: &str, path: &str, platform: &str) -> bool {
    let rel = posix_relative(root, path);
    !rel.is_empty()
        && rel != ".."
        && !rel.starts_with("../")
        && !rel.starts_with('/')
        && !rel.split('/').any(|seg| is_git_segment(seg, platform))
}

fn sandbox(cwd: &str, platform: &str) -> Result<String, FileEditError> {
    if platform != "linux" && platform != "darwin" {
        return Err(FileEditError::UnsupportedPlatform {
            platform: platform.to_owned(),
        });
    }
    let root = fs::canonicalize(cwd)
        .map_err(|_| FileEditError::NotFound {
            message: "the pane's folder is not there",
            path: cwd.to_owned(),
        })?
        .to_string_lossy()
        .into_owned();
    if root == "/" || root.split('/').any(|seg| is_git_segment(seg, platform)) {
        return Err(FileEditError::OutsidePane { path: root });
    }
    Ok(root)
}

fn locate(input: &str, cwd: &str, platform: &str) -> Result<(String, String), FileEditError> {
    let root = sandbox(cwd, platform)?;
    let requested = resolve_file_path(input, Some(cwd)).ok_or(FileEditError::MissingPath)?;
    let real = fs::canonicalize(&requested)
        .map_err(|_| FileEditError::NotFound {
            message: "no file at that path",
            path: requested.clone(),
        })?
        .to_string_lossy()
        .into_owned();
    if !inside(&root, &real, platform) {
        return Err(FileEditError::OutsidePane { path: real });
    }
    Ok((root, requested))
}

#[derive(Debug, Clone, Copy)]
struct FileIdentityStat {
    dev: u64,
    ino: u64,
    nlink: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    mtime_ms: i64,
}

#[cfg(unix)]
fn extract_stat(meta: &fs::Metadata) -> FileIdentityStat {
    let mtime_ms = meta
        .mtime()
        .saturating_mul(1000)
        .saturating_add(meta.mtime_nsec() / 1_000_000);
    FileIdentityStat {
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode(),
        mtime_ms,
    }
}

#[cfg(not(unix))]
fn extract_stat(meta: &fs::Metadata) -> FileIdentityStat {
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    FileIdentityStat {
        dev: 0,
        ino: 1,
        nlink: 1,
        uid: 0,
        gid: 0,
        mode: 0o644,
        mtime_ms,
    }
}

fn read_up_to(file: &File, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; limit];
    let mut filled = 0usize;
    while filled < limit {
        #[cfg(unix)]
        let n = file.read_at(&mut buf[filled..], filled as u64)?;
        #[cfg(not(unix))]
        let n = {
            use std::io::Seek;
            let mut cloned = file.try_clone()?;
            cloned.seek(std::io::SeekFrom::Start(filled as u64))?;
            cloned.read(&mut buf[filled..])?
        };
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

struct CurrentFile {
    file: String,
    stat: FileIdentityStat,
    bytes: Vec<u8>,
}

fn read_current(
    requested: &str,
    root: &str,
    platform: &str,
    hooks: &TextSaveHooks,
) -> Result<CurrentFile, FileEditError> {
    let view_hooks = PageFileHooks {
        platform: Some(platform.to_owned()),
        uid: hooks.uid,
        ..PageFileHooks::default()
    };
    let auth = open_authorized_with_hooks(requested, &[root.to_owned()], true, None, &view_hooks)
        .map_err(|_| FileEditError::NotFound {
        message: "no file at that path",
        path: requested.to_owned(),
    })?;
    if !inside(root, &auth.file, platform) {
        let p = auth.file.clone();
        auth.close();
        return Err(FileEditError::OutsidePane { path: p });
    }
    let fh = auth.file().ok_or_else(|| FileEditError::NotFound {
        path: auth.file.clone(),
        message: "File not found",
    })?;
    let meta = fh.metadata()?;
    let stat = extract_stat(&meta);
    let bytes = read_up_to(fh, MAX_EDITABLE_TEXT_BYTES + 1)?;
    let real_path = auth.file.clone();
    auth.close();
    if bytes.len() > MAX_EDITABLE_TEXT_BYTES {
        return Err(FileEditError::TooLarge {
            message: "This file is too large to edit here",
            limit: MAX_EDITABLE_TEXT_BYTES,
        });
    }
    Ok(CurrentFile {
        file: real_path,
        stat,
        bytes,
    })
}

fn decode_text(bytes: &[u8]) -> Result<(String, LineEndings), FileEditError> {
    if bytes.contains(&0) {
        return Err(FileEditError::NotText {
            reason: "Only a text file can be edited here",
        });
    }
    let text = String::from_utf8(bytes.to_vec()).map_err(|_| FileEditError::NotText {
        reason: "Only a UTF-8 text file can be edited here",
    })?;
    let crlf = text.matches("\r\n").count();
    let cr = text.matches('\r').count();
    let lf = text.matches('\n').count();
    if cr != crlf || (crlf > 0 && crlf != lf) {
        return Err(FileEditError::MixedLineEndings);
    }
    if crlf > 0 {
        Ok((text.replace("\r\n", "\n"), LineEndings::Crlf))
    } else {
        Ok((text, LineEndings::Lf))
    }
}

/// Reads an editable text file under `cwd`, returning normalized LF text and its SHA-256 revision.
pub fn read_editable_text(input: &str, cwd: &str) -> Result<EditableText, FileEditError> {
    read_editable_text_with_hooks(input, cwd, &TextSaveHooks::default())
}

/// Same as `read_editable_text` with injectable `TextSaveHooks`.
pub fn read_editable_text_with_hooks(
    input: &str,
    cwd: &str,
    hooks: &TextSaveHooks,
) -> Result<EditableText, FileEditError> {
    let platform = effective_platform(hooks);
    let (root, requested) = locate(input, cwd, platform)?;
    let current = read_current(&requested, &root, platform, hooks)?;
    let (text, line_endings) = decode_text(&current.bytes)?;
    Ok(EditableText {
        path: current.file,
        text,
        revision: sha256_hex(&current.bytes),
        line_endings,
        size: current.bytes.len(),
        modified: format_iso_utc_ms(current.stat.mtime_ms),
    })
}

fn is_valid_revision(revision: &str) -> bool {
    revision.len() == 64
        && revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Checks whether a UTF-16 code unit sequence contains an unpaired surrogate.
#[must_use]
pub fn has_lone_utf16_surrogate(units: &[u16]) -> bool {
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 < units.len() && (0xDC00..=0xDFFF).contains(&units[i + 1]) {
                i += 2;
                continue;
            }
            return true;
        }
        if (0xDC00..=0xDFFF).contains(&u) {
            return true;
        }
        i += 1;
    }
    false
}

fn open_same(path: &str, write: bool, expected: FileIdentityStat) -> Result<File, FileEditError> {
    let mut opts = OpenOptions::new();
    if write {
        opts.write(true);
    } else {
        opts.read(true);
    }
    #[cfg(unix)]
    opts.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    let file = opts.open(path).map_err(|e| refused_write(e, path))?;
    let meta = file.metadata().map_err(|e| refused_write(e, path))?;
    let now = extract_stat(&meta);
    if !meta.is_file() || now.dev != expected.dev || now.ino != expected.ino {
        return Err(FileEditError::StaleRevision {
            message: "The file was replaced since it was opened".to_owned(),
            revision: None,
        });
    }
    Ok(file)
}

fn refused_write(error: std::io::Error, path: &str) -> FileEditError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return FileEditError::StaleRevision {
            message: "The file was moved or removed since it was opened".to_owned(),
            revision: None,
        };
    }
    if error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(1 | 13 | 30))
    {
        return FileEditError::NotWritable {
            path: path.to_owned(),
        };
    }
    FileEditError::Io(error)
}

fn random_temp_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut bytes = [0u8; 6];
    if getrandom::fill(&mut bytes).is_err() {
        let c = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let mixed = c.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(13);
        bytes.copy_from_slice(&mixed.to_le_bytes()[..6]);
    }
    let mut hex = String::with_capacity(12);
    for b in bytes {
        hex.push(hex_lower(b >> 4));
        hex.push(hex_lower(b & 0x0f));
    }
    format!(".ovis-edit-{hex}.tmp")
}

/// Atomically replaces an editable text file under `cwd` if its current SHA-256 matches `revision`.
pub fn save_editable_text(
    input: &str,
    cwd: &str,
    revision: &str,
    text: &str,
) -> Result<TextSaved, FileEditError> {
    save_editable_text_with_hooks(input, cwd, revision, text, &TextSaveHooks::default())
}

/// Same as `save_editable_text` with injectable `TextSaveHooks`.
pub fn save_editable_text_with_hooks(
    input: &str,
    cwd: &str,
    revision: &str,
    text: &str,
    hooks: &TextSaveHooks,
) -> Result<TextSaved, FileEditError> {
    if !is_valid_revision(revision) {
        return Err(FileEditError::InvalidRevision);
    }
    if text.contains('\r') || text.contains('\0') {
        return Err(FileEditError::InvalidText {
            reason: "text has LF line endings and no NUL or unpaired surrogate",
        });
    }

    let platform = effective_platform(hooks);
    let (root, current) = match locate(input, cwd, platform).and_then(|(root, requested)| {
        read_current(&requested, &root, platform, hooks).map(|cur| (root, cur))
    }) {
        Ok(pair) => pair,
        Err(FileEditError::NotFound { .. }) => {
            return Err(FileEditError::StaleRevision {
                message: "The file was moved or removed since it was opened".to_owned(),
                revision: None,
            });
        }
        Err(err) => return Err(err),
    };

    let current_sha = sha256_hex(&current.bytes);
    if current_sha != revision {
        return Err(FileEditError::StaleRevision {
            message: "The file changed since it was opened".to_owned(),
            revision: Some(current_sha),
        });
    }

    let (_, line_endings) = decode_text(&current.bytes)?;
    let encoded_str = if line_endings == LineEndings::Crlf {
        text.replace('\n', "\r\n")
    } else {
        text.to_owned()
    };
    let bytes = encoded_str.into_bytes();
    if bytes.len() > MAX_EDITABLE_TEXT_BYTES {
        return Err(FileEditError::TooLarge {
            message: "The text is too large to save here",
            limit: MAX_EDITABLE_TEXT_BYTES,
        });
    }

    if current.stat.nlink > 1 {
        return Err(FileEditError::LinkedFile {
            path: current.file,
            nlink: current.stat.nlink,
        });
    }
    let uid = match hooks.uid {
        Some(override_uid) => override_uid,
        None => current_uid(),
    };
    let Some(my_uid) = uid else {
        return Err(FileEditError::NotOwner { path: current.file });
    };
    if current.stat.uid != my_uid {
        return Err(FileEditError::NotOwner { path: current.file });
    }

    let folder = Path::new(&current.file)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("/")
        .to_owned();
    let name = Path::new(&current.file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();

    let mut folder_file: Option<File> = None;
    let mut anchor = folder.clone();
    if platform == "linux" {
        let mut dir_opts = OpenOptions::new();
        dir_opts.read(true);
        #[cfg(unix)]
        dir_opts.custom_flags(O_DIRECTORY_FLAG | O_NOFOLLOW_FLAG);
        let dir_handle = dir_opts
            .open(&folder)
            .map_err(|e| refused_write(e, &folder))?;
        #[cfg(unix)]
        {
            let dir_fd = dir_handle.as_raw_fd();
            anchor = format!("/proc/self/fd/{dir_fd}");
            let link_target = fs::read_link(&anchor)
                .map_err(|e| refused_write(e, &anchor))?
                .to_string_lossy()
                .into_owned();
            if link_target != folder {
                return Err(FileEditError::StaleRevision {
                    message: "The file was moved since it was opened".to_owned(),
                    revision: None,
                });
            }
        }
        folder_file = Some(dir_handle);
    }

    let target_in_anchor = format!("{anchor}/{name}");
    // Verify writability without truncating
    let writable_check = open_same(&target_in_anchor, true, current.stat)?;
    drop(writable_check);

    // Keep original open for attribute/ACL copy
    let original = open_same(&target_in_anchor, false, current.stat)?;

    let temp_name = random_temp_name();
    let temp_path = format!("{anchor}/{temp_name}");

    let write_result = (|| -> Result<TextSaved, FileEditError> {
        let mut tmp_opts = OpenOptions::new();
        tmp_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            tmp_opts.mode(0o600);
            tmp_opts.custom_flags(O_NOFOLLOW_FLAG);
        }
        let mut tmp_file = tmp_opts
            .open(&temp_path)
            .map_err(|e| refused_write(e, &temp_path))?;

        #[cfg(unix)]
        {
            let tmp_meta = tmp_file
                .metadata()
                .map_err(|e| refused_write(e, &temp_path))?;
            if tmp_meta.gid() != current.stat.gid {
                let _ = std::os::unix::fs::chown(&temp_path, Some(my_uid), Some(current.stat.gid));
            }
        }

        tmp_file
            .write_all(&bytes)
            .map_err(|e| refused_write(e, &temp_path))?;

        if let Some(copier) = &hooks.copy_attributes
            && !copier(&original, &tmp_file, platform)
        {
            return Err(FileEditError::AccessList {
                path: current.file.clone(),
            });
        }

        #[cfg(unix)]
        {
            let perms = fs::Permissions::from_mode(current.stat.mode & 0o7777);
            tmp_file
                .set_permissions(perms)
                .map_err(|e| refused_write(e, &temp_path))?;
        }
        tmp_file
            .sync_all()
            .map_err(|e| refused_write(e, &temp_path))?;
        drop(tmp_file);

        if let Some(hook) = &hooks.before_rename {
            hook();
        }

        // Final check: folder still inside pane's folder, and file still unchanged
        let proven = if platform == "linux" {
            match fs::read_link(&anchor) {
                Ok(link) => {
                    let link_str = link.to_string_lossy();
                    let full = format!("{link_str}/{name}");
                    !link_str.ends_with(" (deleted)") && inside(&root, &full, platform)
                }
                Err(_) => false,
            }
        } else {
            owned_folders(&root, &current.file, Some(my_uid))
                && fs::canonicalize(&folder)
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_owned))
                    .as_deref()
                    == Some(folder.as_str())
        };
        if !proven {
            return Err(FileEditError::StaleRevision {
                message: "The file was moved since it was opened".to_owned(),
                revision: None,
            });
        }

        let check = open_same(&target_in_anchor, false, current.stat)?;
        let now_bytes = read_up_to(&check, MAX_EDITABLE_TEXT_BYTES + 1)
            .map_err(|e| refused_write(e, &target_in_anchor))?;
        drop(check);
        let now_sha = sha256_hex(&now_bytes);
        if now_sha != revision {
            return Err(FileEditError::StaleRevision {
                message: "The file changed since it was opened".to_owned(),
                revision: Some(now_sha),
            });
        }

        fs::rename(&temp_path, &target_in_anchor)
            .map_err(|e| refused_write(e, &target_in_anchor))?;

        if let Some(ref dir_handle) = folder_file {
            let _ = dir_handle.sync_all();
        }

        let saved_meta =
            fs::metadata(&target_in_anchor).map_err(|e| refused_write(e, &target_in_anchor))?;
        let saved_stat = extract_stat(&saved_meta);
        Ok(TextSaved {
            path: current.file.clone(),
            revision: sha256_hex(&bytes),
            size: usize::try_from(saved_meta.len()).unwrap_or(bytes.len()),
            modified: format_iso_utc_ms(saved_stat.mtime_ms),
        })
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    drop(original);
    drop(folder_file);
    write_result
}

/// Reads a UTF-8 request body up to `limit` bytes, rejecting payloads that exceed `limit`
/// either via `content_length` header or actual streamed byte count (`readCappedText`).
pub fn read_capped_text<R: Read>(
    reader: &mut R,
    content_length: Option<u64>,
    limit: usize,
) -> Result<String, FileEditError> {
    if content_length.is_some_and(|n| n > limit as u64) {
        return Err(FileEditError::TooLarge {
            message: "The text is too large to save here",
            limit,
        });
    }
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(FileEditError::TooLarge {
                message: "The text is too large to save here",
                limit,
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}
