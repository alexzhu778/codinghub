//! Directory path resolution, Windows UNC share guard, folder creation, and directory listing.
//!
//! 1:1 port of Ovis `server/directories.ts`, `server/windows-share.ts`, and `shared/directories.ts`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::js_blank::js_trim;

/// Maximum directory or file entries returned per listing.
pub const MAX_DIRECTORY_ENTRIES: usize = 500;
/// Maximum UTF-8 byte length of a single folder name segment.
pub const MAX_NAME_BYTES: usize = 255;

/// Path resolution semantics (POSIX or Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStyle {
    Posix,
    Windows,
}

impl PathStyle {
    /// Current host platform's path style.
    #[must_use]
    pub const fn host() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Posix
        }
    }
}

/// Ownership mode for [`expanded_path`] Windows UNC share checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnShares<'a> {
    /// Allow only shares already owned by the given folders, home, cwd, or tracked pane shares.
    Owned(&'a [Option<&'a str>]),
    /// Explicitly chosen by the user (bypasses `other_hosts_share`).
    Chosen,
}

/// Strongly-typed error returned by directory operations.
#[derive(Debug, Error)]
pub enum DirectoryError {
    /// Parent or target path is invalid, disallowed, or not an existing directory.
    #[error("invalid working directory")]
    InvalidCwd,
    /// Folder name is empty, `.`, `..`, contains a separator/NUL, or exceeds 255 bytes.
    #[error("invalid folder name")]
    InvalidName,
    /// Target folder already exists.
    #[error("folder already exists")]
    FolderExists,
    /// Process lacks permission (or filesystem is read-only).
    #[error("permission denied")]
    PermissionDenied,
    /// Other filesystem I/O error.
    #[error("directory I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl DirectoryError {
    /// Machine-readable Ovis error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidCwd => "invalid_cwd",
            Self::InvalidName => "invalid_name",
            Self::FolderExists => "folder_exists",
            Self::PermissionDenied => "permission_denied",
            Self::Io(_) => "io_error",
        }
    }

    /// HTTP status code matching Ovis `directories` routes.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::InvalidCwd | Self::InvalidName => 400,
            Self::PermissionDenied => 403,
            Self::FolderExists => 409,
            Self::Io(_) => 500,
        }
    }
}

/// One file entry inside a [`DirectoryListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryFileEntry {
    pub name: String,
    pub size: u64,
}

/// Result of listing a directory (`GET /api/workspace/directories`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListing {
    pub path: String,
    pub parent: Option<String>,
    pub home: String,
    pub directories: Vec<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<DirectoryFileEntry>>,
}

/// Result of creating a directory (`POST /api/workspace/directories`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryCreated {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShareKind {
    Local,
    DevicePath,
    Share(String),
}

fn share_of(path: &str) -> ShareKind {
    if !path.starts_with("\\\\") {
        return ShareKind::Local;
    }
    // \\?\C:\... or \\?\C:
    if let Some(rest) = path.strip_prefix("\\\\?\\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\')
        {
            return ShareKind::Local;
        }
    }

    let after_prefix = &path[2..];
    let body = if after_prefix
        .as_bytes()
        .get(..6)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"?\\UNC\\"))
    {
        &after_prefix[6..]
    } else {
        after_prefix
    };

    let (host, after_host) = match body.find('\\') {
        Some(idx) => (&body[..idx], &body[idx + 1..]),
        None => (body, ""),
    };
    let share = match after_host.find('\\') {
        Some(idx) => &after_host[..idx],
        None => after_host,
    };

    if host == "?" || host == "." {
        return ShareKind::DevicePath;
    }
    ShareKind::Share(format!("{host}\\{share}").to_ascii_lowercase())
}

/// Collect normalized Windows UNC share keys from a set of pane folders.
#[must_use]
pub fn pane_shares_from_folders<'a>(
    folders: impl IntoIterator<Item = Option<&'a str>>,
) -> HashSet<String> {
    let mut shares = HashSet::new();
    for folder in folders.into_iter().flatten() {
        let normalized = folder.replace('/', "\\");
        if let ShareKind::Share(share) = share_of(&normalized)
            && !share.is_empty()
        {
            shares.insert(share);
        }
    }
    shares
}

/// Check whether a Windows-resolved `path` points to a network share of another host.
#[must_use]
pub fn other_hosts_share(path: &str, own: &[Option<&str>], pane_shares: &HashSet<String>) -> bool {
    match share_of(path) {
        ShareKind::Local => false,
        ShareKind::DevicePath => true,
        ShareKind::Share(share) => {
            let host = match share.find('\\') {
                Some(idx) => &share[..idx],
                None => share.as_str(),
            };
            if host == "wsl$" || host == "wsl.localhost" {
                return false;
            }
            if pane_shares.contains(&share) {
                return false;
            }
            !own.iter().any(|folder| {
                folder.is_some_and(|f| matches!(share_of(f), ShareKind::Share(s) if s == share))
            })
        }
    }
}

/// Node `path.posix.resolve` equivalent with explicit `cwd`.
#[must_use]
pub fn resolve_posix(parts: &[&str], cwd: &str) -> String {
    let mut resolved = String::new();
    let mut is_abs = false;

    for &part in parts.iter().rev() {
        if part.is_empty() {
            continue;
        }
        if resolved.is_empty() {
            resolved = part.to_string();
        } else {
            resolved = format!("{part}/{resolved}");
        }
        if part.starts_with('/') {
            is_abs = true;
            break;
        }
    }

    if !is_abs {
        if resolved.is_empty() {
            resolved = cwd.to_string();
        } else {
            resolved = format!("{cwd}/{resolved}");
        }
    }

    let mut stack: Vec<&str> = Vec::new();
    for seg in resolved.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }

    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

/// Node `path.win32.resolve` equivalent for UNC shares, device paths, and drive-letter paths.
#[must_use]
pub fn resolve_windows(parts: &[&str], cwd: &str) -> String {
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_abs = false;

    let mut iter_parts: Vec<&str> = parts.to_vec();
    if iter_parts.is_empty() {
        iter_parts.push(cwd);
    }

    // Walk right-to-left (appending cwd at the end if still not absolute)
    let mut i = iter_parts.len();
    let mut used_cwd = false;
    while !resolved_abs {
        let part = if i > 0 {
            i -= 1;
            iter_parts[i]
        } else if !used_cwd {
            used_cwd = true;
            cwd
        } else {
            break;
        };

        if part.is_empty() {
            continue;
        }
        let p = part.replace('/', "\\");
        let (device, is_abs, tail) = split_windows_device(&p);

        if !device.is_empty()
            && !resolved_device.is_empty()
            && !device.eq_ignore_ascii_case(&resolved_device)
        {
            continue;
        }
        if resolved_device.is_empty() && !device.is_empty() {
            resolved_device = device;
        }

        if !tail.is_empty() {
            if resolved_tail.is_empty() {
                resolved_tail = tail;
            } else {
                resolved_tail = format!("{tail}\\{resolved_tail}");
            }
        }

        if is_abs {
            resolved_abs = true;
        }
    }

    let mut stack: Vec<&str> = Vec::new();
    for seg in resolved_tail.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }

    let normalized_tail = stack.join("\\");
    if resolved_device.starts_with("\\\\") {
        if normalized_tail.is_empty() {
            format!("{resolved_device}\\")
        } else {
            format!("{resolved_device}\\{normalized_tail}")
        }
    } else if !resolved_device.is_empty() {
        if resolved_abs {
            format!("{resolved_device}\\{normalized_tail}")
        } else if normalized_tail.is_empty() {
            format!("{resolved_device}\\")
        } else {
            format!("{resolved_device}\\{normalized_tail}")
        }
    } else if resolved_abs {
        format!("\\{normalized_tail}")
    } else if normalized_tail.is_empty() {
        ".".to_string()
    } else {
        normalized_tail
    }
}

fn split_windows_device(p: &str) -> (String, bool, String) {
    let bytes = p.as_bytes();
    if let Some(rest) = p.strip_prefix("\\\\") {
        // UNC or device path: \\host\share\rest or \\?\C:\rest or \\.\pipe\rest
        let mut segs = rest.splitn(3, '\\');
        let first = segs.next().unwrap_or("");
        let second = segs.next().unwrap_or("");
        let third = segs.next().unwrap_or("");
        if second.is_empty() {
            return (format!("\\\\{first}"), true, String::new());
        }
        return (format!("\\\\{first}\\{second}"), true, third.to_string());
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = p[..2].to_string();
        let after = &p[2..];
        if let Some(stripped) = after.strip_prefix('\\') {
            return (drive, true, stripped.to_string());
        }
        return (drive, false, after.to_string());
    }
    if let Some(stripped) = p.strip_prefix('\\') {
        return (String::new(), true, stripped.to_string());
    }
    (String::new(), false, p.to_string())
}

fn resolve_with_style(parts: &[&str], cwd: &str, style: PathStyle) -> String {
    match style {
        PathStyle::Posix => resolve_posix(parts, cwd),
        PathStyle::Windows => resolve_windows(parts, cwd),
    }
}

/// Resolve a folder path in dialog syntax (`""`, `"~"`, `"~/..."`, relative, or absolute).
///
/// Returns `None` on Windows when the resolved path targets a network share of another host.
#[must_use]
pub fn resolve_folder(
    path: &str,
    home: &str,
    base: Option<&str>,
    style: PathStyle,
    cwd: &str,
    pane_shares: &HashSet<String>,
) -> Option<String> {
    let trimmed = js_trim(path);
    let folder = if trimmed.is_empty() || trimmed == "~" {
        home.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        resolve_with_style(&[home, rest], cwd, style)
    } else if let Some(base_dir) = base {
        resolve_with_style(&[base_dir, trimmed], cwd, style)
    } else {
        resolve_with_style(&[trimmed], cwd, style)
    };

    if style == PathStyle::Windows {
        let base_resolved = base.map(|b| resolve_with_style(&[b], cwd, style));
        let home_resolved = resolve_with_style(&[home], cwd, style);
        let cwd_resolved = resolve_with_style(&["."], cwd, style);
        let own = [
            base_resolved.as_deref(),
            Some(home_resolved.as_str()),
            Some(cwd_resolved.as_str()),
        ];
        if other_hosts_share(&folder, &own, pane_shares) {
            return None;
        }
    }
    Some(folder)
}

/// Expand `~` / `~/...` and resolve `value` to an absolute path, enforcing Windows UNC share rules.
#[must_use]
pub fn expanded_path(
    value: &str,
    own: OwnShares<'_>,
    style: PathStyle,
    home: &str,
    cwd: &str,
    pane_shares: &HashSet<String>,
) -> Option<String> {
    let expanded = if value == "~" {
        home.to_string()
    } else if let Some(rest) = value.strip_prefix("~/") {
        resolve_with_style(&[home, rest], cwd, style)
    } else {
        resolve_with_style(&[value], cwd, style)
    };

    if let OwnShares::Owned(own_folders) = own
        && style == PathStyle::Windows
    {
        let home_resolved = resolve_with_style(&[home], cwd, style);
        let cwd_resolved = resolve_with_style(&["."], cwd, style);
        let mut combined: Vec<Option<&str>> = Vec::with_capacity(own_folders.len() + 2);
        combined.extend_from_slice(own_folders);
        combined.push(Some(home_resolved.as_str()));
        combined.push(Some(cwd_resolved.as_str()));
        if other_hosts_share(&expanded, &combined, pane_shares) {
            return None;
        }
    }
    Some(expanded)
}

/// Expand `value` via [`expanded_path`] and verify that it exists and is a directory.
#[must_use]
pub fn expanded_directory(
    value: &str,
    own: OwnShares<'_>,
    style: PathStyle,
    home: &str,
    cwd: &str,
    pane_shares: &HashSet<String>,
) -> Option<String> {
    let expanded = expanded_path(value, own, style, home, cwd, pane_shares)?;
    match fs::metadata(&expanded) {
        Ok(meta) if meta.is_dir() => Some(expanded),
        _ => None,
    }
}

/// Create one direct child folder `name` inside `parent` (non-recursive, never overwrites).
pub fn create_directory(
    parent: &str,
    name: &str,
    home: &str,
    cwd: &str,
    style: PathStyle,
    pane_shares: &HashSet<String>,
) -> Result<DirectoryCreated, DirectoryError> {
    let target = resolve_folder(parent, home, None, style, cwd, pane_shares)
        .ok_or(DirectoryError::InvalidCwd)?;
    match fs::metadata(&target) {
        Ok(meta) if meta.is_dir() => {}
        _ => return Err(DirectoryError::InvalidCwd),
    }

    let folder = js_trim(name);
    if folder.is_empty()
        || folder == "."
        || folder == ".."
        || folder.bytes().any(|b| b == b'/' || b == b'\\' || b == 0)
        || folder.len() > MAX_NAME_BYTES
    {
        return Err(DirectoryError::InvalidName);
    }

    let created_path = Path::new(&target).join(folder);
    if let Err(err) = fs::create_dir(&created_path) {
        return Err(map_create_dir_error(err));
    }

    Ok(DirectoryCreated {
        path: created_path.to_string_lossy().into_owned(),
    })
}

fn map_create_dir_error(err: std::io::Error) -> DirectoryError {
    match err.kind() {
        ErrorKind::AlreadyExists => DirectoryError::FolderExists,
        ErrorKind::PermissionDenied => DirectoryError::PermissionDenied,
        ErrorKind::NotFound => {
            #[cfg(windows)]
            {
                DirectoryError::InvalidName
            }
            #[cfg(not(windows))]
            {
                DirectoryError::InvalidCwd
            }
        }
        ErrorKind::InvalidInput => DirectoryError::InvalidName,
        _ => {
            #[cfg(unix)]
            if let Some(code) = err.raw_os_error() {
                // EROFS = 30 on Linux, ENOTDIR = 20, ENAMETOOLONG = 36
                if code == 30 {
                    return DirectoryError::PermissionDenied;
                }
                if code == 20 {
                    return DirectoryError::InvalidCwd;
                }
                if code == 36 {
                    return DirectoryError::InvalidName;
                }
            }
            DirectoryError::Io(err)
        }
    }
}

/// Natural case-insensitive numeric comparison approximating `Intl.Collator(undefined, { sensitivity: "base", numeric: true })`.
#[must_use]
pub fn compare_dir_names(left: &str, right: &str) -> Ordering {
    let mut li = left.chars().peekable();
    let mut ri = right.chars().peekable();

    loop {
        match (li.peek().copied(), ri.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(lc), Some(rc)) => {
                if lc.is_ascii_digit() && rc.is_ascii_digit() {
                    let mut lnum = String::new();
                    while let Some(&c) = li.peek() {
                        if c.is_ascii_digit() {
                            lnum.push(c);
                            li.next();
                        } else {
                            break;
                        }
                    }
                    let mut rnum = String::new();
                    while let Some(&c) = ri.peek() {
                        if c.is_ascii_digit() {
                            rnum.push(c);
                            ri.next();
                        } else {
                            break;
                        }
                    }
                    let lt = lnum.trim_start_matches('0');
                    let rt = rnum.trim_start_matches('0');
                    let ord = lt.len().cmp(&rt.len()).then_with(|| lt.cmp(rt));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    li.next();
                    ri.next();
                    let l_key = char_base_key(lc);
                    let r_key = char_base_key(rc);
                    let ord = l_key.cmp(&r_key);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
}

/// Base-sensitivity sort key matching ICU default ordering for ASCII punctuation < digits < letters.
fn char_base_key(c: char) -> (u8, u32) {
    if c.is_ascii() {
        let b = c as u8;
        if b.is_ascii_digit() {
            (2, u32::from(b))
        } else if b.is_ascii_alphabetic() {
            (3, u32::from(b.to_ascii_lowercase()))
        } else {
            // Punctuation / whitespace / symbols come before digits and letters in ICU.
            let rank = match b {
                b' ' => 1,
                b'-' => 2,
                b'_' => 3,
                b'.' => 4,
                _ => 10 + u32::from(b),
            };
            (1, rank)
        }
    } else {
        let lower = c.to_lowercase().next().unwrap_or(c);
        (4, u32::from(lower))
    }
}

fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(idx) => {
            let parent = trimmed[..idx].trim_end_matches('/');
            if parent.is_empty() {
                "/".to_string()
            } else {
                parent.to_string()
            }
        }
    }
}

/// Build a sorted, capped [`DirectoryListing`] for `target`.
#[must_use]
pub fn directory_listing(
    target: &str,
    home: &str,
    mut directories: Vec<String>,
    mut files: Option<Vec<DirectoryFileEntry>>,
    cut: bool,
) -> DirectoryListing {
    directories.sort_by(|a, b| compare_dir_names(a, b));
    if let Some(ref mut f) = files {
        f.sort_by(|a, b| compare_dir_names(&a.name, &b.name));
    }
    let parent_str = posix_dirname(target);
    let parent = if parent_str == target {
        None
    } else {
        Some(parent_str)
    };
    let dirs_overflow = directories.len() > MAX_DIRECTORY_ENTRIES;
    let files_overflow = files
        .as_ref()
        .is_some_and(|f| f.len() > MAX_DIRECTORY_ENTRIES);
    directories.truncate(MAX_DIRECTORY_ENTRIES);
    let files_capped = files.map(|mut f| {
        f.truncate(MAX_DIRECTORY_ENTRIES);
        f
    });

    DirectoryListing {
        path: target.to_string(),
        parent,
        home: home.to_string(),
        directories,
        truncated: cut || dirs_overflow || files_overflow,
        files: files_capped,
    }
}

/// Options for [`list_directories`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListDirectoriesOptions<'a> {
    pub hidden: bool,
    pub with_files: bool,
    pub base: Option<&'a str>,
}

/// List subdirectories (and optionally files) inside `path`.
pub fn list_directories(
    path: &str,
    options: ListDirectoriesOptions<'_>,
    home: &str,
    cwd: &str,
    style: PathStyle,
    pane_shares: &HashSet<String>,
) -> Result<DirectoryListing, DirectoryError> {
    let ListDirectoriesOptions {
        hidden,
        with_files,
        base,
    } = options;
    let target = resolve_folder(path, home, base, style, cwd, pane_shares)
        .ok_or(DirectoryError::InvalidCwd)?;

    let meta = fs::metadata(&target).map_err(|err| match err.kind() {
        ErrorKind::PermissionDenied => DirectoryError::PermissionDenied,
        ErrorKind::NotFound => DirectoryError::InvalidCwd,
        _ => DirectoryError::Io(err),
    })?;
    if !meta.is_dir() {
        return Err(DirectoryError::InvalidCwd);
    }

    let entries = fs::read_dir(&target).map_err(|err| match err.kind() {
        ErrorKind::PermissionDenied => DirectoryError::PermissionDenied,
        ErrorKind::NotFound => DirectoryError::InvalidCwd,
        _ => DirectoryError::Io(err),
    })?;

    let mut directories = Vec::new();
    let mut files = Vec::new();
    let target_path = Path::new(&target);

    for entry_res in entries {
        let Ok(entry) = entry_res else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !hidden && name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let (is_dir, is_file) = if ft.is_symlink() {
            match fs::metadata(target_path.join(&name)) {
                Ok(m) => (m.is_dir(), m.is_file()),
                Err(_) => (false, false),
            }
        } else {
            (ft.is_dir(), ft.is_file())
        };

        if is_dir {
            directories.push(name);
        } else if with_files
            && is_file
            && files.len() <= MAX_DIRECTORY_ENTRIES
            && let Ok(m) = fs::metadata(target_path.join(&name))
        {
            files.push(DirectoryFileEntry {
                name,
                size: m.len(),
            });
        }
    }

    Ok(directory_listing(
        &target,
        home,
        directories,
        if with_files { Some(files) } else { None },
        false,
    ))
}
